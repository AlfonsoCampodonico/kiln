//! A pod's VM worker (design §7.4, §8, and the pods design §4): the shim binary run as
//! `vm`, as root, with its channel to the shim on the fd [`FD_ENV`] names. As root it
//! joins the pod's cgroup and netns and bind-mounts the first container's layers into a
//! private mount namespace; then it drops to the kiln user for good, and only then
//! touches kiln-run and vmkit (kiln T6).
//!
//! Once the VM runs it starts containers and execs in it (their FIFOs arrive on the fd
//! channel named by [`FDS_ENV`]), hands kubelet's volume updates to the guest, and relays
//! questions and answers about the containers.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kiln_proto::sanitize::clean_line;
use kiln_proto::{Config, Process, Scratch, Usage, WindowSize, file_updates, port};
use kiln_run::exec::{ExecEvent, ExecStreams};
use kiln_run::{ConsoleRelay, Handle, Outcome, Session, SessionOptions, Streams, VmmKind};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::mount::{MountFlags, MountPropagationFlags, mount_bind, mount_change, mount_remount};
use rustix::process::{Gid, Signal, Uid, set_parent_process_death_signal};
use rustix::thread::{LinkNameSpaceType, UnshareFlags, move_into_link_name_space};
use vmkit::{TapAttach, Vmm};

use super::plan::WorkerPlan;
use super::{FD_ENV, FDS_ENV, fdpass};
use crate::TAP;
use crate::wire::{FromWorker, Lines, MAX_TO_WORKER, ToWorker, send};

/// The exit code for a worker that could not run the guest (kiln §9.5).
const EXIT_INFRA: i32 = 125;
/// The guest's grace period on kiln's own `Shutdown`.
const SHUTDOWN_GRACE: u32 = 10;
/// How long the guest has to answer a question.
const ANSWER: Duration = Duration::from_secs(20);
/// The most of the console's end that a line to the shim carries.
const MAX_WHY: usize = 16 << 10;

type Fail = String;

fn ctx<T, E: std::fmt::Display>(r: Result<T, E>, what: &str) -> Result<T, Fail> {
    r.map_err(|e| format!("{what}: {e}"))
}

/// The worker's end of the channel: one line at a time.
#[derive(Clone)]
struct Shim(Arc<Mutex<UnixStream>>);

impl Shim {
    /// A shim that is gone kills the VM through the other direction.
    fn say(&self, m: &FromWorker) {
        let mut tx = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let _ = send(&mut *tx, m);
    }

    fn warn(&self, message: String) {
        self.say(&FromWorker::Warning { message });
    }
}

/// Everything prepared before the boot.
struct Prepared {
    vmm: Box<dyn Vmm>,
    config: Config,
    init_layer: PathBuf,
    layers: Vec<PathBuf>,
    run_dir: PathBuf,
}

/// The descriptor that `var` names.
pub(super) fn inherited(var: &str) -> Option<OwnedFd> {
    let fd = std::env::var(var).ok()?.parse::<i32>().ok()?;
    // SAFETY: the shim passed this descriptor (its end of a socketpair) open, and nothing
    // else in this process owns it.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let _ = rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC);
    Some(fd)
}

pub fn main() -> ! {
    let (Some(chan), Some(fds)) = (inherited(FD_ENV), inherited(FDS_ENV)) else {
        eprintln!("kiln-shim vm: run by the shim only");
        std::process::exit(EXIT_INFRA);
    };
    let chan = UnixStream::from(chan);
    let Ok(tx) = chan.try_clone() else {
        std::process::exit(EXIT_INFRA);
    };
    let shim = Shim(Arc::new(Mutex::new(tx)));
    let mut lines = Lines::new(chan);
    let Ok(Some(plan)) = lines.read_within::<WorkerPlan>(MAX_TO_WORKER) else {
        std::process::exit(EXIT_INFRA);
    };
    let ran = prepare(&plan, &shim).and_then(|prepared| {
        shim.say(&FromWorker::Ready {});
        boot(&plan, prepared, lines, &shim, fds)
    });
    if let Err(message) = ran {
        shim.say(&FromWorker::Failed { message });
        std::process::exit(EXIT_INFRA);
    }
    std::process::exit(0)
}

/// cgroup v2: create the leaf and move this process into it.
pub(super) fn join_cgroup(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    fs::write(dir.join("cgroup.procs"), std::process::id().to_string())
}

/// The root part (netns, cgroup, layer mounts), then the drop to the kiln user, then
/// everything else that does not need the VM to exist.
fn prepare(plan: &WorkerPlan, shim: &Shim) -> Result<Prepared, Fail> {
    let _ = set_parent_process_death_signal(Some(Signal::KILL));
    if let Some(dir) = &plan.cgroup
        && let Err(e) = join_cgroup(dir)
    {
        // Accounting, not isolation: the VM still runs (design §8).
        shim.warn(format!("joining the pod's cgroup {}: {e}", dir.display()));
    }
    if let Some(netns) = &plan.netns {
        let ns = ctx(File::open(netns), "opening the pod netns")?;
        ctx(
            move_into_link_name_space(ns.as_fd(), Some(LinkNameSpaceType::Network)),
            "joining the pod netns",
        )?;
    }
    // SAFETY: no other thread exists yet, so no thread can observe the unshared state;
    // the flags do not include FILES.
    ctx(
        unsafe { rustix::thread::unshare_unsafe(UnshareFlags::NEWNS) },
        "a private mount namespace",
    )?;
    ctx(
        mount_change("/", MountPropagationFlags::PRIVATE | MountPropagationFlags::REC),
        "making mounts private",
    )?;
    let a = &plan.account;
    let layer_dir = plan.vm_dir.join("layers");
    ctx(fs::create_dir_all(&layer_dir), "creating the layer directory")?;
    let mut layers = Vec::new();
    for (n, source) in plan.layers.iter().enumerate() {
        let target = layer_dir.join(format!("{n}.erofs"));
        ctx(File::create(&target), "creating a layer mount point")?;
        ctx(
            mount_bind(source, &target),
            &format!("binding layer {}", source.display()),
        )?;
        ctx(
            mount_remount(&target, MountFlags::BIND | MountFlags::RDONLY, ""),
            "making a layer read-only",
        )?;
        layers.push(target);
    }
    // Only now, with the root work done in a directory only root could write to, does the
    // kiln user get it; never following a link, in case one appeared.
    let own = |p: &Path| {
        rustix::fs::chownat(
            rustix::fs::CWD,
            p,
            Some(Uid::from_raw(a.uid)),
            Some(Gid::from_raw(a.gid)),
            rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
        )
        .map_err(|e| format!("chown {}: {e}", p.display()))
    };
    own(&layer_dir)?;
    own(&plan.vm_dir)?;
    // The drop, for good: groups, then gid, then uid (a credential change clears the
    // parent death signal, so it is set again).
    let groups: Vec<Gid> = a.groups.iter().map(|&g| Gid::from_raw(g)).collect();
    ctx(rustix::thread::set_thread_groups(&groups), "setgroups")?;
    let gid = Gid::from_raw(a.gid);
    ctx(rustix::thread::set_thread_res_gid(gid, gid, gid), "setgid")?;
    let uid = Uid::from_raw(a.uid);
    ctx(rustix::thread::set_thread_res_uid(uid, uid, uid), "setuid")?;
    let _ = set_parent_process_death_signal(Some(Signal::KILL));
    if rustix::process::geteuid().is_root() {
        return Err("still root after dropping privileges".into());
    }

    let init = ctx(
        fs::read(&plan.init),
        &format!("reading kiln-init {}", plan.init.display()),
    )?;
    let init_bytes = ctx(kiln_image::init_layer(&init, &plan.vm_dir), "building the init layer")?;
    let init_layer = plan.vm_dir.join("init.erofs");
    ctx(fs::write(&init_layer, init_bytes), "writing the init layer")?;
    if let Some(dir) = plan.scratch.parent() {
        ctx(fs::create_dir_all(dir), "creating the scratch directory")?;
    }
    // An earlier VM of the pod left it when it crashed, with the pod's emptyDirs.
    if !plan.scratch.exists() {
        // Made beside it and renamed: a worker killed half-way leaves no partial disk.
        let partial = plan.scratch.with_extension("partial");
        let _ = fs::remove_file(&partial);
        ctx(
            kiln_image::scratch::create_scratch(&partial, plan.scratch_bytes),
            "creating the scratch disk",
        )?;
        ctx(fs::rename(&partial, &plan.scratch), "creating the scratch disk")?;
    }
    let run_dir = plan.vm_dir.join("run");
    ctx(fs::create_dir_all(&run_dir), "creating the run directory")?;
    let kind: VmmKind = plan.vmm.parse()?;
    let vmm = ctx(kiln_run::backend(kind).discover(), "finding the VMM")?;
    ctx(
        kiln_run::config::check_devices_with(
            layers.len(),
            plan.hotplug_mib > 0,
            plan.pod.is_some(),
            vmm.capabilities().available_devices(),
            vmm.name(),
        ),
        "the image",
    )?;
    let config = Config {
        process: Process::default(),
        stop_signal: kiln_proto::signal::DEFAULT_STOP,
        tty: None,
        interactive: false,
        hostname: plan.hostname.clone(),
        network: plan.network.clone(),
        layers: layers.len() as u32,
        scratch: Scratch {
            size_bytes: plan.scratch_bytes,
        },
        exit_method: kiln_run::exit_method(vmm.as_ref()),
        shutdown_grace_secs: SHUTDOWN_GRACE,
        volumes: Vec::new(),
        pod_disk: None,
        services: Vec::new(),
        ready_timeout_ms: None,
        // The containers come later, each with a message of its own.
        mode: kiln_proto::Mode::Pod,
        disks: Vec::new(),
        source_date_epoch: None,
    };
    ctx(config.validate(), "the guest's configuration")?;
    Ok(Prepared {
        vmm,
        config,
        init_layer,
        layers,
        run_dir,
    })
}

/// A stdin FIFO that reads as EOF once the shim relays `CloseIO`.
struct Stdin {
    file: File,
    closed: Arc<AtomicBool>,
}

impl Read for Stdin {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let wait = Timespec {
            tv_sec: 0,
            tv_nsec: 200_000_000,
        };
        loop {
            if self.closed.load(Ordering::SeqCst) {
                return Ok(0);
            }
            let mut fds = [PollFd::new(&self.file, PollFlags::IN)];
            if poll(&mut fds, Some(&wait))? > 0 {
                return self.file.read(buf);
            }
        }
    }
}

/// Exec `id` with the FIFOs the shim passed for it.
fn exec_streams(fds: fdpass::ExecFds, tty: bool, closed: &Arc<AtomicBool>) -> ExecStreams {
    let out = |fd: Option<OwnedFd>| -> Option<Box<dyn Write + Send>> {
        fd.map(|f| Box::new(File::from(f)) as Box<dyn Write + Send>)
    };
    ExecStreams {
        stdin: fds.stdin.map(|f| {
            Box::new(Stdin {
                file: File::from(f),
                closed: closed.clone(),
            }) as Box<dyn Read + Send>
        }),
        stdout: out(fds.stdout).unwrap_or_else(|| Box::new(std::io::sink())),
        stderr: if tty { None } else { out(fds.stderr) },
    }
}

/// The VM, its session until it ends, and why it did.
fn boot(plan: &WorkerPlan, p: Prepared, lines: Lines<UnixStream>, shim: &Shim, fds: OwnedFd) -> Result<(), Fail> {
    let console = ctx(ConsoleRelay::start(&p.run_dir), "the console relay")?;
    let mut spec = kiln_run::vm_spec(
        &plan.kernel,
        &p.init_layer,
        &plan.scratch,
        &p.layers,
        plan.max_cpus,
        plan.memory_mib,
        None,
        &console.fifo,
        &p.run_dir,
    );
    // The other vCPUs, and the memory plugged in later, come online when they are needed.
    spec.cmdline.push(format!("maxcpus={}", plan.cpus));
    if plan.hotplug_mib > 0 {
        spec.hotplug_memory_mib = plan.hotplug_mib;
        spec.cmdline.push("memhp_default_state=online".into());
        spec.cmdline.push("memory_hotplug.online_policy=auto-movable".into());
    }
    spec.tap = plan.pod.as_ref().map(|pod| TapAttach {
        tap: TAP.into(),
        mac: pod.mac.clone(),
    });
    let vm = ctx(p.vmm.create(&spec), "creating the VM")?;
    // The guest's connections to its shares go straight to their server, a child of the shim.
    let shares = ctx(kiln_run::listen_on(vm.as_ref(), port::SHARE), "the shares' listener")?;
    let session = ctx(
        Session::start(
            vm,
            p.config,
            Streams {
                stdin: None,
                stdout: Box::new(std::io::sink()),
                stderr: Box::new(std::io::sink()),
            },
            SessionOptions {
                boot_timeout: Duration::from_secs(plan.boot_timeout_secs),
                stop_timeout: SHUTDOWN_GRACE,
                escape_keys: false,
                exec: true,
                ..SessionOptions::default()
            },
        ),
        "starting the VM",
    )?;
    ctx(
        fdpass::send(&fds, 0, [Some(shares.as_fd()), None, None]),
        "passing the shares' listener",
    )?;
    drop(shares);
    shim.say(&FromWorker::Started {});

    let (report, reports) = channel::<(u32, ExecEvent)>();
    // Id 0 is no process's: it marks a flush, answered on `flushed`.
    let (flush, flushed) = channel::<()>();
    let reporter = shim.clone();
    std::thread::spawn(move || relay(&reports, &reporter, &flush));
    let (commands, queue) = channel();
    let guest = Guest {
        handle: session.handle(),
        shim: shim.clone(),
        fds,
        report: report.clone(),
        closers: HashMap::new(),
    };
    std::thread::spawn(move || guest.run(&queue));
    let handle = session.handle();
    std::thread::spawn(move || read_commands(lines, &handle, &commands));

    let outcome = session.finish();
    // The processes' last reports (the session ended them) reach the shim before `Ended`.
    if report.send((0, ExecEvent::Started)).is_ok() {
        let _ = flushed.recv_timeout(Duration::from_secs(2));
    }
    let log = console.log.clone();
    console.finish(Duration::from_secs(2));
    shim.say(&FromWorker::Ended {
        why: why(&outcome, &log),
    });
    for w in &outcome.warnings {
        shim.warn(clean_line(w));
    }
    Ok(())
}

/// Tells the shim what happens to the containers and execs.
fn relay(reports: &Receiver<(u32, ExecEvent)>, shim: &Shim, flush: &Sender<()>) {
    let mut oom = std::collections::BTreeSet::new();
    for (id, e) in reports {
        if id == 0 {
            let _ = flush.send(());
            continue;
        }
        shim.say(&match e {
            ExecEvent::Started => FromWorker::ExecStarted { id },
            ExecEvent::Failed(m) => FromWorker::ExecFailed {
                id,
                message: clean_line(&m),
            },
            ExecEvent::Oom => {
                oom.insert(id);
                continue;
            }
            ExecEvent::Exited(code) => FromWorker::ExecExited {
                id,
                code,
                oom: oom.remove(&id),
            },
        });
    }
}

/// Reads the shim's commands. `Kill`, or the shim's end, never waits behind the others.
fn read_commands(mut lines: Lines<UnixStream>, handle: &Handle, commands: &Sender<ToWorker>) {
    loop {
        match lines.read_within::<ToWorker>(MAX_TO_WORKER) {
            Ok(Some(ToWorker::Kill {})) => handle.kill(),
            Ok(Some(m)) => {
                let _ = commands.send(m);
            }
            // The shim is gone: so is the pod.
            Ok(None) | Err(_) => {
                handle.kill();
                return;
            }
        }
    }
}

/// Carries the shim's commands out, in their order. Files wait until the guest has read
/// what came before.
struct Guest {
    handle: Handle,
    shim: Shim,
    fds: OwnedFd,
    report: Sender<(u32, ExecEvent)>,
    /// By process: ends its stdin.
    closers: HashMap<u32, Arc<AtomicBool>>,
}

impl Guest {
    fn run(mut self, queue: &Receiver<ToWorker>) {
        for m in queue {
            match m {
                ToWorker::Kill {} => {}
                ToWorker::Container { start, files } => {
                    let id = start.id;
                    let started = self.streams(id, start.tty.is_some()).and_then(|streams| {
                        for (volume, files) in &files {
                            if !self.handle.update_files(file_updates(*volume, files)) {
                                return Err("the guest did not take the volumes' files".into());
                            }
                        }
                        self.handle.container(*start, streams, self.report.clone())
                    });
                    self.failed(id, started);
                }
                ToWorker::Exec(start) => {
                    let id = start.id;
                    let started = self
                        .streams(id, start.tty.is_some())
                        .and_then(|streams| self.handle.exec(*start, streams, self.report.clone()));
                    self.failed(id, started);
                }
                ToWorker::ExecSignal { id, signal } => self.handle.exec_signal(id, signal),
                ToWorker::ExecResize { id, rows, cols } => self.handle.exec_window_size(id, WindowSize { rows, cols }),
                ToWorker::ExecCloseStdin { id } => {
                    if let Some(c) = self.closers.get(&id) {
                        c.store(true, Ordering::SeqCst);
                    }
                }
                ToWorker::Files { volume, files } => {
                    if !self.handle.update_files(file_updates(volume, &files)) {
                        self.shim.warn("a volume update could not reach the guest".into());
                    }
                }
                ToWorker::Update { req, update } => match self.handle.update_container(update) {
                    Ok(rx) => self.answer(req, rx, |r| r.map(|()| None)),
                    Err(e) => self.reply(req, Err(e)),
                },
                ToWorker::Stats { req, id } => match self.handle.stats(id) {
                    Ok(rx) => self.answer(req, rx, |usage| Ok(usage.map(Box::new))),
                    Err(e) => self.reply(req, Err(e)),
                },
                ToWorker::Plug { req, mib } => {
                    let rx = self.handle.plug_memory(mib);
                    self.answer(req, rx, |r| r.map(|()| None));
                }
            }
        }
    }

    fn failed(&self, id: u32, started: Result<(), String>) {
        if let Err(m) = started {
            let _ = self.report.send((id, ExecEvent::Failed(m)));
        }
    }

    /// The FIFOs the shim passed for process `id`.
    fn streams(&mut self, id: u32, tty: bool) -> Result<ExecStreams, String> {
        let (got, fds) = fdpass::recv(&self.fds).map_err(|e| format!("receiving its stdio: {e}"))?;
        if got != id {
            return Err(format!("the stdio of {got} arrived for {id}"));
        }
        let closer = Arc::new(AtomicBool::new(false));
        let streams = exec_streams(fds, tty, &closer);
        // Those whose stdin is gone have no use for theirs.
        self.closers.retain(|_, c| Arc::strong_count(c) > 1);
        self.closers.insert(id, closer);
        Ok(streams)
    }

    fn reply(&self, req: u64, answer: Result<Option<Box<Usage>>, String>) {
        reply(&self.shim, req, answer);
    }

    /// Replies once the answer is there, without holding up the next command.
    fn answer<T: Send + 'static>(
        &self,
        req: u64,
        rx: Receiver<T>,
        of: impl FnOnce(T) -> Result<Option<Box<Usage>>, String> + Send + 'static,
    ) {
        let shim = self.shim.clone();
        std::thread::spawn(move || {
            let answer = rx.recv_timeout(ANSWER).map_err(|e| match e {
                RecvTimeoutError::Timeout => "the guest did not answer in time".to_string(),
                RecvTimeoutError::Disconnected => "the VM ended first".into(),
            });
            reply(&shim, req, answer.and_then(of));
        });
    }
}

fn reply(shim: &Shim, req: u64, answer: Result<Option<Box<Usage>>, String>) {
    let (usage, error) = match answer {
        Ok(usage) => (usage, None),
        Err(e) => (None, Some(clean_line(&e))),
    };
    shim.say(&FromWorker::Reply { req, error, usage });
}

/// Why the VM ended, when the host did not end it: for the containers' logs.
fn why(outcome: &Outcome, console: &Path) -> Vec<String> {
    let mut out = vec![if let Some(v) = &outcome.violation {
        format!("the VM was killed: {}", clean_line(v))
    } else if let Some(f) = &outcome.init_failed {
        clean_line(&f.describe())
    } else if outcome.killed {
        return Vec::new();
    } else {
        "the pod's VM ended".into()
    }];
    let tail = kiln_run::console::tail(console, kiln_run::console::TAIL_LINES);
    let mut room = MAX_WHY;
    // The last lines say the most.
    let kept: Vec<String> = tail
        .iter()
        .rev()
        .map(|l| format!("  | {}", clean_line(l)))
        .take_while(|l| {
            let fits = l.len() <= room;
            room = room.saturating_sub(l.len());
            fits
        })
        .collect();
    if !kept.is_empty() {
        out.push("the end of the guest's console:".into());
        out.extend(kept.into_iter().rev());
    }
    out
}
