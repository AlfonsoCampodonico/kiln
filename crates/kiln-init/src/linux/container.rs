//! One container of a pod: its root, assembled in init's mount namespace, and its
//! processes, started in namespaces of their own (mount, cgroup and, unless the pod
//! shares one, PID). What containerd's runc does for a container, with what the VM makes
//! moot left out (user namespaces, seccomp, a device cgroup).

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::thread::JoinHandle;

use kiln_proto::{Config, ContainerStart, ExecStart, ExecStream, Layers, Privileges, Process, VolumeKind, port};
use rustix::fs::{AtFlags, Mode, OFlags};
use rustix::io::Errno;
use rustix::mount::{
    MountFlags, MountPropagationFlags, OpenTreeFlags, UnmountFlags, mount, mount_bind, mount_remount, open_tree,
};
use rustix::pipe::PipeFlags;
use rustix::process::{Gid, Pid, Uid};
use rustix::thread::{CapabilitySet, LinkNameSpaceType, UnshareFlags};

use super::cgroup::Cgroup;
use super::mounts::{Mounts, PROC_MASKED, PROC_READONLY, clone_tree, minimal_dev, new_fs};
use super::process::{Ends, connect, stdio};
use super::share;
use super::storage::mkdir;
use crate::error::{Context, Failure, Result};
use crate::overlay::{layer_dir, step_mount_data};
use crate::passwd::{Identity, resolve};

/// Where containers' roots are assembled, by id.
pub const CONTAINERS: &str = "/kiln/c";
/// Their writable layers, on the scratch disk.
pub const UPPERS: &str = "/kiln/rw/c";
/// The pod's emptyDirs, on the scratch disk: they outlive containers, and a VM that is
/// started again for the same pod finds them.
pub const VOLUMES: &str = "/kiln/rw/volumes";

const CAP_MKNOD: u64 = 1 << 27;

/// What a pod's containers share.
pub struct Shared {
    pub config: Config,
    /// `/dev/shm` of every container, as Kubernetes has it.
    shm: OwnedFd,
    /// The memory-backed emptyDirs, by name.
    tmpfs: Mutex<HashMap<String, OwnedFd>>,
}

impl Shared {
    pub fn new(config: &Config) -> Result<Shared> {
        Ok(Shared {
            config: config.clone(),
            shm: new_fs("tmpfs", None, &[("mode", "1777")], &[], false)?,
            tmpfs: Mutex::default(),
        })
    }
}

/// Where a files volume's content is: its directory, or its single file.
pub type FilesAt = HashMap<u32, String>;

/// A running container, for the supervisor.
pub struct Running {
    pub pid: Pid,
    pub root: Root,
    pub cgroup: Cgroup,
    pub outputs: Vec<JoinHandle<()>>,
    pub tty: Option<OwnedFd>,
    /// `None` when its process ended before init could open them.
    pub spaces: Option<Spaces>,
}

/// A running container's namespaces, for its execs.
pub struct Spaces {
    pid: OwnedFd,
    mount: OwnedFd,
    cgroup: OwnedFd,
}

/// A running exec.
pub struct Spawned {
    pub pid: Pid,
    pub outputs: Vec<JoinHandle<()>>,
    pub tty: Option<OwnedFd>,
}

/// A container's root in init's namespace, and everything mounted for it.
pub struct Root {
    dir: String,
    upper: String,
    /// What is under `<dir>/root`.
    inner: Option<Mounts>,
    /// Mount points of `dir`, in the order they were mounted.
    mounted: Vec<String>,
    /// The container's own terminals.
    devpts: Option<OwnedFd>,
}

impl Root {
    fn path(&self) -> String {
        format!("{}/root", self.dir)
    }

    fn build(shared: &Shared, c: &ContainerStart, files: &FilesAt) -> Result<Root> {
        let mut root = Root {
            dir: format!("{CONTAINERS}/{}", c.id),
            upper: format!("{UPPERS}/{}", c.id),
            inner: None,
            mounted: Vec::new(),
            devpts: None,
        };
        match root.assemble(shared, c, files) {
            Ok(()) => Ok(root),
            Err(f) => {
                root.remove();
                Err(f)
            }
        }
    }

    /// Mounts share `id` at `<dir>/<name>`; returns the path.
    fn share(&mut self, id: u32, name: &str) -> Result<String> {
        let at = format!("{}/{name}", self.dir);
        mkdir(&at)?;
        share::attach(id, &at)?;
        self.mounted.push(at.clone());
        Ok(at)
    }

    fn assemble(&mut self, shared: &Shared, c: &ContainerStart, files: &FilesAt) -> Result<()> {
        for dir in [&self.dir, &self.path(), &self.upper] {
            mkdir(dir)?;
        }
        let lowers = match c.layers {
            Layers::Disks {} => (0..shared.config.layers as usize).map(layer_dir).collect(),
            Layers::Share { share, count } => {
                let from = self.share(share, "image")?;
                let mut lowers = Vec::new();
                for n in 0..count {
                    let at = format!("{}/{n}", self.dir);
                    mkdir(&at)?;
                    // A layer is a file here, not a disk: erofs reads it itself.
                    mount(format!("{from}/{n}"), at.as_str(), "erofs", MountFlags::RDONLY, None)
                        .context(format!("mount image layer {n}"))?;
                    self.mounted.push(at.clone());
                    lowers.push(at);
                }
                lowers
            }
        };
        let (upper, work) = (format!("{}/upper", self.upper), format!("{}/work", self.upper));
        mkdir(&upper)?;
        mkdir(&work)?;
        let data = CString::new(step_mount_data(&lowers, &upper, &work)?).expect("no NUL in paths");
        let flags = if c.privileges.privileged() {
            MountFlags::empty()
        } else {
            // No device cgroup keeps a node an image brings from being opened.
            MountFlags::NODEV
        };
        mount("overlay", self.path(), "overlay", flags, data.as_c_str()).context("mount the container's root")?;
        self.mounted.push(self.path());
        self.inner = Some(Mounts::new(&self.path())?);
        self.api(shared, c)?;
        self.etc(&shared.config)?;
        for (n, v) in (c.first_volume..).zip(&c.volumes) {
            self.volume(shared, n, v, files)
                .map_err(|f| Failure::msg(format!("volume {}: {f}", v.path)))?;
        }
        if let Some(dir) = c.process.working_dir.as_deref() {
            self.workdir(dir)?;
        }
        Ok(())
    }

    fn inner(&mut self) -> &mut Mounts {
        self.inner.as_mut().expect("the root is mounted")
    }

    /// Everything of the kernel's but `/proc` and the cgroup hierarchy, which the
    /// container's first process mounts from inside its namespaces.
    fn api(&mut self, shared: &Shared, c: &ContainerStart) -> Result<()> {
        let privileged = c.privileges.privileged();
        let m = self.inner();
        for dir in ["proc", "sys", "dev"] {
            // Mounting through an image's symlink would put it elsewhere: runc refuses too.
            if let Err(e) = m.resolve(dir, rustix::fs::ResolveFlags::NO_SYMLINKS)
                && e != Errno::NOENT
            {
                return Err(e).context(format!("the image's /{dir}"));
            }
        }
        m.target("/proc", true)?;
        m.attach(new_fs("sysfs", None, &[], &[], !privileged)?, "/sys", true)?;
        if privileged {
            // Privileged: the VM's own devices.
            let dev = rustix::mount::fsopen("devtmpfs", rustix::mount::FsOpenFlags::FSOPEN_CLOEXEC)
                .and_then(|fs| {
                    rustix::mount::fsconfig_create(&fs)?;
                    rustix::mount::fsmount(
                        &fs,
                        rustix::mount::FsMountFlags::FSMOUNT_CLOEXEC,
                        rustix::mount::MountAttrFlags::MOUNT_ATTR_NOSUID,
                    )
                })
                .context("mount /dev")?;
            m.attach(dev, "/dev", true)?;
        } else {
            m.attach(minimal_dev(false)?, "/dev", true)?;
        }
        let pts = new_fs(
            "devpts",
            None,
            &[("ptmxmode", "0666"), ("mode", "0620"), ("gid", "5")],
            &["newinstance"],
            false,
        )?;
        let keep = rustix::io::fcntl_dupfd_cloexec(&pts, 0).context("dup the terminals' mount")?;
        m.attach(pts, "/dev/pts", true)?;
        m.attach(clone_mount(&shared.shm)?, "/dev/shm", true)?;
        m.attach(new_fs("mqueue", None, &[], &[], false)?, "/dev/mqueue", true)?;
        self.devpts = Some(keep);
        Ok(())
    }

    /// `/etc/hostname`, `/etc/hosts` and `/etc/resolv.conf`, replacing the image's.
    fn etc(&mut self, config: &Config) -> Result<()> {
        let net = config.network.as_ref();
        let etc = self.inner().target("/etc", true)?;
        for (name, text) in [
            ("hostname", crate::etc::hostname(&config.hostname)),
            ("hosts", crate::etc::hosts(&config.hostname, net)),
            ("resolv.conf", crate::etc::resolv_conf(net)),
        ] {
            match rustix::fs::unlinkat(&etc, name, AtFlags::empty()) {
                Ok(()) | Err(Errno::NOENT) => {}
                Err(e) => return Err(e).context(format!("replace /etc/{name}")),
            }
            let fd = rustix::fs::openat(
                &etc,
                name,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o644),
            )
            .context(format!("create /etc/{name}"))?;
            File::from(fd)
                .write_all(text.as_bytes())
                .context(format!("write /etc/{name}"))?;
        }
        Ok(())
    }

    /// The working directory, created when missing, as runc does.
    fn workdir(&mut self, dir: &str) -> Result<()> {
        self.inner()
            .target(dir, true)
            .map(drop)
            .map_err(|f| Failure::msg(format!("the working directory {dir}: {f}")))
    }

    fn volume(&mut self, shared: &Shared, n: u32, v: &kiln_proto::Volume, files: &FilesAt) -> Result<()> {
        let mut read_only = v.read_only;
        let (tree, dir) = match &v.kind {
            VolumeKind::Files { file } => {
                read_only = true;
                let at = files
                    .get(&n)
                    .ok_or_else(|| Failure::msg("the host sent no files for it"))?;
                (clone_tree(at)?, !file)
            }
            VolumeKind::EmptyDir { name, sub_path } => {
                let at = format!("{VOLUMES}/{name}");
                empty_dir(&at)?;
                match sub_path {
                    None => (clone_tree(&at)?, true),
                    Some(sub) => {
                        // What kubelet does for a host's: made when missing, and never
                        // outside the volume, whatever the containers put there.
                        let mut volume = Mounts::new(&at)?;
                        let dir = volume
                            .resolve(sub, rustix::fs::ResolveFlags::empty())
                            .is_ok_and(|fd| is_dir(&fd))
                            || volume
                                .resolve(sub, rustix::fs::ResolveFlags::empty())
                                .is_err_and(|e| e == Errno::NOENT);
                        let at = volume.target(sub, dir)?;
                        (clone_mount(&at)?, dir)
                    }
                }
            }
            VolumeKind::Tmpfs { size_bytes, name } => {
                let make = || {
                    let size = size_bytes.map(|n| n.to_string());
                    let mut opts = vec![("mode", "1777")];
                    if let Some(size) = &size {
                        opts.push(("size", size));
                    }
                    new_fs("tmpfs", None, &opts, &[], false)
                };
                let tree = match name {
                    None => make()?,
                    Some(name) => {
                        let mut all = shared.tmpfs.lock().unwrap_or_else(|e| e.into_inner());
                        if !all.contains_key(name) {
                            all.insert(name.clone(), make()?);
                        }
                        clone_mount(&all[name])?
                    }
                };
                (tree, true)
            }
            VolumeKind::Share { share, file } => {
                let at = self.share(*share, &format!("v{n}"))?;
                let at = if *file { format!("{at}/0") } else { at };
                (clone_tree(&at)?, !file)
            }
        };
        let m = self.inner();
        if read_only {
            // Read-only before it is anywhere a process could reach it.
            let fd = tree.as_raw_fd();
            m.attach(tree, &v.path, dir)?;
            mount_remount(
                format!("/proc/self/fd/{fd}").as_str(),
                MountFlags::BIND | MountFlags::RDONLY | MountFlags::NOSUID | MountFlags::NODEV,
                "",
            )
            .context("make it read-only")?;
        } else {
            m.attach(tree, &v.path, dir)?;
        }
        Ok(())
    }

    /// Unmounts and deletes everything of the container's.
    pub fn remove(mut self) {
        self.devpts = None;
        if let Some(m) = self.inner.take() {
            m.teardown();
        }
        for at in self.mounted.iter().rev() {
            if let Err(e) = rustix::mount::unmount(at.as_str(), UnmountFlags::DETACH) {
                eprintln!("kiln-init: unmount {at}: {e}");
            }
        }
        for dir in [&self.dir, &self.upper] {
            if let Err(e) = std::fs::remove_dir_all(dir) {
                eprintln!("kiln-init: remove {dir}: {e}");
            }
        }
    }

    /// The user `process` runs as, from the container's own files as they are now.
    fn identity(&self, process: &Process, privileges: &Privileges) -> Result<Identity> {
        let m = Mounts::new(&self.path())?;
        let mut id = resolve(process.user.as_deref(), &m.read("/etc/passwd")?, &m.read("/etc/group")?)?;
        for g in &privileges.groups {
            if !id.groups.contains(g) {
                id.groups.push(*g);
            }
        }
        Ok(id)
    }

    fn pty(&self) -> Result<OwnedFd> {
        let pts = self
            .devpts
            .as_ref()
            .ok_or_else(|| Failure::msg("the container has no terminals"))?;
        rustix::fs::openat(
            pts,
            "ptmx",
            OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .context("open the container's ptmx")
    }
}

fn is_dir(fd: &OwnedFd) -> bool {
    rustix::fs::fstat(fd)
        .is_ok_and(|st| rustix::fs::FileType::from_raw_mode(st.st_mode) == rustix::fs::FileType::Directory)
}

/// A detached copy of the mount, or the part of it, that `fd` refers to.
fn clone_mount(fd: &OwnedFd) -> Result<OwnedFd> {
    open_tree(
        fd,
        "",
        OpenTreeFlags::OPEN_TREE_CLONE | OpenTreeFlags::OPEN_TREE_CLOEXEC | OpenTreeFlags::AT_EMPTY_PATH,
    )
    .context("clone a mount")
}

/// An emptyDir: world-writable, as kubelet makes them, so that any user of the pod can
/// use it.
fn empty_dir(at: &str) -> Result<()> {
    match rustix::fs::mkdir(at, Mode::from_raw_mode(0o777)) {
        // mkdir applies init's umask.
        Ok(()) => rustix::fs::chmod(at, Mode::from_raw_mode(0o777)).context(format!("chmod {at}")),
        Err(Errno::EXIST) => Ok(()),
        Err(e) => Err(e).context(format!("create {at}")),
    }
}

/// Starts container `c`. Runs in a thread of its own, which it leaves with another PID
/// namespace for its children: the thread must end after it.
pub fn start(shared: &Shared, c: &ContainerStart, files: &FilesAt) -> Result<Running> {
    let root = Root::build(shared, c, files)?;
    let cgroup = match Cgroup::create(c.id) {
        Ok(g) => g,
        Err(f) => {
            root.remove();
            return Err(f);
        }
    };
    let launched = cgroup.limit(&c.limits, None).and_then(|()| {
        let into = Into::New {
            root: CString::new(root.path()).expect("no NUL"),
            privileged: c.privileges.privileged(),
            own_pids: !c.pod_pids,
        };
        launch(
            shared,
            &root,
            &cgroup,
            into,
            Spec {
                id: c.id,
                process: &c.process,
                privileges: &c.privileges,
                tty: c.tty,
                stdin: c.stdin,
            },
        )
    });
    match launched {
        Ok(s) => Ok(Running {
            spaces: Spaces::of(s.pid),
            pid: s.pid,
            root,
            cgroup,
            outputs: s.outputs,
            tty: s.tty,
        }),
        Err(f) => {
            cgroup.end();
            cgroup.remove();
            root.remove();
            Err(f)
        }
    }
}

/// Starts exec `e` in a running container. Runs in a thread of its own, like [`start`].
pub fn exec(shared: &Shared, c: &Running, e: &ExecStart, privileges: &Privileges) -> Result<Spawned> {
    let spaces = c
        .spaces
        .as_ref()
        .ok_or_else(|| Failure::msg("the container has exited"))?;
    let dup = |fd: &OwnedFd| rustix::io::fcntl_dupfd_cloexec(fd, 0).context("dup a namespace");
    let into = Into::Join {
        pid: dup(&spaces.pid)?,
        mount: dup(&spaces.mount)?,
        cgroup: dup(&spaces.cgroup)?,
    };
    launch(
        shared,
        &c.root,
        &c.cgroup,
        into,
        Spec {
            id: e.id,
            process: &e.process,
            privileges,
            tty: e.tty,
            stdin: e.stdin,
        },
    )
}

impl Spaces {
    fn of(pid: Pid) -> Option<Spaces> {
        let open = |name: &str| {
            rustix::fs::open(
                format!("/proc/{}/ns/{name}", pid.as_raw_nonzero()),
                OFlags::RDONLY | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .ok()
        };
        Some(Spaces {
            pid: open("pid")?,
            mount: open("mnt")?,
            cgroup: open("cgroup")?,
        })
    }
}

/// Sets the PID namespace of this thread's next child. The thread can start no other
/// thread from then on (`clone` refuses), so this comes right before the child.
fn pid_namespace(into: &Into) -> Result<()> {
    match into {
        Into::New { own_pids: false, .. } => Ok(()),
        // SAFETY: only the PID namespace of this thread's future children: no descriptor
        // table is unshared.
        #[allow(unsafe_code)]
        Into::New { .. } => {
            unsafe { rustix::thread::unshare_unsafe(UnshareFlags::NEWPID) }.context("make a PID namespace")
        }
        Into::Join { pid, .. } => {
            rustix::thread::move_into_link_name_space(pid.as_fd(), Some(LinkNameSpaceType::ProcessID))
                .context("enter the container's PID namespace")
        }
    }
}

struct Spec<'a> {
    id: u32,
    process: &'a Process,
    privileges: &'a Privileges,
    tty: Option<kiln_proto::WindowSize>,
    stdin: bool,
}

/// How the child gets into its container.
enum Into {
    /// The container's first process: into its root, in new namespaces.
    New {
        root: CString,
        privileged: bool,
        /// A PID namespace of its own, or the pod's (init's).
        own_pids: bool,
    },
    /// An exec: into the namespaces of the first one.
    Join {
        pid: OwnedFd,
        mount: OwnedFd,
        cgroup: OwnedFd,
    },
}

fn launch(shared: &Shared, root: &Root, cgroup: &Cgroup, into: Into, spec: Spec<'_>) -> Result<Spawned> {
    let id = root.identity(spec.process, spec.privileges)?;
    let env = crate::env::build(&spec.process.env, &id.home, &shared.config.hostname, spec.tty.is_some());
    let open = |s: ExecStream| {
        let mut v = connect(port::EXEC)?;
        v.write_all(&s.header(spec.id))
            .context("send a process's stream header")?;
        Ok(v)
    };
    let Ends {
        stdin,
        stdout,
        stderr,
        outputs,
        master,
    } = stdio(spec.tty, spec.stdin, &id, &|| root.pty(), &open, None)?;
    let argv = spec.process.argv();
    let mut cmd = Command::new(argv[0]);
    cmd.args(&argv[1..])
        .env_clear()
        .envs(env.iter().filter_map(|e| e.split_once('=')))
        .stdin(stdin.map_or_else(Stdio::null, Stdio::from))
        .stdout(stdout)
        .stderr(stderr);
    pid_namespace(&into)?;
    let (failed, report) = rustix::pipe::pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK).context("pipe")?;
    hook(
        &mut cmd,
        Hook {
            report,
            procs: cgroup.procs()?,
            into,
            capabilities: if spec.privileges.privileged() {
                spec.privileges.capabilities
            } else {
                spec.privileges.capabilities & !CAP_MKNOD
            },
            no_new_privileges: spec.privileges.no_new_privileges,
            workdir: CString::new(spec.process.working_dir.as_deref().unwrap_or("/"))
                .map_err(|_| Failure::msg("a NUL in the working directory"))?,
            groups: id.groups.iter().map(|&g| Gid::from_raw(g)).collect(),
            uid: Uid::from_raw(id.uid),
            gid: Gid::from_raw(id.gid),
            tty: spec.tty.is_some(),
        },
    );
    let child = cmd.spawn().map_err(|e| {
        let mut step = [0u8; 1];
        match rustix::io::read(&failed, &mut step) {
            Ok(1) => {
                let step = STEPS.get(usize::from(step[0])).copied().unwrap_or("set up");
                Failure::os(format!("start {}: {step}", argv[0]), &e)
            }
            _ => Failure {
                errno: e.raw_os_error(),
                message: format!("exec {}: {e}", argv[0]),
                exec: true,
            },
        }
    })?;
    // Closes init's copies of the child's stdio.
    drop(cmd);
    Ok(Spawned {
        pid: Pid::from_raw(child.id() as i32).expect("a child's pid is positive"),
        outputs,
        tty: master,
    })
}

struct Hook {
    report: OwnedFd,
    procs: OwnedFd,
    into: Into,
    capabilities: u64,
    no_new_privileges: bool,
    workdir: CString,
    groups: Vec<Gid>,
    uid: Uid,
    gid: Gid,
    tty: bool,
}

/// What the child was doing when its setup failed.
const STEPS: [&str; 14] = [
    "join the container's cgroup",
    "make its namespaces",
    "enter its root",
    "mount /proc",
    "protect /proc",
    "mount /sys/fs/cgroup",
    "enter its namespaces",
    "enter the working directory",
    "make a session",
    "take the terminal",
    "drop capabilities",
    "set its user and groups",
    "set no_new_privs",
    "leave init's root",
];

/// In the child, before exec.
fn hook(cmd: &mut Command, h: Hook) {
    let c = |p: &[&str]| -> Vec<CString> { p.iter().map(|s| CString::new(*s).expect("no NUL")).collect() };
    let (read_only, masked) = (c(&PROC_READONLY), c(&PROC_MASKED));
    let run = move || -> std::io::Result<()> {
        let step = |n: u8, r: rustix::io::Result<()>| {
            r.map_err(|e| {
                let _ = rustix::io::write(&h.report, &[n]);
                std::io::Error::from(e)
            })
        };
        step(0, rustix::io::write(&h.procs, b"0").map(drop))?;
        match &h.into {
            Into::New { root, privileged, .. } => {
                // SAFETY: mount and cgroup namespaces only (not `CLONE_FILES`), and the
                // child is single-threaded.
                #[allow(unsafe_code)]
                step(1, unsafe {
                    rustix::thread::unshare_unsafe(UnshareFlags::NEWNS | UnshareFlags::NEWCGROUP)
                })?;
                step(
                    1,
                    rustix::mount::mount_change(c"/", MountPropagationFlags::PRIVATE | MountPropagationFlags::REC),
                )?;
                step(2, rustix::process::chdir(root.as_c_str()))?;
                step(2, rustix::process::pivot_root(c".", c"."))?;
                step(13, rustix::mount::unmount(c".", UnmountFlags::DETACH))?;
                step(2, rustix::process::chdir(c"/"))?;
                let hard = MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC;
                step(3, mount(c"proc", c"/proc", c"proc", hard, None))?;
                let mut cgroup = hard;
                if !privileged {
                    for path in &read_only {
                        step(4, protect(path))?;
                    }
                    for path in &masked {
                        step(4, mask(path))?;
                    }
                    cgroup |= MountFlags::RDONLY;
                }
                step(5, mount(c"cgroup2", c"/sys/fs/cgroup", c"cgroup2", cgroup, None))?;
            }
            Into::Join { mount, cgroup, .. } => {
                for (fd, kind) in [
                    (cgroup, LinkNameSpaceType::ControlGroup),
                    (mount, LinkNameSpaceType::Mount),
                ] {
                    step(6, rustix::thread::move_into_link_name_space(fd.as_fd(), Some(kind)))?;
                }
            }
        }
        step(8, rustix::process::setsid().map(drop))?;
        if h.tty {
            step(9, rustix::process::ioctl_tiocsctty(rustix::stdio::stdin()))?;
        }
        for n in 0..64u32 {
            if h.capabilities & (1 << n) == 0 {
                match rustix::thread::remove_capability_from_bounding_set(CapabilitySet::from_bits_retain(1 << n)) {
                    // Past the kernel's last capability.
                    Ok(()) | Err(Errno::INVAL) => {}
                    Err(e) => step(10, Err(e))?,
                }
            }
        }
        step(11, rustix::thread::set_thread_groups(&h.groups))?;
        step(11, rustix::thread::set_thread_res_gid(h.gid, h.gid, h.gid))?;
        // Before the user changes, as root may enter it where the user may not (runc
        // tries both).
        step(7, rustix::process::chdir(h.workdir.as_c_str()))?;
        step(11, rustix::thread::set_thread_res_uid(h.uid, h.uid, h.uid))?;
        if h.no_new_privileges {
            step(12, rustix::thread::set_no_new_privs(true))?;
        }
        Ok(())
    };
    // SAFETY: the hook runs in the forked child before exec. It only makes raw system
    // calls through rustix on values moved in beforehand (a failure writes one byte to a
    // pipe and converts an errno): no allocation, locks or state shared with the parent's
    // threads.
    #[allow(unsafe_code)]
    unsafe {
        cmd.pre_exec(run);
    }
}

/// Binds `path` onto itself read-only; one the kernel lacks is skipped.
fn protect(path: &CStr) -> rustix::io::Result<()> {
    match mount_bind(path, path) {
        Ok(()) => mount_remount(
            path,
            MountFlags::BIND | MountFlags::RDONLY | MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
            c"",
        ),
        Err(Errno::NOENT) => Ok(()),
        Err(e) => Err(e),
    }
}

/// Covers `path`: a file with `/dev/null`, a directory with an empty one.
fn mask(path: &CStr) -> rustix::io::Result<()> {
    match mount_bind(c"/dev/null", path) {
        Err(Errno::NOENT) => Ok(()),
        Err(Errno::NOTDIR) => mount(
            c"tmpfs",
            path,
            c"tmpfs",
            MountFlags::RDONLY | MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
            c"size=4k,mode=0555",
        ),
        r => r,
    }
}
