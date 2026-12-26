//! The Linux [`Backend`] (design §8): the shim, as root, spawns the pause process for a
//! pod's sandbox, attaches the pod netns once, and spawns the pod's VM worker with its
//! plan, and the server of its shares. What runs in the VM is [`super::pod`]'s; it ends
//! when the pod's pause process does.

use std::collections::HashMap;
use std::fs;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};

use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};

use super::plan::WorkerPlan;
use super::pod::{Pod, ShareServer, Vm, Worker};
use super::{FD_ENV, FDS_ENV, STATE, attach, fdpass};
use crate::error::{Error, Result};
use crate::netconf::{self, PodNet};
use crate::passwd::{self, Account};
use crate::service::VmLaunch;
use crate::sizing::Shape;
use crate::tasks::{Backend, CreateTask, EXIT_LOST, Launch, Process};
use crate::wire::send;

/// The pod netns attachments this shim made, by the netns's identity (one shim serves
/// one pod, so they live as long as it does).
type Attached = HashMap<(u64, u64), Option<PodNet>>;

type Spawn = (Command, std::sync::mpsc::Sender<std::io::Result<Child>>);

pub struct LinuxBackend {
    host: Arc<Host>,
    /// By the pod's id, or without CRI the task's.
    pods: Pods,
}

type Pods = Arc<Mutex<HashMap<String, Arc<Pod>>>>;

/// What the shim's root part does for its pods.
struct Host {
    attached: Mutex<Attached>,
    /// The spawner thread's queue. A child's `PR_SET_PDEATHSIG` fires when the *thread*
    /// that forked it ends, and ttrpc's handler threads come and go, so every child is
    /// forked by one thread that lives as long as the shim. It also spawns one child at a
    /// time, so a worker's channel fd, which must be inheritable, reaches no other child.
    spawner: Spawner,
}

type Spawner = Arc<Mutex<std::sync::mpsc::Sender<Spawn>>>;

/// `cmd`, spawned by the spawner thread. `inherit` is made inheritable for this child
/// only: no other spawn runs until it has been forked.
fn spawn_with(spawner: &Spawner, cmd: Command, inherit: &[BorrowedFd<'_>]) -> Result<Child> {
    let gone = || Error::Internal("the spawner thread is gone".into());
    let spawner = spawner.lock().unwrap_or_else(|e| e.into_inner());
    for fd in inherit {
        rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::empty())
            .map_err(|e| Error::Internal(format!("the worker's channel: {e}")))?;
    }
    let (reply, child) = std::sync::mpsc::channel();
    spawner.send((cmd, reply)).map_err(|_| gone())?;
    child.recv().map_err(|_| gone())?.map_err(Error::from)
}

impl LinuxBackend {
    pub fn new() -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<Spawn>();
        std::thread::Builder::new()
            .name("spawner".into())
            .spawn(move || {
                for (mut cmd, reply) in rx {
                    let _ = reply.send(cmd.spawn());
                }
            })
            .expect("the spawner thread");
        Self {
            host: Arc::new(Host {
                attached: Mutex::new(HashMap::new()),
                spawner: Arc::new(Mutex::new(tx)),
            }),
            pods: Pods::default(),
        }
    }

    fn pause(&self, netns: Option<&Path>, group: Option<String>) -> Result<Arc<dyn Process>> {
        let mut cmd = Command::new(exe()?);
        cmd.arg("pause")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(n) = netns {
            cmd.arg(n);
        }
        let child = spawn_with(&self.host.spawner, cmd, &[])?;
        Ok(Arc::new(Pause {
            pid: child.id(),
            pidfd: pidfd(child.id())?,
            child: Mutex::new(child),
            group,
            pods: self.pods.clone(),
        }))
    }

    /// The pod `id` in containerd's `namespace`.
    fn pod(&self, namespace: &str, id: &str) -> Arc<Pod> {
        let mut pods = self.pods.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = pods.get(id) {
            return p.clone();
        }
        let host = self.host.clone();
        // Its directories' name, which never changes: a VM that replaces a crashed one
        // finds the pod's disk.
        let name = crate::service::task_dir_name(namespace, &format!("pod-{id}"));
        let pod = Arc::new_cyclic(|me: &std::sync::Weak<Pod>| {
            let me = me.clone();
            Pod::new(Box::new(move |v, shape| {
                let pod = me.upgrade().ok_or_else(|| Error::Internal("the pod is gone".into()))?;
                host.boot(&pod, &name, v, shape)
            }))
        });
        pods.insert(id.into(), pod.clone());
        pod
    }
}

impl Default for LinuxBackend {
    fn default() -> Self {
        Self::new()
    }
}

fn exe() -> Result<PathBuf> {
    std::env::current_exe().map_err(|e| Error::Internal(format!("finding the shim's binary: {e}")))
}

fn code(status: ExitStatus) -> u32 {
    use std::os::unix::process::ExitStatusExt;
    match (status.code(), status.signal()) {
        (Some(c), _) => c as u32,
        (None, Some(s)) => 128 + s as u32,
        _ => EXIT_LOST,
    }
}

/// A pidfd for a child just spawned (not yet reaped, so the pid is still its own).
fn pidfd(pid: u32) -> Result<OwnedFd> {
    let p = Pid::from_raw(pid as i32).ok_or_else(|| Error::Internal("no pid".into()))?;
    pidfd_open(p, PidfdFlags::empty()).map_err(|e| Error::Internal(format!("pidfd for {pid}: {e}")))
}

/// Signals a child through its pidfd: once it is reaped the pidfd stays its own, and a
/// signal can never reach another process that reused the pid.
pub(super) fn signal_pidfd(fd: &OwnedFd, sig: i32) -> Result<()> {
    let sig = Signal::from_named_raw(sig).ok_or_else(|| Error::invalid(format!("signal {sig}")))?;
    match pidfd_send_signal(fd, sig) {
        Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
        Err(e) => Err(Error::Internal(format!("signalling a child: {e}"))),
    }
}

/// A directory (and its missing parents) with `mode`.
fn dir(path: &Path, mode: u32) -> Result<()> {
    fs::DirBuilder::new().recursive(true).mode(mode).create(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

/// Reaps `child`: its exit code.
pub(super) fn wait_code(child: &mut Child) -> u32 {
    child.wait().map_or(EXIT_LOST, code)
}

/// The pod sandbox's process.
struct Pause {
    pid: u32,
    pidfd: OwnedFd,
    child: Mutex<Child>,
    /// Its pod, whose VM ends with it.
    group: Option<String>,
    pods: Pods,
}

impl Process for Pause {
    fn pid(&self) -> u32 {
        self.pid
    }
    fn start(&self) -> Result<()> {
        Ok(())
    }
    fn signal(&self, sig: i32) -> Result<()> {
        signal_pidfd(&self.pidfd, sig)
    }
    fn resize(&self, _rows: u16, _cols: u16) -> Result<()> {
        Ok(())
    }
    fn close_stdin(&self) -> Result<()> {
        Ok(())
    }
    fn wait(&self) -> u32 {
        let code = wait_code(&mut self.child.lock().unwrap_or_else(|e| e.into_inner()));
        let pod = self
            .group
            .as_ref()
            .and_then(|g| self.pods.lock().unwrap_or_else(|e| e.into_inner()).remove(g));
        if let Some(p) = pod {
            p.stop();
        }
        code
    }
}

impl Host {
    fn spawn(&self, cmd: Command, inherit: &[BorrowedFd<'_>]) -> Result<Child> {
        spawn_with(&self.spawner, cmd, inherit)
    }

    fn attach(&self, netns: &Path, v: &VmLaunch, account: &Account) -> Result<Option<PodNet>> {
        let m = fs::metadata(netns).map_err(|e| Error::Internal(format!("the pod netns {}: {e}", netns.display())))?;
        let key = (m.dev(), m.ino());
        let mut attached = self.attached.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pod) = attached.get(&key) {
            return Ok(pod.clone());
        }
        let node = attach::node_addresses()?;
        let pod = attach::attach(netns, account, &v.settings.egress_allow, &node)?;
        attached.insert(key, pod.clone());
        Ok(pod)
    }

    /// Removes a pod's disk as its owner (root deletes nothing in the kiln user's store,
    /// design §8): `containerd-shim-kiln-v1 cleanup <dir>` run as that user.
    fn remove_as_owner(&self, dir: &Path, owner: &Account) {
        use std::os::unix::process::CommandExt;
        let Ok(exe) = exe() else { return };
        let mut cmd = Command::new(exe);
        cmd.arg("cleanup")
            .arg(dir)
            .uid(owner.uid)
            .gid(owner.gid)
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        // Through the spawner, as every child: no other child's inheritable fd reaches it.
        let status = self.spawn(cmd, &[]).and_then(|mut c| c.wait().map_err(Error::from));
        if !status.as_ref().is_ok_and(|s| s.success()) {
            log::warn!("removing the pod's disk {}: {status:?}", dir.display());
        }
    }

    /// Spawns the server of a pod's shares, in the pod's cgroup.
    fn spawn_shares(&self, cgroup: Option<&Path>) -> Result<ShareServer> {
        let (control, theirs) = kiln_share::server::pair()?;
        let mut cmd = Command::new(exe()?);
        cmd.arg("share")
            .args(cgroup)
            .env_clear()
            .env(FD_ENV, theirs.as_raw_fd().to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        let child = self.spawn(cmd, &[theirs.as_fd()])?;
        Ok(ShareServer { control, child })
    }

    /// Spawns the worker that boots the pod's VM, whose first container is `v`.
    fn boot(self: &Arc<Self>, pod: &Pod, name: &str, v: &VmLaunch, shape: Shape) -> Result<Arc<Vm>> {
        let read = |p: &str| fs::read_to_string(p).map_err(|e| Error::Config(format!("{p}: {e}")));
        let account = passwd::lookup(&read("/etc/passwd")?, &read("/etc/group")?, &v.settings.user)?;
        let net = match &v.netns {
            Some(ns) => self.attach(ns, v, &account)?,
            None => None,
        };
        let scratch_dir = v.settings.store.join("shim-scratch").join(name);
        let host = self.clone();
        let (dir_, owner) = (scratch_dir.clone(), account.clone());
        pod.at_end(Box::new(move || host.remove_as_owner(&dir_, &owner)));
        let state = Path::new(STATE);
        // Traversable (not listable) by the kiln user, whose own directory is inside.
        dir(state, 0o711)?;
        dir(&state.join("vm"), 0o711)?;
        let vm_dir = state.join("vm").join(name);
        // The worker does root work in it (the layer mount points) before it hands it to the
        // kiln user, so it starts fresh and root's own: a leftover (a crashed shim's) may hold
        // that user's symlinks, and `create` fails rather than reuse whatever raced in.
        // `remove_dir_all` does not follow symlinks.
        let _ = fs::remove_dir_all(&vm_dir);
        fs::DirBuilder::new().mode(0o700).create(&vm_dir)?;
        let plan = WorkerPlan {
            account: account.clone(),
            kernel: v.settings.kernel.clone(),
            init: v.settings.init.clone(),
            vmm: v.settings.vmm.name().into(),
            cpus: shape.cpus,
            max_cpus: shape.max_cpus,
            memory_mib: shape.memory_mib,
            hotplug_mib: shape.hotplug_mib,
            boot_timeout_secs: v.settings.boot_timeout.as_secs(),
            layers: v.layers.clone(),
            hostname: v.pod.hostname.clone().unwrap_or_else(|| "kiln".into()),
            netns: v.netns.clone(),
            network: net.as_ref().map(|p| netconf::guest_network(p, &v.resolv)),
            pod: net,
            cgroup: v.pod.cgroup.clone(),
            vm_dir: vm_dir.clone(),
            scratch: scratch_dir.join("scratch.img"),
            scratch_bytes: v.settings.scratch_disk + v.settings.pod_disk,
        };
        let (ours, theirs) = UnixStream::pair()?;
        let (fds_ours, fds_theirs) = fdpass::pair()?;
        let mut cmd = Command::new(exe()?);
        cmd.arg("vm")
            .env(FD_ENV, theirs.as_raw_fd().to_string())
            .env(FDS_ENV, fds_theirs.as_raw_fd().to_string())
            .env("HOME", &account.home)
            .env("USER", &account.name)
            .env("LOGNAME", &account.name)
            .env("KILN_HOME", &v.settings.store)
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        // Its end is closed in the shim as soon as it is forked, so no later child gets it.
        let spawned = self.spawn(cmd, &[theirs.as_fd(), fds_theirs.as_fd()]);
        drop(theirs);
        drop(fds_theirs);
        let child = spawned?;
        let mut worker = Worker {
            pidfd: pidfd(child.id())?,
            child,
            tx: ours,
            fds: fds_ours,
            vm_dir,
        };
        // A worker that is gone says so where the VM waits for it.
        if let Err(e) = send(&mut worker.tx, &plan) {
            log::warn!("sending the VM worker its plan: {e}");
        }
        let (host, cgroup) = (self.clone(), v.pod.cgroup.clone());
        Vm::new(
            worker,
            v.layers.clone(),
            shape,
            Box::new(move || host.spawn_shares(cgroup.as_deref())),
        )
    }
}

impl Backend for LinuxBackend {
    fn create(&self, task: &CreateTask) -> Result<Arc<dyn Process>> {
        match &task.launch {
            Launch::Pause { netns } => self.pause(netns.as_deref(), task.group.clone()),
            Launch::Vm(v) => match &task.group {
                Some(g) => self.pod(&v.namespace, g).container(v, &task.stdio, false),
                None => {
                    let pod = self.pod(&v.namespace, &task.id);
                    // The container holds it, and ends it.
                    self.pods.lock().unwrap_or_else(|e| e.into_inner()).remove(&task.id);
                    pod.container(v, &task.stdio, true)
                }
            },
        }
    }
}
