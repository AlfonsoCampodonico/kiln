//! A pod's VM (pods design §4): one worker and one VM for all of the pod's containers,
//! booted when the first is created and again if it crashes, sized for the containers
//! that run, and ended with the pod. A container is a process in it, as an exec is.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use kiln_proto::sanitize::clean_line;
use kiln_proto::{
    ContainerStart, ContainerUpdate, ExecContainer, ExecStart, Layers, Limits, Usage, Volume, VolumeKind, WindowSize,
};
use kiln_share::Options;
use kiln_share::server::Control;
use rustix::fs::{Mode, OFlags};
use rustix::mount::OpenTreeFlags;

use super::backend::{signal_pidfd, wait_code};
use super::fdpass;
use crate::error::{Error, Result};
use crate::service::VmLaunch;
use crate::settings::Settings;
use crate::sizing::{Needs, Shape, needs};
use crate::tasks::{EXIT_LOST, ExecLaunch, ExecProcess, Process, SIGKILL, Stdio};
use crate::volumes::SharedPath;
use crate::wire::{FromWorker, Lines, ToWorker, send};

/// The exit code of a process killed with its VM.
const KILLED: u32 = 137;
/// How long a container has to end on SIGKILL before its whole VM is killed.
const KILL_WAIT: Duration = Duration::from_secs(10);
/// How long a worker has to answer (the guest's own limit is shorter).
const ANSWER: Duration = Duration::from_secs(30);
/// How often a files volume's `..data` is looked at (kubelet's sync period is a minute).
const POLL: Duration = Duration::from_secs(2);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the shim heard from a worker.
#[derive(Default)]
struct Heard {
    /// The VMM runs, or why it does not.
    started: Option<std::result::Result<(), String>>,
    /// The worker is gone, and everything that was the VM's.
    closed: bool,
    processes: HashMap<u32, Ran>,
    replies: HashMap<u64, Reply>,
}

#[derive(Default)]
struct Ran {
    started: Option<std::result::Result<(), String>>,
    exited: Option<u32>,
    oom: bool,
}

/// `None`: no answer yet.
type Reply = Option<std::result::Result<Option<Usage>, String>>;

/// A worker's channels: its lines, and its fd channel for the FIFOs. One lock for both,
/// so a process's FIFOs and its line go out together.
struct Channel {
    tx: UnixStream,
    fds: OwnedFd,
}

/// The server of a VM's shares, spawned for the first one.
pub(super) struct ShareServer {
    pub control: Control,
    pub child: Child,
}

impl Drop for ShareServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Spawns the share server.
pub(super) type SpawnShares = Box<dyn Fn() -> Result<ShareServer> + Send + Sync>;

/// One boot of the pod's VM, and its worker.
pub(super) struct Vm {
    pid: u32,
    pidfd: OwnedFd,
    chan: Mutex<Channel>,
    heard: Mutex<Heard>,
    changed: Condvar,
    /// The layers it has as disks: its first container's.
    layers: Vec<PathBuf>,
    shape: Shape,
    next_req: AtomicU64,
    spawn_shares: SpawnShares,
    /// The listener for the guest's connections to shares, until the server has it.
    listener: Mutex<Option<OwnedFd>>,
    shares: Mutex<Option<ShareServer>>,
    /// Where each running container's log takes the shim's own lines.
    logs: Mutex<BTreeMap<u32, File>>,
    /// The host killed it.
    killed: AtomicBool,
}

/// A worker just spawned, as [`Vm::new`] takes it.
pub(super) struct Worker {
    pub child: Child,
    pub pidfd: OwnedFd,
    pub tx: UnixStream,
    pub fds: OwnedFd,
    pub vm_dir: PathBuf,
}

impl Vm {
    /// The VM of `worker`, which has its plan: returns once the VM boots.
    pub fn new(mut worker: Worker, layers: Vec<PathBuf>, shape: Shape, spawn_shares: SpawnShares) -> Result<Arc<Vm>> {
        let ready = worker.tx.try_clone().map_err(Error::from).and_then(|rx| {
            let mut lines = Lines::new(rx);
            loop {
                return match lines.read::<FromWorker>() {
                    Ok(Some(FromWorker::Ready {})) => Ok(lines),
                    Ok(Some(FromWorker::Warning { message })) => {
                        log::warn!("the VM worker: {message}");
                        continue;
                    }
                    Ok(Some(FromWorker::Failed { message })) => Err(Error::Internal(message)),
                    Ok(other) => Err(Error::Internal(format!(
                        "the VM worker ended before it was ready ({other:?})"
                    ))),
                    Err(e) => Err(Error::Internal(format!("the VM worker: {e}"))),
                };
            }
        });
        let lines = match ready {
            Ok(l) => l,
            Err(e) => {
                let _ = worker.child.kill();
                let _ = worker.child.wait();
                let _ = fs::remove_dir_all(&worker.vm_dir);
                return Err(e);
            }
        };
        let vm = Arc::new(Vm {
            pid: worker.child.id(),
            pidfd: worker.pidfd,
            chan: Mutex::new(Channel {
                tx: worker.tx,
                fds: worker.fds,
            }),
            heard: Mutex::default(),
            changed: Condvar::new(),
            layers,
            shape,
            next_req: AtomicU64::new(1),
            spawn_shares,
            listener: Mutex::default(),
            shares: Mutex::default(),
            logs: Mutex::default(),
            killed: AtomicBool::new(false),
        });
        let (v, child, vm_dir) = (vm.clone(), worker.child, worker.vm_dir);
        std::thread::Builder::new()
            .name("vm".into())
            .spawn(move || v.listen(lines, child, &vm_dir))?;
        Ok(vm)
    }

    fn listen(&self, mut lines: Lines<UnixStream>, mut child: Child, vm_dir: &Path) {
        loop {
            match lines.read::<FromWorker>() {
                Ok(Some(m)) => self.hear(m),
                Ok(None) => break,
                Err(e) => {
                    log::error!("the VM worker: {e}");
                    let _ = signal_pidfd(&self.pidfd, SIGKILL);
                    break;
                }
            }
        }
        wait_code(&mut child);
        // Before anyone hears of the end: with it, the pod's volumes are free. The worker's
        // mounts went with its mount namespace; its directory is under root's own.
        drop(lock(&self.shares).take());
        lock(&self.listener).take();
        lock(&self.logs).clear();
        let _ = fs::remove_dir_all(vm_dir);
        lock(&self.heard).closed = true;
        self.changed.notify_all();
    }

    fn hear(&self, m: FromWorker) {
        if let FromWorker::Started {} = m {
            let passed = fdpass::recv(&lock(&self.chan).fds);
            match passed {
                Ok((0, fds)) => *lock(&self.listener) = fds.stdin,
                other => log::error!("the shares' listener: {other:?}"),
            }
        }
        let mut heard = lock(&self.heard);
        match m {
            FromWorker::Ready {} => {}
            FromWorker::Started {} => heard.started = Some(Ok(())),
            FromWorker::Failed { message } => {
                log::error!("the VM worker failed: {message}");
                heard.started.get_or_insert(Err(message));
            }
            FromWorker::Warning { message } => log::warn!("the VM worker: {message}"),
            FromWorker::Ended { why } => {
                if let Some(first) = why.first() {
                    log::error!("{first}");
                }
                for log in lock(&self.logs).values_mut() {
                    for l in &why {
                        let _ = writeln!(log, "kiln: {}", clean_line(l));
                    }
                }
            }
            FromWorker::ExecStarted { id } => {
                heard.processes.entry(id).or_default().started = Some(Ok(()));
            }
            FromWorker::ExecFailed { id, message } => {
                let p = heard.processes.entry(id).or_default();
                p.started.get_or_insert(Err(message));
            }
            FromWorker::ExecExited { id, code, oom } => {
                let p = heard.processes.entry(id).or_default();
                p.exited.get_or_insert(code as u32);
                p.oom = oom;
            }
            FromWorker::Reply { req, error, usage } => {
                // One that nobody waits for any more has no entry.
                if let Some(r) = heard.replies.get_mut(&req) {
                    *r = Some(error.map_or(Ok(usage.map(|u| *u)), Err));
                }
            }
        }
        self.changed.notify_all();
    }

    fn closed(&self) -> bool {
        lock(&self.heard).closed
    }

    fn tell(&self, m: &ToWorker) -> Result<()> {
        send(&mut lock(&self.chan).tx, m).map_err(|e| Error::Internal(format!("the VM worker: {e}")))
    }

    fn wait_closed(&self) {
        let mut h = lock(&self.heard);
        while !h.closed {
            h = self.changed.wait(h).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Returns once the VMM runs.
    fn wait_started(&self) -> Result<()> {
        let mut h = lock(&self.heard);
        loop {
            match &h.started {
                Some(Ok(())) => return Ok(()),
                Some(Err(m)) => return Err(Error::Internal(m.clone())),
                None if h.closed => {
                    return Err(Error::Internal("the VM worker ended before the VM started".into()));
                }
                None => h = self.changed.wait(h).unwrap_or_else(|e| e.into_inner()),
            }
        }
    }

    fn kill(&self) {
        self.killed.store(true, Ordering::SeqCst);
        if self.tell(&ToWorker::Kill {}).is_err() {
            // The channel is gone: end the worker itself (the VMM dies with it).
            let _ = signal_pidfd(&self.pidfd, SIGKILL);
        }
    }

    /// Sends the question that `ask` makes, and waits for its answer.
    fn ask(&self, ask: impl FnOnce(u64) -> ToWorker) -> Result<Option<Usage>> {
        let req = self.next_req.fetch_add(1, Ordering::SeqCst);
        lock(&self.heard).replies.insert(req, None);
        let told = self.tell(&ask(req));
        let deadline = Instant::now() + ANSWER;
        let mut h = lock(&self.heard);
        let answer = loop {
            if told.is_err() || h.closed {
                break Err(Error::NotFound("the pod's VM has ended".into()));
            }
            if let Some(Some(answer)) = h.replies.get(&req) {
                break answer.clone().map_err(Error::Internal);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break Err(Error::Internal("the pod's VM did not answer in time".into()));
            }
            h = self.changed.wait_timeout(h, left).unwrap_or_else(|e| e.into_inner()).0;
        };
        h.replies.remove(&req);
        answer
    }

    /// Runs `f` with the share server, started for the first share.
    fn share(&self, f: impl FnOnce(&Control) -> std::io::Result<()>) -> Result<()> {
        let mut shares = lock(&self.shares);
        let server = match shares.take() {
            Some(s) => s,
            None => {
                let listener = lock(&self.listener)
                    .take()
                    .ok_or_else(|| Error::Internal("the VM has ended, or has no listener for shares".into()))?;
                let s = (self.spawn_shares)()?;
                s.control
                    .listen(&listener)
                    .map_err(|e| Error::Internal(format!("the share server: {e}")))?;
                s
            }
        };
        let done = f(&shares.insert(server).control);
        done.map_err(|e| Error::Internal(format!("the share server: {e}")))
    }

    /// Ends shares; they are closed when this returns.
    fn unshare(&self, ids: &[u32]) {
        if let Some(s) = lock(&self.shares).as_ref() {
            for id in ids {
                if let Err(e) = s.control.remove(*id) {
                    log::warn!("ending share {id}: {e}");
                }
            }
        }
    }
}

/// Boots a VM for a pod, given its shape and its first container.
pub(super) type Boot = Box<dyn Fn(&VmLaunch, Shape) -> Result<Arc<Vm>> + Send + Sync>;

/// A pod: its VM, and what outlives one boot of it.
pub(super) struct Pod {
    /// Containers and execs share these.
    next_id: AtomicU32,
    next_volume: AtomicU32,
    next_share: AtomicU32,
    boot: Boot,
    /// Held while a VM boots, for seconds; `state` is not.
    booting: Mutex<()>,
    state: Mutex<State>,
}

pub(super) type AtEnd = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct State {
    vm: Option<Arc<Vm>>,
    settings: Settings,
    /// The limits of the containers in the VM.
    running: BTreeMap<u32, Limits>,
    /// The memory plugged into the VM.
    plugged: u32,
    /// Removes the pod's disk.
    at_end: Option<AtEnd>,
    cgroup: Option<PathBuf>,
    stopped: bool,
}

impl State {
    fn needs(&self) -> Needs {
        needs(self.running.values(), &self.settings)
    }

    /// Plugs memory in or out for `needs`.
    fn size(&mut self, vm: &Vm, needs: Needs) -> Result<()> {
        let mib = vm.shape.plugged(needs).map_err(|most| {
            Error::Refused(format!(
                "the pod's containers need {} MiB of memory, and its VM can grow to {most} MiB (max_memory_mib in the \
                 shim's settings, or a new pod)",
                needs.memory_mib
            ))
        })?;
        if mib != self.plugged {
            vm.ask(|req| ToWorker::Plug { req, mib })?;
            self.plugged = mib;
        }
        Ok(())
    }

    /// Lets go of memory the containers no longer need. The guest gives back what it can.
    fn shrink(&mut self, vm: &Vm) {
        let needs = self.needs();
        if vm.shape.plugged(needs).is_ok_and(|mib| mib < self.plugged)
            && let Err(e) = self.size(vm, needs)
        {
            log::warn!("shrinking the pod's VM: {e}");
        }
    }
}

impl Pod {
    pub fn new(boot: Boot) -> Pod {
        Pod {
            next_id: AtomicU32::new(1),
            next_volume: AtomicU32::new(0),
            next_share: AtomicU32::new(1),
            boot,
            booting: Mutex::default(),
            state: Mutex::default(),
        }
    }

    /// What to do once the pod's last VM has ended.
    pub fn at_end(&self, f: AtEnd) {
        lock(&self.state).at_end = Some(f);
    }

    /// The pod's VM, booted for the container `v` when there is none.
    fn vm(&self, v: &VmLaunch) -> Result<Arc<Vm>> {
        let _booting = lock(&self.booting);
        let s = lock(&self.state);
        if s.stopped {
            return Err(Error::Refused("the pod is stopping".into()));
        }
        if let Some(vm) = s.vm.as_ref().filter(|vm| !vm.closed()) {
            return Ok(vm.clone());
        }
        let host_cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
        let shape = Shape::new(
            needs([&v.limits], &v.settings),
            v.pod.memory,
            &v.settings,
            host_cpus,
            host_memory_mib(),
        );
        drop(s);
        let vm = (self.boot)(v, shape)?;
        let mut s = lock(&self.state);
        if s.stopped {
            vm.kill();
            return Err(Error::Refused("the pod is stopping".into()));
        }
        s.settings = v.settings.clone();
        s.cgroup = v.pod.cgroup.clone();
        s.running.clear();
        s.plugged = 0;
        s.vm = Some(vm.clone());
        Ok(vm)
    }

    /// Makes room for container `id` with `limits`. The vCPUs to have online.
    fn enter(&self, vm: &Arc<Vm>, id: u32, limits: Limits) -> Result<u32> {
        let mut s = lock(&self.state);
        let previous = s.running.insert(id, limits);
        let needs = s.needs();
        let grown = match vm.shape.plugged(needs) {
            Ok(mib) if mib <= s.plugged => Ok(()),
            _ => s.size(vm, needs),
        };
        if let Err(e) = grown {
            match previous {
                Some(p) => s.running.insert(id, p),
                None => s.running.remove(&id),
            };
            return Err(e);
        }
        Ok(needs.cpus.min(vm.shape.max_cpus).into())
    }

    fn leave(&self, vm: &Arc<Vm>, id: u32) {
        let mut s = lock(&self.state);
        if s.vm.as_ref().is_some_and(|v| Arc::ptr_eq(v, vm)) && s.running.remove(&id).is_some() && !vm.closed() {
            s.shrink(vm);
        }
    }

    /// Changes running container `id`'s limits: room first when they grow, and the memory
    /// back last when they shrink.
    fn update(&self, vm: &Arc<Vm>, id: u32, limits: Limits) -> Result<()> {
        let Some(old) = lock(&self.state).running.get(&id).copied() else {
            return Err(Error::NotFound("the container is not running".into()));
        };
        let cpus = self.enter(vm, id, limits)?;
        let update = ContainerUpdate { id, limits, cpus };
        let updated = vm.ask(|req| ToWorker::Update { req, update });
        let mut s = lock(&self.state);
        if updated.is_err()
            && let Some(l) = s.running.get_mut(&id)
        {
            *l = old;
        }
        s.shrink(vm);
        updated.map(drop)
    }

    /// Ends the pod's VM and removes what it leaves. Its containers have ended, or end now.
    pub fn stop(&self) {
        let (vm, at_end, cgroup) = {
            let mut s = lock(&self.state);
            s.stopped = true;
            (s.vm.take(), s.at_end.take(), s.cgroup.take())
        };
        if let Some(vm) = vm {
            vm.kill();
            vm.wait_closed();
        }
        if let Some(f) = at_end {
            f();
        }
        if let Some(cg) = cgroup {
            // Empty now that the worker and the VMM are gone; kubelet removes the pod's.
            let _ = fs::remove_dir(cg);
        }
    }

    /// Creates a container (prepared, not started). With `own`, the pod is this
    /// container's alone and ends with it.
    pub fn container(self: &Arc<Self>, v: &VmLaunch, stdio: &Stdio, own: bool) -> Result<Arc<dyn Process>> {
        let fifos = Fifos::open(stdio)?;
        let vm = self.vm(v)?;
        Ok(Arc::new_cyclic(|me| Container {
            me: me.clone(),
            run: Run {
                id: self.next_id.fetch_add(1, Ordering::SeqCst),
                vm,
                fifos: Mutex::new(Some(fifos)),
            },
            pod: self.clone(),
            launch: Mutex::new(Some(v.clone())),
            limits: Mutex::new(v.limits),
            tty: stdio.terminal,
            shares: Mutex::default(),
            killed: AtomicBool::new(false),
            own,
        }))
    }
}

fn host_memory_mib() -> u32 {
    let text = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    text.lines()
        .find_map(|l| {
            l.strip_prefix("MemTotal:")?
                .trim()
                .strip_suffix(" kB")?
                .parse::<u64>()
                .ok()
        })
        .and_then(|kib| u32::try_from(kib >> 10).ok())
        .unwrap_or(u32::MAX)
}

/// A process's stdio, opened by the shim as root and passed to the worker.
struct Fifos([Option<File>; 3]);

impl Fifos {
    fn open(stdio: &Stdio) -> Result<Fifos> {
        // Read and write, so that no open waits for containerd's end, and no write fails
        // without it. Stdin's EOF comes from `CloseIO`, which the worker relays.
        let open = |p: &str| -> Result<Option<File>> {
            if p.is_empty() {
                return Ok(None);
            }
            Ok(Some(OpenOptions::new().read(true).write(true).open(p)?))
        };
        let stderr = if stdio.terminal { "" } else { &stdio.stderr };
        Ok(Fifos([open(&stdio.stdin)?, open(&stdio.stdout)?, open(stderr)?]))
    }

    /// Where the container's log reads the shim's own lines.
    fn log(&self) -> Option<File> {
        self.0[2].as_ref().or(self.0[1].as_ref())?.try_clone().ok()
    }
}

/// What containers and execs have in common: a process in the VM.
struct Run {
    id: u32,
    vm: Arc<Vm>,
    /// Until `start` passes them on.
    fifos: Mutex<Option<Fifos>>,
}

impl Drop for Run {
    fn drop(&mut self) {
        // A pod may run an exec every second for months.
        lock(&self.vm.heard).processes.remove(&self.id);
    }
}

impl Run {
    /// Passes the FIFOs and `m`, and waits until the guest has started the process.
    fn start(&self, m: &ToWorker) -> Result<()> {
        {
            // The channel first: a signal that finds the FIFOs gone then waits for the
            // process's line to go out, and reaches the process after it.
            let mut c = lock(&self.vm.chan);
            let fifos = lock(&self.fifos)
                .take()
                .ok_or_else(|| Error::Refused("it was started already, or killed".into()))?;
            let fds = [0, 1, 2].map(|i| fifos.0[i].as_ref().map(|f| f.as_fd()));
            fdpass::send(&c.fds, self.id, fds).map_err(|e| Error::Internal(format!("passing its stdio: {e}")))?;
            send(&mut c.tx, m).map_err(|e| Error::Internal(format!("the VM worker: {e}")))?;
        }
        let mut h = lock(&self.vm.heard);
        loop {
            let closed = h.closed;
            let p = h.processes.entry(self.id).or_default();
            match p.started.clone() {
                Some(Ok(())) => return Ok(()),
                Some(Err(m)) => return Err(Error::Internal(format!("kiln: {m}"))),
                None if closed => return Err(Error::Internal("the pod's VM ended before it started".into())),
                None => h = self.vm.changed.wait(h).unwrap_or_else(|e| e.into_inner()),
            }
        }
    }

    /// It never ran, or was killed before it did: its wait returns.
    fn end(&self, code: u32) {
        lock(&self.fifos).take();
        lock(&self.vm.heard)
            .processes
            .entry(self.id)
            .or_default()
            .exited
            .get_or_insert(code);
        self.vm.changed.notify_all();
    }

    fn signal(&self, signal: i32) -> Result<()> {
        let unstarted = lock(&self.fifos).take().is_some();
        if unstarted {
            self.end((128 + signal) as u32);
            return Ok(());
        }
        self.vm.tell(&ToWorker::ExecSignal { id: self.id, signal })
    }

    fn resize(&self, rows: u16, cols: u16) -> Result<()> {
        self.vm.tell(&ToWorker::ExecResize {
            id: self.id,
            rows,
            cols,
        })
    }

    fn close_stdin(&self) -> Result<()> {
        self.vm.tell(&ToWorker::ExecCloseStdin { id: self.id })
    }

    /// Its exit code; `None` when the VM ended without one.
    fn wait(&self) -> Option<u32> {
        let mut h = lock(&self.vm.heard);
        loop {
            if let Some(code) = h.processes.get(&self.id).and_then(|p| p.exited) {
                return Some(code);
            }
            if h.closed {
                return None;
            }
            h = self.vm.changed.wait(h).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn ended_within(&self, timeout: Duration) -> bool {
        let h = lock(&self.vm.heard);
        let (h, _) = self
            .vm
            .changed
            .wait_timeout_while(h, timeout, |h| {
                !h.closed && h.processes.get(&self.id).is_none_or(|p| p.exited.is_none())
            })
            .unwrap_or_else(|e| e.into_inner());
        h.closed || h.processes.get(&self.id).is_some_and(|p| p.exited.is_some())
    }

    /// Between its start and its end.
    fn running(&self) -> bool {
        let h = lock(&self.vm.heard);
        !h.closed
            && h.processes
                .get(&self.id)
                .is_some_and(|p| matches!(p.started, Some(Ok(()))) && p.exited.is_none())
    }
}

struct Container {
    me: Weak<Container>,
    run: Run,
    pod: Arc<Pod>,
    /// Until `start`.
    launch: Mutex<Option<VmLaunch>>,
    limits: Mutex<Limits>,
    tty: bool,
    /// The ids of its shares.
    shares: Mutex<Vec<u32>>,
    /// The host sent SIGKILL.
    killed: AtomicBool,
    own: bool,
}

fn window(tty: bool) -> Option<WindowSize> {
    tty.then_some(WindowSize { rows: 24, cols: 80 })
}

impl Container {
    fn share(&self, f: impl FnOnce(&Control, u32) -> std::io::Result<()>) -> Result<u32> {
        let id = self.pod.next_share.fetch_add(1, Ordering::SeqCst);
        // Before it exists, so that nothing is left behind whatever happens.
        lock(&self.shares).push(id);
        self.run.vm.share(|c| f(c, id))?;
        Ok(id)
    }

    fn layers(&self, layers: &[PathBuf]) -> Result<Layers> {
        if layers == self.run.vm.layers {
            return Ok(Layers::Disks {});
        }
        let files = layers
            .iter()
            .map(|p| File::open(p).map_err(|e| Error::Internal(format!("layer {}: {e}", p.display()))))
            .collect::<Result<Vec<_>>>()?;
        let fds: Vec<_> = files.iter().map(|f| f.as_fd()).collect();
        let options = Options {
            read_only: true,
            immutable: true,
        };
        Ok(Layers::Share {
            share: self.share(|c, id| c.files(id, &fds, options))?,
            count: files.len() as u32,
        })
    }

    /// Serves a volume's host path. The descriptors keep to what is there now: a mount
    /// of the volume's own, which holds it until the share is removed.
    fn volume(&self, s: &SharedPath) -> Result<u32> {
        let failed = |e: rustix::io::Errno| Error::Internal(format!("volume {}: {e}", s.path.display()));
        let options = Options {
            read_only: s.read_only,
            immutable: false,
        };
        if s.file {
            let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let f = rustix::fs::open(&s.path, flags, Mode::empty()).map_err(failed)?;
            return self.share(|c, id| c.files(id, &[f.as_fd()], options));
        }
        let flags =
            OpenTreeFlags::OPEN_TREE_CLONE | OpenTreeFlags::OPEN_TREE_CLOEXEC | OpenTreeFlags::AT_SYMLINK_NOFOLLOW;
        let tree = rustix::mount::open_tree(rustix::fs::CWD, &s.path, flags).map_err(failed)?;
        self.share(|c, id| c.directory(id, &tree, options))
    }

    fn try_start(&self, v: VmLaunch) -> Result<()> {
        let (id, vm) = (self.run.id, &self.run.vm);
        vm.wait_started()?;
        let limits = *lock(&self.limits);
        let cpus = self.pod.enter(vm, id, limits)?;
        let layers = self.layers(&v.layers)?;
        let mut volumes: Vec<Volume> = v.volumes.volumes;
        for s in &v.volumes.shares {
            let served = self.volume(s)?;
            if let Some(Volume {
                kind: VolumeKind::Share { share, .. },
                ..
            }) = volumes.get_mut(s.index as usize)
            {
                *share = served;
            }
        }
        let first_volume = self.pod.next_volume.fetch_add(volumes.len() as u32, Ordering::SeqCst);
        let start = ContainerStart {
            id,
            process: v.process,
            privileges: v.privileges,
            layers,
            volumes,
            first_volume,
            limits,
            cpus,
            pod_pids: v.pod_pids,
            tty: window(self.tty),
            // The worker says whether there is one.
            stdin: false,
        };
        start.validate().map_err(|e| Error::invalid(e.to_string()))?;
        let mut watched = Vec::new();
        let mut files = Vec::new();
        for f in v.volumes.files {
            let volume = first_volume + f.index;
            if let Some(dir) = f.dir.filter(|_| !f.generation.is_empty()) {
                watched.push((volume, dir, f.generation));
            }
            files.push((volume, f.files));
        }
        if let Some(log) = lock(&self.run.fifos).as_ref().and_then(Fifos::log) {
            lock(&vm.logs).insert(id, log);
        }
        self.run.start(&ToWorker::Container {
            start: Box::new(start),
            files,
        })?;
        if !watched.is_empty()
            && let Some(me) = self.me.upgrade()
        {
            std::thread::Builder::new()
                .name("volumes".into())
                .spawn(move || me.watch(watched))?;
        }
        Ok(())
    }

    /// Gives back what the container had of the pod's: once it returns, its volumes are
    /// not in use.
    fn release(&self) {
        let vm = &self.run.vm;
        // containerd reads the log until its last writer is gone.
        lock(&vm.logs).remove(&self.run.id);
        let shares = std::mem::take(&mut *lock(&self.shares));
        vm.unshare(&shares);
        self.pod.leave(vm, self.run.id);
    }

    /// Looks at each files volume's `..data` every [`POLL`] while the container runs, and
    /// sends a volume's files again when kubelet has swapped in a new generation. A read
    /// that fails (kubelet mid-swap, a limit) is logged and tried again next time.
    fn watch(&self, mut watched: Vec<(u32, PathBuf, String)>) {
        while !self.run.ended_within(POLL) {
            for (volume, dir, seen) in &mut watched {
                match crate::volumes::generation(dir) {
                    Ok(Some(g)) if g == *seen => continue,
                    Ok(_) => {}
                    Err(e) => {
                        log::warn!("volume {}: {e}", dir.display());
                        continue;
                    }
                }
                match crate::volumes::read_files(dir) {
                    Ok((g, files)) => {
                        if self.run.vm.tell(&ToWorker::Files { volume: *volume, files }).is_err() {
                            return;
                        }
                        *seen = g;
                    }
                    Err(e) => log::warn!("volume {}: {e}", dir.display()),
                }
            }
        }
    }
}

impl Process for Container {
    fn pid(&self) -> u32 {
        self.run.vm.pid
    }

    fn start(&self) -> Result<()> {
        let launch = lock(&self.launch)
            .take()
            .ok_or_else(|| Error::Refused("the container was started already".into()))?;
        self.try_start(launch).inspect_err(|_| {
            self.run.end(EXIT_LOST);
            // Its wait releases it too, but may have done so before it had anything.
            self.release();
        })
    }

    fn signal(&self, sig: i32) -> Result<()> {
        if sig != SIGKILL {
            return self.run.signal(sig);
        }
        let first = !self.killed.swap(true, Ordering::SeqCst);
        if self.run.signal(sig).is_err() {
            self.run.vm.kill();
            return Ok(());
        }
        if first && let Some(me) = self.me.upgrade() {
            // The guest is not trusted to end it.
            std::thread::Builder::new().name("kill".into()).spawn(move || {
                if !me.run.ended_within(KILL_WAIT) {
                    log::error!("a container did not end on SIGKILL: killing the pod's VM");
                    me.run.vm.kill();
                }
            })?;
        }
        Ok(())
    }

    fn resize(&self, rows: u16, cols: u16) -> Result<()> {
        self.run.resize(rows, cols)
    }

    fn close_stdin(&self) -> Result<()> {
        self.run.close_stdin()
    }

    fn update(&self, change: &dyn Fn(Limits) -> Limits) -> Result<()> {
        let mut limits = lock(&self.limits);
        let new = change(*limits);
        if new == *limits {
            return Ok(());
        }
        if self.run.running() {
            self.pod.update(&self.run.vm, self.run.id, new)?;
        }
        *limits = new;
        Ok(())
    }

    fn stats(&self) -> Result<Usage> {
        let id = self.run.id;
        self.run
            .vm
            .ask(|req| ToWorker::Stats { req, id })?
            .ok_or_else(|| Error::NotFound("the container is not running".into()))
    }

    fn oom_killed(&self) -> bool {
        lock(&self.run.vm.heard)
            .processes
            .get(&self.run.id)
            .is_some_and(|p| p.oom)
    }

    fn exec(&self, e: &ExecLaunch) -> Result<Arc<dyn ExecProcess>> {
        Ok(Arc::new(Exec {
            run: Run {
                id: self.pod.next_id.fetch_add(1, Ordering::SeqCst),
                vm: self.run.vm.clone(),
                fifos: Mutex::new(Some(Fifos::open(&e.stdio)?)),
            },
            container: self.run.id,
            launch: e.clone(),
        }))
    }

    fn wait(&self) -> u32 {
        let killed = || self.killed.load(Ordering::SeqCst) || self.run.vm.killed.load(Ordering::SeqCst);
        let code = self
            .run
            .wait()
            .unwrap_or_else(|| if killed() { KILLED } else { EXIT_LOST });
        self.release();
        if self.own {
            self.pod.stop();
        }
        code
    }
}

struct Exec {
    run: Run,
    container: u32,
    launch: ExecLaunch,
}

impl ExecProcess for Exec {
    fn start(&self) -> Result<()> {
        let start = ExecStart {
            id: self.run.id,
            process: self.launch.process.clone(),
            tty: window(self.launch.stdio.terminal),
            stdin: false,
            container: Some(ExecContainer {
                id: self.container,
                privileges: self.launch.privileges.clone(),
            }),
        };
        self.run
            .start(&ToWorker::Exec(Box::new(start)))
            .inspect_err(|_| self.run.end(EXIT_LOST))
    }

    fn signal(&self, sig: i32) -> Result<()> {
        self.run.signal(sig)
    }

    fn resize(&self, rows: u16, cols: u16) -> Result<()> {
        self.run.resize(rows, cols)
    }

    fn close_stdin(&self) -> Result<()> {
        self.run.close_stdin()
    }

    fn wait(&self) -> u32 {
        self.run.wait().unwrap_or(KILLED)
    }
}

#[cfg(test)]
mod tests;
