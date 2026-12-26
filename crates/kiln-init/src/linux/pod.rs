//! Pod mode (protocol version 5): init runs the pod's containers side by side in one VM.
//!
//! Disks: `vda` init, `vdb` scratch, then `Config.layers` image layers, which any
//! container may use as its root; other containers' layers and the pod's host volumes
//! come over FUSE ([`super::share`]). Init keeps its own root and never pivots; each
//! container has a root, a cgroup and namespaces of its own ([`super::container`]) but
//! shares the network, the hostname, IPC and `/dev/shm`, as a pod's containers do.
//!
//! The host starts each container with `ContainerStart`, in whatever order it likes, and
//! from then on treats it as an exec: streams, signals, window sizes and `ExecExited` go
//! by its id. No container's exit ends the VM: `Shutdown` does, and kills what is left
//! (kubelet has stopped the containers one by one by then).
//!
//! Containers and execs start in threads, so a slow one (a large image, a volume on a
//! slow network) holds up nothing else. Everything a container left behind is killed
//! through its cgroup when its first process exits.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender};
use std::thread::JoinHandle;

use kiln_proto::{
    Config, ContainerStart, ContainerUpdate, ContainerUpdated, ExecExited, ExecFailed, ExecStart, ExecStarted, Exited,
    FileUpdate, GuestMessage, HostMessage, Limits, MAX_POD_PROCESSES, MAX_VOLUME_BYTES, MAX_VOLUME_FILES, Stats,
    VolumeKind, WindowSize,
};
use rustix::mount::{MountFlags, UnmountFlags, mount};
use rustix::process::{Pid, WaitStatus};
use signal_hook::consts::{SIGCHLD, SIGKILL};

use super::cgroup::{self, Cgroup};
use super::container::{self, CONTAINERS, FilesAt, Running, Shared, UPPERS, VOLUMES};
use super::process::{set_window_size, watch_signals};
use super::storage::{self, mkdir};
use super::supervise::exited;
use super::{Event, enter, host_ok, identity, send, send_exec, send_final, sys};
use crate::atomic::Writer;
use crate::error::{Context, Failure, Result};

/// Where files volumes are, by id.
const FILES: &str = "/kiln/files";

/// A start has finished, in its thread.
pub struct Spawned {
    id: u32,
    result: Result<Process>,
}

impl std::fmt::Debug for Spawned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Spawned").field("id", &self.id).finish_non_exhaustive()
    }
}

enum Process {
    Container(Box<Running>),
    Exec(container::Spawned),
}

/// A start under way.
struct Starting {
    limits: Option<Limits>,
    /// Its files volumes.
    files: Vec<u32>,
    /// Signals that arrived before it had a process.
    signals: Vec<i32>,
}

struct Container {
    running: Arc<Running>,
    limits: Limits,
    files: Vec<u32>,
    outputs: Vec<JoinHandle<()>>,
}

struct Exec {
    id: u32,
    outputs: Vec<JoinHandle<()>>,
    tty: Option<OwnedFd>,
}

struct Pod {
    shared: Arc<Shared>,
    events: Sender<Event>,
    containers: HashMap<u32, Container>,
    execs: HashMap<Pid, Exec>,
    starting: HashMap<u32, Starting>,
    /// Children reaped while a start that may be theirs is under way.
    early: Vec<(Pid, WaitStatus)>,
    files: HashMap<u32, Writer>,
}

pub fn run(config: &Config, events: Sender<Event>, rx: &Receiver<Event>) -> Result<()> {
    enter(3)?;
    let scratch = storage::mount_base(config, 2)?;
    serve(config, events, rx)?;
    storage::finish(&scratch);
    send_final(&GuestMessage::Exited(Exited::main(false, 0)))
}

/// Stages 4 to 7, with `/kiln` mounted: until the pod is over and nothing of it runs.
fn serve(config: &Config, events: Sender<Event>, rx: &Receiver<Event>) -> Result<()> {
    enter(4)?;
    cgroup::init()?;
    enter(5)?;
    identity::network(config)?;
    // containerd's default for a pod: its users may listen on any port.
    let _ = std::fs::write("/proc/sys/net/ipv4/ip_unprivileged_port_start", "0");
    enter(6)?;
    let mut pod = Pod::new(config, events.clone())?;
    watch_signals(events)?;
    host_ok()?;
    send(&GuestMessage::Running)?;
    enter(7)?;
    pod.supervise(rx)?;
    sys::kill_all();
    sys::reap_all();
    Ok(())
}

impl Pod {
    fn new(config: &Config, events: Sender<Event>) -> Result<Pod> {
        // A VM started again for the same pod finds its volumes, and what its
        // predecessor's containers left.
        match std::fs::remove_dir_all(UPPERS) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(Failure::os("remove the last VM's containers", &e));
            }
            _ => {}
        }
        for dir in [CONTAINERS, UPPERS, VOLUMES, FILES] {
            mkdir(dir)?;
        }
        Ok(Pod {
            shared: Arc::new(Shared::new(config)?),
            events,
            containers: HashMap::new(),
            execs: HashMap::new(),
            starting: HashMap::new(),
            early: Vec::new(),
            files: HashMap::new(),
        })
    }

    /// Until `Shutdown`, or SIGINT or SIGTERM to init.
    fn supervise(&mut self, rx: &Receiver<Event>) -> Result<()> {
        loop {
            match rx
                .recv()
                .expect("the signal thread holds a sender for the life of the process")
            {
                Event::Signal(SIGCHLD) => {
                    for (pid, status) in sys::reap() {
                        if !self.ended(pid, status) && !self.starting.is_empty() {
                            self.early.push((pid, status));
                        }
                    }
                }
                Event::Signal(_) | Event::Host(HostMessage::Shutdown(_)) => return Ok(()),
                Event::Spawned(s) => self.spawned(*s),
                Event::Host(m) => self.message(m)?,
                Event::HostError(e) => return Err(Failure::msg(format!("protocol violation: {e}"))),
                Event::HostClosed => return Err(Failure::msg("the host closed the control connection")),
            }
        }
    }

    fn message(&mut self, m: HostMessage) -> Result<()> {
        match m {
            HostMessage::ContainerStart(c) => self.start(*c),
            HostMessage::ExecStart(e) => self.exec(e),
            HostMessage::ExecSignal(s) => self.signal(s.id, s.sig),
            HostMessage::ExecWindowSize(w) => {
                let tty = match self.containers.get(&w.id) {
                    Some(c) => c.running.tty.as_ref(),
                    None => self.execs.values().find(|e| e.id == w.id).and_then(|e| e.tty.as_ref()),
                };
                if let Some(master) = tty {
                    let size = WindowSize {
                        rows: w.rows,
                        cols: w.cols,
                    };
                    let _ = set_window_size(master, size);
                }
            }
            HostMessage::ContainerUpdate(u) => {
                let error = self.update(&u).err().map(|f| f.message);
                send_exec(&GuestMessage::ContainerUpdated(ContainerUpdated { id: u.id, error }));
            }
            HostMessage::StatsRequest(s) => {
                let usage = self.containers.get(&s.id).map(|c| c.running.cgroup.usage());
                send_exec(&GuestMessage::Stats(Box::new(Stats { id: s.id, usage })));
            }
            HostMessage::FileUpdate(u) => self.file(&u)?,
            HostMessage::Config(_) => return Err(Failure::msg("protocol violation: a second Config")),
            HostMessage::Suspend | HostMessage::Resume(_) => {
                return Err(Failure::msg("protocol violation: a suspend message in pod mode"));
            }
            HostMessage::Signal(_)
            | HostMessage::WindowSize(_)
            | HostMessage::RunStep(_)
            | HostMessage::Finish
            | HostMessage::Shutdown(_) => {
                return Err(Failure::msg(
                    "protocol violation: a message of another mode in pod mode",
                ));
            }
        }
        Ok(())
    }

    /// A volume's first `FileUpdate` creates it: the host sends it before the container.
    fn file(&mut self, u: &FileUpdate) -> Result<()> {
        if let Entry::Vacant(new) = self.files.entry(u.volume) {
            let at = format!("{FILES}/{}", u.volume);
            mkdir(&at)?;
            // Two generations at most, each file rounded up to whole pages.
            let size = 2 * (MAX_VOLUME_BYTES + MAX_VOLUME_FILES as u64 * 4096) + (1 << 20);
            let data = std::ffi::CString::new(format!("mode=0755,size={size}")).expect("no NUL");
            mount(
                "tmpfs",
                at.as_str(),
                "tmpfs",
                MountFlags::NOSUID | MountFlags::NODEV,
                data.as_c_str(),
            )
            .context("mount a files volume")?;
            new.insert(Writer::new(at));
        }
        // The containers keep the files they have, as when kubelet cannot write an update.
        if let Err(f) = self.files.get_mut(&u.volume).expect("just added").apply(u) {
            eprintln!("kiln-init: a volume update failed: {f}");
        }
        Ok(())
    }

    fn drop_files(&mut self, volumes: &[u32]) {
        for n in volumes {
            if self.files.remove(n).is_some() {
                let at = format!("{FILES}/{n}");
                let _ = rustix::mount::unmount(at.as_str(), UnmountFlags::DETACH);
                let _ = std::fs::remove_dir(at);
            }
        }
    }

    fn known(&self, id: u32) -> bool {
        self.starting.contains_key(&id) || self.containers.contains_key(&id) || self.execs.values().any(|e| e.id == id)
    }

    /// Why process `id` cannot be started now, if so.
    fn refuse(&self, id: u32) -> Option<String> {
        if self.known(id) {
            return Some(format!("a process with id {id} exists"));
        }
        let running = self.starting.len() + self.containers.len() + self.execs.len();
        (running >= MAX_POD_PROCESSES).then(|| format!("at most {MAX_POD_PROCESSES} processes run at once"))
    }

    fn start(&mut self, c: ContainerStart) {
        let mut files = FilesAt::new();
        let mut missing = self.refuse(c.id);
        for (n, v) in (c.first_volume..).zip(&c.volumes) {
            let VolumeKind::Files { file } = v.kind else { continue };
            let at = match self.files.get(&n) {
                None => Err(Failure::msg("the host sent none of its files")),
                Some(w) if file => w.single_file(),
                Some(w) => Ok(w.base().to_path_buf()),
            };
            match at {
                Ok(at) => drop(files.insert(n, at.to_string_lossy().into_owned())),
                Err(f) => missing = missing.or(Some(format!("volume {}: {f}", v.path))),
            }
        }
        if let Some(why) = missing {
            return send_exec(&GuestMessage::ExecFailed(ExecFailed::new(c.id, None, &why)));
        }
        if let Err(f) = cgroup::online_cpus(c.cpus) {
            eprintln!("kiln-init: {f}");
        }
        let starting = Starting {
            limits: Some(c.limits),
            files: files.keys().copied().collect(),
            signals: Vec::new(),
        };
        let shared = self.shared.clone();
        self.spawn(c.id, starting, move || {
            container::start(&shared, &c, &files).map(|r| Process::Container(Box::new(r)))
        });
    }

    fn exec(&mut self, e: ExecStart) {
        let container = e.container.as_ref().and_then(|c| self.containers.get(&c.id));
        let why = match (self.refuse(e.id), container) {
            (Some(why), _) => why,
            (None, None) => "its container is not running".into(),
            (None, Some(c)) => {
                let (shared, running) = (self.shared.clone(), c.running.clone());
                let starting = Starting {
                    limits: None,
                    files: Vec::new(),
                    signals: Vec::new(),
                };
                return self.spawn(e.id, starting, move || {
                    let privileges = &e.container.as_ref().expect("checked").privileges;
                    container::exec(&shared, &running, &e, privileges).map(Process::Exec)
                });
            }
        };
        send_exec(&GuestMessage::ExecFailed(ExecFailed::new(e.id, None, &why)));
    }

    fn spawn(&mut self, id: u32, starting: Starting, f: impl FnOnce() -> Result<Process> + Send + 'static) {
        self.starting.insert(id, starting);
        let events = self.events.clone();
        let thread = std::thread::Builder::new().name(format!("start-{id}")).spawn(move || {
            let result = f();
            let _ = events.send(Event::Spawned(Box::new(Spawned { id, result })));
        });
        if let Err(e) = thread {
            self.spawned(Spawned {
                id,
                result: Err(Failure::os("start a thread", &e)),
            });
        }
    }

    fn spawned(&mut self, s: Spawned) {
        let Some(starting) = self.starting.remove(&s.id) else {
            return;
        };
        let id = s.id;
        let pid = match s.result {
            Err(f) => {
                self.drop_files(&starting.files);
                let errno = if f.exec { f.errno } else { None };
                send_exec(&GuestMessage::ExecFailed(ExecFailed::new(id, errno, &f.message)));
                self.forget_early();
                return;
            }
            Ok(Process::Container(mut r)) => {
                let (pid, outputs) = (r.pid, std::mem::take(&mut r.outputs));
                let container = Container {
                    running: Arc::from(r),
                    limits: starting.limits.unwrap_or_default(),
                    files: starting.files,
                    outputs,
                };
                self.containers.insert(id, container);
                pid
            }
            Ok(Process::Exec(x)) => {
                let exec = Exec {
                    id,
                    outputs: x.outputs,
                    tty: x.tty,
                };
                self.execs.insert(x.pid, exec);
                x.pid
            }
        };
        send_exec(&GuestMessage::ExecStarted(ExecStarted { id }));
        for sig in starting.signals {
            self.signal(id, sig);
        }
        if let Some(n) = self.early.iter().position(|(p, _)| *p == pid) {
            let (pid, status) = self.early.remove(n);
            self.ended(pid, status);
        }
        self.forget_early();
    }

    /// With no start under way, the rest were orphans.
    fn forget_early(&mut self) {
        if self.starting.is_empty() {
            self.early.clear();
        }
    }

    fn signal(&mut self, id: u32, sig: i32) {
        if let Some(s) = self.starting.get_mut(&id) {
            s.signals.push(sig);
        } else if let Some(c) = self.containers.get(&id) {
            if sig == SIGKILL {
                c.running.cgroup.kill();
            }
            sys::signal(c.running.pid, sig);
        } else if let Some((&pid, _)) = self.execs.iter().find(|(_, e)| e.id == id) {
            sys::signal(pid, sig);
        }
    }

    fn update(&mut self, u: &ContainerUpdate) -> Result<()> {
        let c = self
            .containers
            .get_mut(&u.id)
            .ok_or_else(|| Failure::msg("the container is not running"))?;
        cgroup::online_cpus(u.cpus)?;
        c.running.cgroup.limit(&u.limits, Some(&c.limits))?;
        c.limits = u.limits;
        Ok(())
    }

    /// A child was reaped; whether it was a container's first process or an exec.
    fn ended(&mut self, pid: Pid, status: WaitStatus) -> bool {
        if let Some(e) = self.execs.remove(&pid) {
            super::supervise::report(e.id, e.outputs, e.tty, status);
            return true;
        }
        let Some(id) = self
            .containers
            .iter()
            .find(|(_, c)| c.running.pid == pid)
            .map(|(id, _)| *id)
        else {
            return false;
        };
        let c = self.containers.remove(&id).expect("just found");
        self.drop_files(&c.files);
        let Exited { signaled, code, .. } = exited(status);
        let end = move || {
            let cgroup: Cgroup = c.running.cgroup.clone();
            cgroup.end();
            for relay in c.outputs {
                let _ = relay.join();
            }
            let oom = cgroup.oom_killed();
            cgroup.remove();
            // An exec's start may hold it still; it fails now that the container is dead.
            let mut running = c.running;
            let running = loop {
                match Arc::try_unwrap(running) {
                    Ok(r) => break r,
                    Err(r) => running = r,
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            };
            // Before the host hears of the exit, so that it can unmount the volumes.
            drop(running.spaces);
            running.root.remove();
            send_exec(&GuestMessage::ExecExited(ExecExited {
                id,
                signaled,
                code,
                oom,
            }));
        };
        if let Err(e) = std::thread::Builder::new().name(format!("end-{id}")).spawn(end) {
            super::fail(Failure::os("start a thread", &e));
        }
        true
    }
}

#[cfg(test)]
pub(super) mod tests;
