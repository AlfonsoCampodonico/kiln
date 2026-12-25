//! The host side of one guest session (spec §9.5, §9.7, T9).
//!
//! Threads, and what bounds them:
//! - **listener**: one `poll(2)` over every served vsock port and a wake pipe (no
//!   timed polling). The first connection on a port is served; a second one on
//!   any port is a violation (D-5).
//! - **control reader**: reads guest frames through the sequence state machine
//!   ([`Protocol`], D-1) and stops at the first violation, so at most nine guest
//!   messages are ever queued for the main loop. It answers the first `Hello`
//!   with `Config`, once. Like the output streams, it is drained to EOF after
//!   the VM ends: the guest's last messages may still be in flight then. Once it
//!   has the guest's final message (`Exited` or `InitFailed`) it shuts down the
//!   connection's writing side: the guest waits for that, bounded, before it ends
//!   the VM, so the message cannot be lost with the VM.
//! - **control writer**: the only thread that writes host messages, from a
//!   bounded queue, with a send timeout. A full queue or a stalled send is a
//!   violation, and no other thread ever waits on the control socket (D-2).
//! - **relays**: stdout, stderr and the terminal are streamed to their sinks as
//!   they arrive, never buffered whole (D-6); stdin is copied to the guest with
//!   EOF as a half-close.
//! - **main loop** ([`Session::pump`]): handles events, polls the VMM's end, and
//!   enforces every deadline: the boot timeout, the bound after a requested stop
//!   (until the guest's final message), the bound for the VM to end after the
//!   guest's final message or after the control connection closes (D-3), and the
//!   bound for a killed VMM to exit, after which kiln stops waiting for it.
//!   Killing the VMM never depends on control I/O, and a VMM that is already gone
//!   is not an error (D-6).
//!
//! After the VM ends, the listener accepts what is still in its backlog once, and
//! the control connection has a fixed bound to reach EOF. When the VMM really
//! exited, what remains of the output is finite: the output streams are drained
//! to EOF however long kiln's own sinks take to take it (a pager whose user is
//! reading, a stopped terminal), as a pipeline would; only reading is bounded, so a
//! stream that brings nothing for the same bound while none of them is writing is
//! abandoned. When kiln gave up on a VMM it could not see end (the kill did not
//! take, or waiting failed), the VMM may still be writing, so the output streams
//! get the fixed bound too; so do they when the user asks to stop (SIGINT,
//! SIGTERM, `Ctrl-]`) after the VM's end, since a sink that never takes the
//! output would otherwise hold kiln. A stream abandoned with bytes pending is
//! warned about.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError, channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use kiln_proto::{
    Config, ContainerStart, ContainerUpdate, EXEC_HEADER, EXIT_INFRA, ExecSignal, ExecStart, ExecStream,
    ExecWindowSize, Exited, FileUpdate, GuestMessage, HostMessage, InitFailed, MAX_EXECS, MAX_FRAME, MAX_POD_PROCESSES,
    Message as _, Mode, Shutdown, Signal, StatsRequest, Usage, WindowSize, port, read_message, write_message,
};
use rustix::event::{PollFd, PollFlags, poll};
use vmkit::{EndReason, Vm, VmEnd};

use crate::error::{Error, Result};
use crate::escape::{Escape, Key};
use crate::exec::{Asked, ExecReport, ExecStreams, Execs, Relay};
use crate::protocol::{Accepted, Protocol, version_refusal};

/// How many host messages may wait for the guest to read them.
const QUEUE: usize = 64;
/// How long one control write may block before the guest counts as not reading.
const SEND_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the guest has to plug in memory it was given.
const PLUG_WAIT: Duration = Duration::from_secs(10);
/// How long an exec stream has to send its header.
const HEADER_TIMEOUT: Duration = Duration::from_secs(5);
/// How long `update_files` waits for room in the queue before it gives up.
const FILES_WAIT: Duration = Duration::from_secs(60);
/// How often the main loop looks for the VMM's end (vmkit has no pollable handle).
const VM_POLL: Duration = Duration::from_millis(20);
/// What the guest's readiness deadline for services leaves of the boot timeout,
/// for its `InitFailed` to reach the host before the boot timeout ends the VM.
const READY_MARGIN: Duration = Duration::from_secs(2);
/// The exit code of a VM the user killed (second SIGINT, `Ctrl-]` `k`), as `docker kill`.
pub const EXIT_KILLED: i32 = 137;

/// Where the guest's stdio goes and comes from.
pub struct Streams {
    /// With `interactive`: relayed to the guest's stdin (or terminal).
    pub stdin: Option<Box<dyn Read + Send>>,
    /// The guest's stdout, or its terminal with `tty`.
    pub stdout: Box<dyn Write + Send>,
    pub stderr: Box<dyn Write + Send>,
}

/// Timeouts and switches.
#[derive(Debug, Clone)]
pub struct SessionOptions {
    /// From starting the VM to `Running` (spec §9.7).
    pub boot_timeout: Duration,
    /// The grace period sent with `Shutdown`.
    pub stop_timeout: u32,
    /// After `Exited`, `InitFailed` or the control connection closing: how long the
    /// guest has to end the VM (D-3). The scratch disk was synced and made read-only
    /// before `Exited`, so a kill after it loses no writes. After a stop request the
    /// host waits as long past the grace period before killing the VM itself: the
    /// guest syncs the disk between its grace kill and `Exited`.
    pub end_timeout: Duration,
    /// After the VM ended: how long the control connection has to reach EOF, and
    /// how long the output streams may go without reading a byte (while none is
    /// writing to its sink) before they are abandoned; after kiln gave up on the
    /// VMM, how long the output streams have in all.
    pub drain_timeout: Duration,
    /// After the VMM was killed: how long to wait for it to exit before giving up
    /// on it (the run then ends, with a warning).
    pub kill_wait: Duration,
    /// Interpret `Ctrl-]` sequences on the terminal's input (`-t`).
    pub escape_keys: bool,
    /// Raw bytes to answer `Hello` with instead of `Config` (tests of the guest's T9).
    #[doc(hidden)]
    pub reply: Option<Vec<u8>>,
    /// Listen for exec stdio on port 1029 ([`Handle::exec`]).
    pub exec: bool,
    /// Sent right after `Config`, before any other message: the first generation of
    /// each files volume.
    pub after_config: Vec<HostMessage>,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            boot_timeout: crate::options::DEFAULT_BOOT_TIMEOUT,
            stop_timeout: crate::options::DEFAULT_STOP_TIMEOUT,
            end_timeout: Duration::from_secs(10),
            drain_timeout: Duration::from_secs(2),
            kill_wait: Duration::from_secs(5),
            escape_keys: false,
            reply: None,
            exec: false,
            after_config: Vec::new(),
        }
    }
}

/// What the writer sends.
enum Out {
    Msg(HostMessage),
    /// A `FileUpdate`, counted against [`FileBudget`].
    File(HostMessage),
    Raw(Vec<u8>),
    Stop,
}

enum Event {
    Guest(GuestMessage),
    Violation(String),
    ControlClosed,
    /// A drained stream reached EOF (it has left [`Drain::open`]): wakes the main loop.
    Eof,
    Interrupt,
    Terminate,
    Shutdown,
    Kill,
    /// Set the VM's pluggable memory to this many MiB.
    Plug(u32, Sender<std::result::Result<(), String>>),
}

/// A growing VM's request, until the guest has the memory.
struct Plugging {
    mib: u32,
    until: Instant,
    done: Sender<std::result::Result<(), String>>,
}

/// Controls a running session from other threads (signals, the terminal).
#[derive(Clone)]
pub struct Handle {
    events: Sender<Event>,
    out: SyncSender<Out>,
    /// A full queue was reported: one violation, however many sends find it full.
    full: Arc<AtomicBool>,
    execs: Arc<Execs>,
    files: Arc<FileBudget>,
}

/// File frames in the writer's queue: at most half of it, so a large update can never
/// fill the queue under a `Signal` (a full queue is a violation).
#[derive(Default)]
struct FileBudget {
    /// Queued, and whether the writer has stopped.
    state: Mutex<(usize, bool)>,
    changed: std::sync::Condvar,
}

impl FileBudget {
    /// Waits for room; false when the writer has stopped or there was none in time.
    fn reserve(&self) -> bool {
        let deadline = Instant::now() + FILES_WAIT;
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while s.0 >= QUEUE / 2 && !s.1 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            s = self.changed.wait_timeout(s, left).unwrap_or_else(|e| e.into_inner()).0;
        }
        if s.1 {
            return false;
        }
        s.0 += 1;
        true
    }

    fn done(&self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.0 = s.0.saturating_sub(1);
        self.changed.notify_all();
    }

    fn close(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).1 = true;
        self.changed.notify_all();
    }
}

impl Handle {
    /// SIGINT: the first asks the guest to stop, the second kills the VM.
    pub fn interrupt(&self) {
        let _ = self.events.send(Event::Interrupt);
    }

    /// SIGTERM: asks the guest to stop.
    pub fn terminate(&self) {
        let _ = self.events.send(Event::Terminate);
    }

    /// `Ctrl-]` `q`: asks the guest to stop.
    pub fn shutdown(&self) {
        let _ = self.events.send(Event::Shutdown);
    }

    /// `Ctrl-]` `k`: kills the VM.
    pub fn kill(&self) {
        let _ = self.events.send(Event::Kill);
    }

    /// Forwards a signal (1–31) to the guest's main process.
    pub fn signal(&self, sig: i32) {
        self.queue(Out::Msg(HostMessage::Signal(Signal { sig })), true);
    }

    /// The terminal was resized. Dropped when the queue is full: a later resize follows.
    pub fn window_size(&self, size: WindowSize) {
        self.queue(Out::Msg(HostMessage::WindowSize(size)), false);
    }

    /// Starts an exec (the session must have been started with `exec`). Its events go
    /// to `report`; `start.stdin` follows `streams.stdin`. Refused for an id in use, over
    /// [`kiln_proto::MAX_EXECS`], and after the VM's end.
    pub fn exec(
        &self,
        mut start: ExecStart,
        streams: ExecStreams,
        report: ExecReport,
    ) -> std::result::Result<(), String> {
        start.stdin = streams.stdin.is_some();
        self.execs.add(start.id, start.tty.is_some(), streams, report)?;
        self.queue(Out::Msg(HostMessage::ExecStart(start)), true);
        Ok(())
    }

    /// Forwards a signal (1–31) to exec `id`.
    pub fn exec_signal(&self, id: u32, sig: i32) {
        self.queue(Out::Msg(HostMessage::ExecSignal(ExecSignal { id, sig })), true);
    }

    /// Exec `id`'s terminal was resized; dropped when the queue is full.
    pub fn exec_window_size(&self, id: u32, size: WindowSize) {
        self.queue(
            Out::Msg(HostMessage::ExecWindowSize(ExecWindowSize {
                id,
                rows: size.rows,
                cols: size.cols,
            })),
            false,
        );
    }

    /// Queues a files volume's new generation, waiting for room as the guest reads.
    /// False if the session's writer has stopped (or stalled for a minute).
    pub fn update_files(&self, frames: Vec<FileUpdate>) -> bool {
        for f in frames {
            if !self.files.reserve() {
                return false;
            }
            if self.out.send(Out::File(HostMessage::FileUpdate(f))).is_err() {
                self.files.done();
                return false;
            }
        }
        true
    }

    /// Starts a pod's container (pod mode), as [`Handle::exec`] starts an exec: its id is
    /// one, and [`Handle::exec_signal`] and [`Handle::exec_window_size`] reach it.
    pub fn container(
        &self,
        mut start: ContainerStart,
        streams: ExecStreams,
        report: ExecReport,
    ) -> std::result::Result<(), String> {
        start.stdin = streams.stdin.is_some();
        let (id, tty) = (start.id, start.tty.is_some());
        let msg = HostMessage::ContainerStart(Box::new(start));
        let size = msg.payload().len();
        if size >= MAX_FRAME as usize {
            return Err(format!(
                "its command, environment and mounts take {size} bytes, more than the guest accepts"
            ));
        }
        self.execs.add(id, tty, streams, report)?;
        self.queue(Out::Msg(msg), true);
        Ok(())
    }

    /// Changes a container's limits; the answer comes on the channel, which closes without
    /// one when the VM ends.
    pub fn update_container(
        &self,
        update: ContainerUpdate,
    ) -> std::result::Result<Receiver<std::result::Result<(), String>>, String> {
        let (tx, rx) = channel();
        let msg = Out::Msg(HostMessage::ContainerUpdate(update));
        self.execs
            .ask(update.id, Asked::Update(tx), || self.out.try_send(msg).is_ok())?;
        Ok(rx)
    }

    /// Asks for a container's usage; as [`Handle::update_container`].
    pub fn stats(&self, id: u32) -> std::result::Result<Receiver<Option<Usage>>, String> {
        let (tx, rx) = channel();
        let msg = Out::Msg(HostMessage::StatsRequest(StatsRequest { id }));
        self.execs
            .ask(id, Asked::Stats(tx), || self.out.try_send(msg).is_ok())?;
        Ok(rx)
    }

    /// Sets how much of the VM's pluggable memory (`VmSpec::hotplug_memory_mib`) the guest
    /// has. The answer comes once the guest has it all; for less than before, once the VMM
    /// has been asked, as the guest gives back what it can.
    pub fn plug_memory(&self, mib: u32) -> Receiver<std::result::Result<(), String>> {
        let (tx, rx) = channel();
        let _ = self.events.send(Event::Plug(mib, tx));
        rx
    }

    /// Any host message (tests).
    #[doc(hidden)]
    pub fn send(&self, msg: HostMessage) {
        self.queue(Out::Msg(msg), true);
    }

    /// Raw bytes on the control connection, after `Config` (tests of the guest's T9).
    #[doc(hidden)]
    pub fn send_raw(&self, bytes: Vec<u8>) {
        self.queue(Out::Raw(bytes), true);
    }

    fn queue(&self, out: Out, must: bool) {
        match self.out.try_send(out) {
            Ok(()) | Err(TrySendError::Disconnected(_)) => {}
            Err(TrySendError::Full(_)) if must => {
                if !self.full.swap(true, Ordering::SeqCst) {
                    let _ = self
                        .events
                        .send(Event::Violation("the guest is not reading its control channel".into()));
                }
            }
            Err(TrySendError::Full(_)) => {}
        }
    }
}

/// How a session ended.
#[derive(Debug, Clone)]
pub struct Outcome {
    /// What `kiln run` exits with (spec §9.5).
    pub exit_code: i32,
    pub exited: Option<Exited>,
    pub init_failed: Option<InitFailed>,
    /// The stages the guest reported, in order.
    pub stages: Vec<u8>,
    pub hello: bool,
    pub running: bool,
    /// Why the host killed the VM, when the guest broke the protocol or a timeout.
    pub violation: Option<String>,
    /// The user killed the VM.
    pub killed: bool,
    pub end: VmEnd,
    /// Things the user should know (a forced kill after the final message, ...).
    pub warnings: Vec<String>,
    /// From starting the VM to `Hello` and to `Running`.
    pub hello_after: Option<Duration>,
    pub running_after: Option<Duration>,
    /// From starting the VM to the VMM's exit, and to the end of its output.
    pub ended_after: Option<Duration>,
    pub drained_after: Duration,
    /// kiln gave up on a VMM it could not see end: it may still be running.
    pub vmm_lost: bool,
}

/// One running guest and the host side of its protocol.
pub struct Session {
    vm: Box<dyn Vm>,
    events: Receiver<Event>,
    handle: Handle,
    wake: OwnedFd,
    listener: Option<JoinHandle<()>>,
    opts: SessionOptions,
    proto: Protocol,
    stages: Vec<u8>,
    violation: Option<String>,
    killed: bool,
    warnings: Vec<String>,
    end: Option<VmEnd>,
    ended_at: Option<Instant>,
    /// kiln gave up on the VMM ([`lost`]): it may still be running.
    gave_up: bool,
    /// The user asked to stop after the VM's end (a sink that never takes the
    /// output would hold kiln otherwise): the output gets the fixed bound.
    cut: bool,
    started: Instant,
    hello_at: Option<Instant>,
    running_at: Option<Instant>,
    boot_deadline: Option<Instant>,
    stop_deadline: Option<Instant>,
    end_deadline: Option<Instant>,
    /// What started the end deadline, for its warning.
    end_after: &'static str,
    /// When the VMM was first killed.
    killed_at: Option<Instant>,
    interrupts: u32,
    drain: Arc<Drain>,
    /// The last count of moved bytes seen, and when it last changed.
    moved: (u64, Instant),
    /// The pluggable memory last asked for, and who waits for it.
    plugged: u32,
    plugging: Option<Plugging>,
}

/// The connections drained after the VM ends, and the bytes the output streams
/// have moved; shared with the threads that serve them.
#[derive(Default)]
struct Drain {
    /// Ports connected and not yet at EOF: the listener adds a port before serving
    /// it, so the main loop never sees a connection it does not wait for.
    open: Mutex<BTreeMap<u32, Open>>,
    /// Bytes the output streams have read and written.
    moved: AtomicU64,
    /// The listener has accepted what was in its backlog after the VM's end (or
    /// has stopped).
    swept: AtomicBool,
}

/// A connection being drained.
#[derive(Default)]
struct Open {
    /// An output stream in a write to its sink.
    writing: bool,
    /// An output stream's socket, to tell whether bytes are pending when it is abandoned.
    socket: Option<UnixStream>,
}

impl Drain {
    fn ports(&self) -> std::sync::MutexGuard<'_, BTreeMap<u32, Open>> {
        self.open.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn moved(&self, n: usize) {
        self.moved.fetch_add(n as u64, Ordering::Relaxed);
    }

    fn writing(&self, p: u32, writing: bool) {
        if let Some(o) = self.ports().get_mut(&p) {
            o.writing = writing;
        }
    }

    /// The output streams still open with bytes they have not delivered: in a
    /// write to their sink, or unread on their socket.
    fn pending(&self) -> Vec<u32> {
        self.ports()
            .iter()
            .filter(|&(&p, o)| {
                p != port::CONTROL
                    && (o.writing
                        || o.socket
                            .as_ref()
                            .is_some_and(|s| rustix::io::ioctl_fionread(s).is_ok_and(|n| n > 0)))
            })
            .map(|(&p, _)| p)
            .collect()
    }
}

/// The Unix socket path the VMM forwards guest port `p` to.
fn port_path(base: &Path, p: u32) -> PathBuf {
    PathBuf::from(format!("{}_{p}", base.display()))
}

pub(super) fn bind(base: &Path, p: u32) -> Result<UnixListener> {
    use std::os::unix::fs::FileTypeExt;
    let path = port_path(base, p);
    match std::fs::symlink_metadata(&path) {
        Ok(m) if m.file_type().is_socket() => std::fs::remove_file(&path)?,
        Ok(_) => {
            return Err(Error::refused(format!("{} exists and is not a socket", path.display())));
        }
        Err(_) => {}
    }
    let l = UnixListener::bind(&path)?;
    l.set_nonblocking(true)?;
    Ok(l)
}

/// Listens for the guest's connections to vsock port `p`, for the caller to serve.
pub fn listen_on(vm: &dyn Vm, p: u32) -> Result<UnixListener> {
    let base = vm
        .vsock_socket()
        .ok_or_else(|| Error::refused("the VM has no vsock device"))?;
    bind(base, p)
}

impl Session {
    /// Listens on the ports `config` needs, then starts the guest.
    pub fn start(vm: Box<dyn Vm>, config: Config, streams: Streams, opts: SessionOptions) -> Result<Self> {
        let base = vm
            .vsock_socket()
            .ok_or_else(|| Error::refused("the VM has no vsock device"))?
            .to_path_buf();
        let mut ports = vec![port::CONTROL];
        if config.mode == Mode::Pod {
            // Every process's stdio is on the exec port, which `opts.exec` adds.
        } else if config.tty.is_some() {
            ports.push(port::TTY);
        } else {
            if config.interactive {
                ports.push(port::STDIN);
            }
            ports.extend([port::STDOUT, port::STDERR]);
        }
        if opts.exec {
            ports.push(port::EXEC);
        }
        let listeners = ports
            .iter()
            .map(|&p| Ok((p, bind(&base, p)?)))
            .collect::<Result<Vec<_>>>()?;
        let (tx, events) = channel();
        let (out_tx, out_rx) = sync_channel(QUEUE);
        let (stream_tx, stream_rx) = channel();
        let (wake_r, wake) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).map_err(std::io::Error::from)?;
        let drain = Arc::new(Drain::default());
        let execs = Arc::new(Execs::new(if config.mode == Mode::Pod {
            MAX_POD_PROCESSES
        } else {
            MAX_EXECS
        }));
        let files = Arc::new(FileBudget::default());
        let proto = Protocol::new(&config);
        // Taken before the VM starts, so a guest can never ask for `Config` before it
        // is known; the boot deadline set after `start` is a little later, so services'
        // readiness deadline, derived from this one, always ends first.
        let ready_deadline = Instant::now().checked_add(opts.boot_timeout);
        spawn("control-writer", {
            let (tx, files) = (tx.clone(), files.clone());
            move || writer(&stream_rx, &out_rx, &tx, &files)
        })?;
        let serve = Serve {
            config,
            boot_deadline: ready_deadline,
            reply: opts.reply.clone(),
            events: tx.clone(),
            writer: stream_tx,
            stdin: streams.stdin,
            stdout: Some(streams.stdout),
            stderr: Some(streams.stderr),
            escape_keys: opts.escape_keys,
            drain: drain.clone(),
            execs: execs.clone(),
            after_config: opts.after_config.clone(),
            headers: Arc::default(),
        };
        let listener = spawn("vsock-listener", move || listen(listeners, &wake_r, serve))?;
        let handle = Handle {
            events: tx,
            out: out_tx,
            full: Arc::new(AtomicBool::new(false)),
            execs,
            files,
        };
        let now = Instant::now();
        let mut s = Session {
            vm,
            events,
            handle,
            wake,
            listener: Some(listener),
            opts,
            proto,
            stages: Vec::new(),
            violation: None,
            killed: false,
            warnings: Vec::new(),
            end: None,
            ended_at: None,
            gave_up: false,
            cut: false,
            started: now,
            hello_at: None,
            running_at: None,
            boot_deadline: None,
            stop_deadline: None,
            end_deadline: None,
            end_after: "",
            killed_at: None,
            interrupts: 0,
            drain,
            moved: (0, now),
            plugged: 0,
            plugging: None,
        };
        s.vm.start()?;
        s.started = Instant::now();
        // Too far to represent (a huge --boot-timeout): no deadline.
        s.boot_deadline = s.started.checked_add(s.opts.boot_timeout);
        Ok(s)
    }

    pub fn handle(&self) -> Handle {
        self.handle.clone()
    }

    /// The guest has started its main process.
    pub fn running(&self) -> bool {
        self.proto.running()
    }

    /// The VM has ended.
    pub fn ended(&self) -> bool {
        self.end.is_some()
    }

    /// Runs the session until `done()` holds, the VM ends, or `timeout` passes;
    /// returns `done()`.
    pub fn pump(&mut self, timeout: Duration, mut done: impl FnMut(&Self) -> bool) -> bool {
        let until = Instant::now().checked_add(timeout);
        loop {
            if done(self) {
                return true;
            }
            if self.end.is_some() || until.is_some_and(|u| Instant::now() >= u) {
                return done(self);
            }
            self.step(until);
        }
    }

    /// Waits for `Running`; false if the VM ended (or was killed for a boot timeout) first.
    pub fn wait_running(&mut self) -> bool {
        self.pump(Duration::from_secs(365 * 24 * 3600), |s| s.proto.running());
        self.proto.running()
    }

    /// Runs to the end of the VM and its output.
    pub fn finish(self) -> Outcome {
        self.finish_within(None)
    }

    /// Like [`Session::finish`], killing the VM after `limit` (a test's overall bound).
    pub fn finish_within(mut self, limit: Option<Duration>) -> Outcome {
        let limit = limit.and_then(|l| Instant::now().checked_add(l));
        loop {
            self.note_moved();
            if self.done() {
                break;
            }
            if limit.is_some_and(|l| Instant::now() >= l) && self.end.is_none() {
                self.violate("timed out (the test's limit)".into());
                if let Ok(end) = self.vm.wait_timeout(Duration::from_secs(10)) {
                    self.set_end(end);
                }
                if self.end.is_none() {
                    self.give_up();
                }
            }
            self.step(limit);
        }
        // Late events (the control thread may have read a final message just now).
        while let Ok(e) = self.events.try_recv() {
            self.handle_event(e);
        }
        // Nothing the guest says now reaches an exec.
        self.handle.execs.end();
        for p in self.drain.pending() {
            self.warnings.push(format!(
                "the guest's {} was cut off: {}",
                stream_name(p),
                if self.gave_up {
                    format!(
                        "kiln stopped waiting for it {:.1}s after it gave up on the VMM",
                        self.opts.drain_timeout.as_secs_f64()
                    )
                } else if self.cut {
                    "kiln was asked to stop while its own output was not taking it".to_string()
                } else {
                    format!(
                        "it brought nothing for {:.1}s after the VM ended",
                        self.opts.drain_timeout.as_secs_f64()
                    )
                }
            ));
        }
        self.outcome()
    }

    /// The VM has ended, the listener has accepted what was left in its backlog,
    /// and every drained connection is at EOF or past its bound: the control
    /// connection a fixed one from the VM's end; the output streams, after a real
    /// end, one from the last byte they moved that runs only while none of them is
    /// writing to its sink, and after kiln gave up on the VMM or the user asked to
    /// stop, the fixed one.
    fn done(&self) -> bool {
        let Some(at) = self.ended_at else {
            return false;
        };
        let bound = self.opts.drain_timeout;
        // Bounded too, should the listener be stuck.
        if !self.drain.swept.load(Ordering::SeqCst) && at.elapsed() < bound {
            return false;
        }
        let (control, streams, writing) = {
            let open = self.drain.ports();
            (
                open.contains_key(&port::CONTROL),
                open.keys().any(|&p| p != port::CONTROL),
                open.values().any(|o| o.writing),
            )
        };
        // Read after the writing flags: a write that just ended has counted its bytes.
        let unmoved = self.drain.moved.load(Ordering::Relaxed) == self.moved.0 && self.moved.1.elapsed() >= bound;
        let streams_done = if self.gave_up || self.cut {
            at.elapsed() >= bound
        } else {
            !writing && unmoved
        };
        (!control || at.elapsed() >= bound) && (!streams || streams_done)
    }

    /// Restarts the output streams' drain bound when they have moved bytes.
    fn note_moved(&mut self) {
        let moved = self.drain.moved.load(Ordering::Relaxed);
        if moved != self.moved.0 {
            self.moved = (moved, Instant::now());
        }
    }

    /// One turn of the main loop: deadlines, the VM's state, at most one event.
    fn step(&mut self, until: Option<Instant>) {
        let now = Instant::now();
        if self.end.is_none() {
            if self.boot_deadline.is_some_and(|d| now >= d) {
                self.boot_deadline = None;
                self.violate(format!(
                    "boot timeout: the guest was not running {}s after the VM started",
                    self.opts.boot_timeout.as_secs()
                ));
            }
            if self.stop_deadline.is_some_and(|d| now >= d) {
                self.stop_deadline = None;
                self.warnings.push(format!(
                    "the guest did not stop within {}s of the request; the VM was killed",
                    self.opts.stop_timeout
                ));
                self.kill_vm();
            }
            if self.end_deadline.is_some_and(|d| now >= d) {
                self.end_deadline = None;
                self.warnings.push(format!(
                    "{}the VM did not end within {:.1}s{}; it was killed",
                    if self.end_after == CONTROL_CLOSED {
                        "the control connection closed, and "
                    } else {
                        ""
                    },
                    self.opts.end_timeout.as_secs_f64(),
                    if self.end_after == CONTROL_CLOSED {
                        String::new()
                    } else {
                        format!(" of {}", self.end_after)
                    }
                ));
                self.kill_vm();
            }
            match self.vm.wait_timeout(Duration::ZERO) {
                Ok(end) => self.set_end(end),
                Err(e) => {
                    self.warnings.push(format!("waiting for the VMM: {e}"));
                    self.give_up();
                }
            }
            if self.end.is_none() && self.killed_at.is_some_and(|k| now >= k + self.opts.kill_wait) {
                self.warnings.push(format!(
                    "the VMM did not exit within {:.1}s of being killed; kiln stopped waiting for it",
                    self.opts.kill_wait.as_secs_f64()
                ));
                self.give_up();
            }
        }
        self.note_plugged(now);
        self.note_moved();
        if self.done() {
            return;
        }
        // After the VM's end too: the drain bounds move with the output.
        let mut wait = VM_POLL;
        if let Some(u) = until {
            wait = wait.min(u.saturating_duration_since(now));
        }
        match self.events.recv_timeout(wait) {
            Ok(e) => self.handle_event(e),
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {}
        }
    }

    fn plug(&mut self, mib: u32, done: Sender<std::result::Result<(), String>>) {
        if self.end.is_some() {
            return;
        }
        if let Err(e) = self.vm.plug_memory(mib) {
            let _ = done.send(Err(e.to_string()));
            return;
        }
        let grows = mib > self.plugged;
        self.plugged = mib;
        // A request that replaces another leaves the first one's answer to be "no".
        self.plugging = None;
        if grows {
            self.plugging = Some(Plugging {
                mib,
                until: Instant::now() + PLUG_WAIT,
                done,
            });
        } else {
            let _ = done.send(Ok(()));
        }
    }

    /// Answers a growing VM's request once the guest has the memory, or has had its time.
    fn note_plugged(&mut self, now: Instant) {
        let Some(p) = self.plugging.take() else { return };
        if self.end.is_some() {
            return;
        }
        let answer = match self.vm.plugged_memory() {
            Ok(got) if got >= p.mib => Ok(()),
            Ok(_) if now < p.until => {
                self.plugging = Some(p);
                return;
            }
            Ok(got) => Err(format!("the guest plugged in {got} of {} MiB", p.mib)),
            Err(e) => Err(e.to_string()),
        };
        let _ = p.done.send(answer);
    }

    fn set_end(&mut self, end: Option<VmEnd>) {
        if self.end.is_none() && end.is_some() {
            let now = Instant::now();
            self.end = end;
            self.ended_at = Some(now);
            self.moved = (self.drain.moved.load(Ordering::Relaxed), now);
            // Nothing new can connect now: the listener accepts what is in its backlog.
            let _ = rustix::io::write(&self.wake, &[SWEEP]);
        }
    }

    /// kiln stops waiting for a VMM it cannot see end (it may still run).
    fn give_up(&mut self) {
        if self.end.is_none() {
            self.gave_up = true;
            self.set_end(Some(lost()));
        }
    }

    fn handle_event(&mut self, e: Event) {
        let now = Instant::now();
        match e {
            Event::Guest(msg) => {
                match self.proto.accept(&msg) {
                    Ok(Accepted::Hello | Accepted::Recorded) => {}
                    // The reader handles exec messages; they never reach the loop.
                    Ok(Accepted::Ignored | Accepted::Exec) => return,
                    Err(v) => {
                        // The reader checked it already; this cannot differ.
                        self.violate(v.0);
                        return;
                    }
                }
                match msg {
                    GuestMessage::Hello(_) => self.hello_at = Some(now),
                    GuestMessage::Stage(s) => self.stages.push(s.n),
                    GuestMessage::Running => {
                        self.running_at = Some(now);
                        self.boot_deadline = None;
                    }
                    GuestMessage::Exited(_) | GuestMessage::InitFailed(_) => {
                        // The guest has stopped: what remains is the end bound, not
                        // the stop request's.
                        self.stop_deadline = None;
                        self.expect_end(now, FINAL_MESSAGE);
                    }
                    GuestMessage::ExecStarted(_) | GuestMessage::ExecExited(_) | GuestMessage::ExecFailed(_) => {}
                    GuestMessage::ContainerUpdated(_) | GuestMessage::Stats(_) => {}
                    // Refused by the protocol outside build mode.
                    GuestMessage::StepExited(_) | GuestMessage::StepSealed(_) => {}
                }
            }
            Event::Violation(why) => self.violate(why),
            Event::ControlClosed => self.expect_end(now, CONTROL_CLOSED),
            // The drain state is shared; this only wakes the loop.
            Event::Eof => {}
            // After the VM's end only the output is left, and a sink that never
            // takes it (a pager left open) could hold kiln forever: an interrupt,
            // a stop or a kill now ends the wait, within the fixed drain bound.
            Event::Interrupt | Event::Terminate | Event::Shutdown | Event::Kill if self.end.is_some() => {
                self.cut = true;
            }
            Event::Plug(mib, done) => self.plug(mib, done),
            Event::Interrupt => {
                self.interrupts += 1;
                if self.interrupts >= 2 {
                    self.user_kill();
                } else {
                    self.request_stop();
                }
            }
            Event::Terminate | Event::Shutdown => self.request_stop(),
            Event::Kill => self.user_kill(),
        }
    }

    /// The guest is done talking: it must end the VM soon (D-3).
    fn expect_end(&mut self, now: Instant, after: &'static str) {
        self.boot_deadline = None;
        if self.end_deadline.is_none() {
            self.end_deadline = now.checked_add(self.opts.end_timeout);
            self.end_after = after;
        }
    }

    fn request_stop(&mut self) {
        // After the guest's final message it is already ending the VM.
        if self.end.is_some() || self.proto.terminal() {
            return;
        }
        if !self.proto.hello() {
            // Nothing runs yet that could stop gracefully.
            self.user_kill();
            return;
        }
        let grace = self.opts.stop_timeout;
        self.handle
            .queue(Out::Msg(HostMessage::Shutdown(Shutdown { grace_secs: grace })), true);
        // The grace, then as long as the guest has to end the VM after `Exited`: init
        // kills the app when the grace ends, then syncs the scratch disk before
        // `Exited`, and that sync must not be cut short (60 s with `--persist`).
        let after = Duration::from_secs(u64::from(grace)).saturating_add(self.opts.end_timeout);
        // Before `Running` the guest acts on `Shutdown` only once stage 6 is over
        // (its services are ready), which can take until the boot deadline: count
        // from there, never from earlier than now. Without a boot deadline (one too
        // far to represent), from now.
        let now = Instant::now();
        let from = if self.proto.running() {
            now
        } else {
            self.boot_deadline.map_or(now, |d| d.max(now))
        };
        let Some(at) = from.checked_add(after).or_else(|| now.checked_add(after)) else {
            // Too far to represent: no stop bound beyond the ones already set.
            return;
        };
        self.stop_deadline = Some(self.stop_deadline.map_or(at, |d| d.min(at)));
    }

    fn user_kill(&mut self) {
        if self.end.is_none() {
            self.killed = true;
            self.kill_vm();
        }
    }

    /// Records the first violation and kills the VM (T9).
    fn violate(&mut self, why: String) {
        if self.violation.is_none() && !self.killed {
            self.violation = Some(why);
        }
        self.kill_vm();
    }

    fn kill_vm(&mut self) {
        if self.end.is_some() {
            return;
        }
        if let Err(e) = self.vm.kill() {
            self.warnings.push(format!("killing the VMM: {e}"));
        }
        self.killed_at.get_or_insert_with(Instant::now);
    }

    fn outcome(&mut self) -> Outcome {
        // A user's kill after the guest's final message keeps what it reported
        // (the app's code, or init's 127, 126 or 125).
        let exit_code = if self.violation.is_some() {
            EXIT_INFRA
        } else if self.killed && !self.proto.terminal() {
            EXIT_KILLED
        } else {
            self.proto.exit_code()
        };
        Outcome {
            exit_code,
            exited: self.proto.exited().cloned(),
            init_failed: self.proto.init_failed().cloned(),
            stages: self.stages.clone(),
            hello: self.proto.hello(),
            running: self.proto.running(),
            violation: self.violation.clone(),
            killed: self.killed,
            end: self.end.unwrap_or_else(lost),
            warnings: std::mem::take(&mut self.warnings),
            hello_after: self.hello_at.map(|t| t - self.started),
            running_after: self.running_at.map(|t| t - self.started),
            ended_after: self.ended_at.map(|t| t - self.started),
            drained_after: self.started.elapsed(),
            vmm_lost: self.gave_up,
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Not run to its end (a failure after the start, in kiln or a test): the VM
        // must not outlive the session.
        if self.end.is_none() {
            let _ = self.vm.kill();
            let _ = self.vm.wait_timeout(self.opts.kill_wait);
        }
        self.handle.execs.end();
        let _ = rustix::io::write(&self.wake, &[STOP]);
        let _ = self.handle.out.try_send(Out::Stop);
        if let Some(l) = self.listener.take() {
            let _ = l.join();
        }
    }
}

/// What the wake pipe tells the listener: accept the backlog once, or stop.
const SWEEP: u8 = b's';
const STOP: u8 = b'x';

fn stream_name(p: u32) -> &'static str {
    match p {
        port::STDOUT => "stdout",
        port::STDERR => "stderr",
        port::TTY => "terminal output",
        _ => "output",
    }
}

/// What started the end deadline.
const FINAL_MESSAGE: &str = "the guest's final message";
const CONTROL_CLOSED: &str = "the control connection closing";

/// The end reported when vmkit could not tell.
fn lost() -> VmEnd {
    VmEnd {
        reason: EndReason::Killed,
        code: None,
        signal: None,
    }
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> Result<JoinHandle<()>> {
    Ok(std::thread::Builder::new().name(name.into()).spawn(f)?)
}

/// What the listener hands each first connection.
struct Serve {
    config: Config,
    /// When the boot timeout ends: services' readiness deadline is derived from it
    /// when `Config` is sent (none: a boot timeout too far to represent).
    boot_deadline: Option<Instant>,
    reply: Option<Vec<u8>>,
    events: Sender<Event>,
    writer: Sender<UnixStream>,
    stdin: Option<Box<dyn Read + Send>>,
    stdout: Option<Box<dyn Write + Send>>,
    stderr: Option<Box<dyn Write + Send>>,
    escape_keys: bool,
    drain: Arc<Drain>,
    execs: Arc<Execs>,
    after_config: Vec<HostMessage>,
    /// Connections on port 1029 that have not sent their header yet.
    headers: Arc<std::sync::atomic::AtomicUsize>,
}

/// Accepts on every port until told to stop; a second connection on a port is a
/// violation. Told to sweep (the VM has ended), it accepts whatever is still in the
/// listeners' backlogs, recording each connection for the drain before the main
/// loop can count the drain done. However it stops, the drain no longer waits for it.
fn listen(listeners: Vec<(u32, UnixListener)>, wake: &OwnedFd, mut serve: Serve) {
    struct Stopped(Arc<Drain>);
    impl Drop for Stopped {
        fn drop(&mut self) {
            self.0.swept.store(true, Ordering::SeqCst);
        }
    }
    let _stopped = Stopped(serve.drain.clone());
    let mut seen = BTreeSet::new();
    loop {
        let mut fds: Vec<PollFd<'_>> = listeners
            .iter()
            .map(|(_, l)| PollFd::new(l, PollFlags::IN))
            .chain([PollFd::new(wake, PollFlags::IN)])
            .collect();
        match poll(&mut fds, None) {
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => continue,
            Err(e) => {
                let _ = serve.events.send(Event::Violation(format!("vsock listener: {e}")));
                return;
            }
        }
        let ready: Vec<bool> = fds.iter().map(|f| !f.revents().is_empty()).collect();
        drop(fds);
        // The wake pipe is last.
        if ready.last().copied().unwrap_or(true) {
            let mut b = [0u8; 1];
            match rustix::io::read(wake, &mut b) {
                Ok(1) if b == [SWEEP] => {
                    for (p, l) in &listeners {
                        while accept(*p, l, &mut seen, &mut serve) == Accept::Served {}
                    }
                    serve.drain.swept.store(true, Ordering::SeqCst);
                    continue;
                }
                Err(rustix::io::Errno::INTR | rustix::io::Errno::AGAIN) => continue,
                // STOP, or the session is gone.
                _ => return,
            }
        }
        for (i, (p, l)) in listeners.iter().enumerate() {
            if ready.get(i).copied().unwrap_or(false) && accept(*p, l, &mut seen, &mut serve) == Accept::Failed {
                return;
            }
        }
    }
}

#[derive(PartialEq, Eq)]
enum Accept {
    Served,
    /// Nothing to accept.
    Empty,
    /// The listener cannot go on (reported as a violation).
    Failed,
}

/// Accepts one connection on port `p`, if any, and serves it.
fn accept(p: u32, l: &UnixListener, seen: &mut BTreeSet<u32>, serve: &mut Serve) -> Accept {
    let stream = match l.accept() {
        Ok((s, _)) => s,
        Err(e) if e.kind() == ErrorKind::WouldBlock => return Accept::Empty,
        Err(e) if e.kind() == ErrorKind::Interrupted => return Accept::Served,
        Err(e) => {
            let _ = serve
                .events
                .send(Event::Violation(format!("accept on vsock port {p}: {e}")));
            return Accept::Failed;
        }
    };
    if p != port::EXEC && !seen.insert(p) {
        let _ = serve
            .events
            .send(Event::Violation(format!("a second connection on vsock port {p}")));
        return Accept::Served;
    }
    if stream.set_nonblocking(false).is_err() {
        return Accept::Served;
    }
    // The control connection and the output streams are drained to EOF after the
    // VM ends; stdin need not be. Recorded before they are served.
    if p == port::CONTROL {
        serve.drain.ports().insert(p, Open::default());
    } else if [port::STDOUT, port::STDERR, port::TTY].contains(&p) {
        let socket = stream.try_clone().ok();
        serve.drain.ports().insert(p, Open { writing: false, socket });
    }
    if let Err(e) = serve.dispatch(p, stream) {
        let _ = serve.events.send(Event::Violation(format!("vsock port {p}: {e}")));
    }
    Accept::Served
}

impl Serve {
    fn dispatch(&mut self, p: u32, stream: UnixStream) -> Result<()> {
        let events = self.events.clone();
        let drain = self.drain.clone();
        match p {
            port::CONTROL => {
                let (config, reply, writer) = (self.config.clone(), self.reply.take(), self.writer.clone());
                let (execs, after) = (self.execs.clone(), std::mem::take(&mut self.after_config));
                let deadline = self.boot_deadline;
                spawn("control-reader", move || {
                    control(
                        stream, &config, deadline, reply, after, &events, &writer, &drain, &execs,
                    )
                })?;
            }
            port::EXEC => {
                // A guest may have no more connections waiting to name their stream than
                // the host's execs have streams to connect (each holds a thread).
                let headers = self.headers.clone();
                if headers.fetch_add(1, Ordering::SeqCst) >= self.execs.unconnected() {
                    headers.fetch_sub(1, Ordering::SeqCst);
                    return Err(Error::refused("a stream on port 1029 that no exec expects"));
                }
                let execs = self.execs.clone();
                spawn("exec-stream", move || exec_stream(stream, &execs, &events, &headers))?;
            }
            port::STDIN => {
                if let Some(input) = self.stdin.take() {
                    spawn("stdin", move || copy_in(input, stream))?;
                }
            }
            port::STDOUT | port::STDERR | port::TTY => {
                let sink = if p == port::STDERR {
                    self.stderr.take()
                } else {
                    self.stdout.take()
                };
                if p == port::TTY
                    && let Some(input) = self.stdin.take()
                {
                    let (to, escape) = (stream.try_clone()?, self.escape_keys);
                    // So a guest not reading its terminal cannot hold up the escape keys.
                    rustix::net::sockopt::set_socket_timeout(
                        &to,
                        rustix::net::sockopt::Timeout::Send,
                        Some(SEND_TIMEOUT),
                    )
                    .map_err(std::io::Error::from)?;
                    let events = events.clone();
                    spawn("tty-in", move || tty_in(input, to, escape, &events))?;
                }
                if let Some(sink) = sink {
                    spawn("output", move || copy_out(stream, sink, p, &drain, &events))?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// Reads guest messages through the state machine; answers the first `Hello`.
/// Reports the end of the control connection as `Eof`, however it ended.
#[allow(clippy::too_many_arguments)]
fn control(
    stream: UnixStream,
    config: &Config,
    boot_deadline: Option<Instant>,
    reply: Option<Vec<u8>>,
    after: Vec<HostMessage>,
    events: &Sender<Event>,
    writer: &Sender<UnixStream>,
    drain: &Drain,
    execs: &Execs,
) {
    read_control(stream, config, boot_deadline, reply, after, events, writer, execs);
    drain.ports().remove(&port::CONTROL);
    let _ = events.send(Event::Eof);
}

#[allow(clippy::too_many_arguments)]
fn read_control(
    stream: UnixStream,
    config: &Config,
    boot_deadline: Option<Instant>,
    reply: Option<Vec<u8>>,
    mut after: Vec<HostMessage>,
    events: &Sender<Event>,
    writer: &Sender<UnixStream>,
    execs: &Execs,
) {
    let violation = |why: String| {
        let _ = events.send(Event::Violation(why));
    };
    if let Err(e) =
        rustix::net::sockopt::set_socket_timeout(&stream, rustix::net::sockopt::Timeout::Send, Some(SEND_TIMEOUT))
    {
        // Without it a guest that stops reading could block the writer: refuse the session.
        return violation(format!("control socket: setting its send timeout: {e}"));
    }
    let (mut reader, mut w) = match stream.try_clone() {
        Ok(r) => (r, stream),
        Err(e) => return violation(format!("control socket: {e}")),
    };
    let mut proto = Protocol::new(config);
    loop {
        let msg = match read_message::<_, GuestMessage>(&mut reader) {
            Ok(Some(m)) => m,
            Ok(None) => {
                let _ = events.send(Event::ControlClosed);
                return;
            }
            Err(e) => return violation(format!("guest protocol error: {e}")),
        };
        match proto.accept(&msg) {
            // After InitFailed: not the main loop's concern.
            Ok(Accepted::Ignored) => continue,
            Ok(Accepted::Hello) => {
                // The main loop learns of Hello before the guest gets Config, so
                // nothing the guest does next (a terminal's Ctrl-] q, say) can
                // reach it first and count as before Hello.
                if events.send(Event::Guest(msg)).is_err() {
                    return;
                }
                let sent = match &reply {
                    None => {
                        // Only what the guest's version defines is sent (spec §9.8).
                        if let Some(why) = version_refusal(proto.version(), config) {
                            return violation(why);
                        }
                        let mut config = config.clone();
                        if !config.services.is_empty() {
                            config.ready_timeout_ms = Some(ready_timeout(boot_deadline, Instant::now()));
                        }
                        write_message(&mut w, &HostMessage::Config(Box::new(config))).map_err(|e| e.to_string())
                    }
                    Some(raw) => w.write_all(raw).map_err(|e| e.to_string()),
                };
                if let Err(e) = sent {
                    return violation(format!("sending Config: {e}"));
                }
                // The volumes' first files, before anything the writer sends.
                for m in std::mem::take(&mut after) {
                    if let Err(e) = write_message(&mut w, &m) {
                        return violation(format!("sending the volumes' files: {e}"));
                    }
                }
                match w.try_clone() {
                    Ok(c) => {
                        let _ = writer.send(c);
                    }
                    Err(e) => return violation(format!("control socket: {e}")),
                }
            }
            Ok(Accepted::Recorded) => {
                let last = matches!(msg, GuestMessage::Exited(_) | GuestMessage::InitFailed(_));
                if events.send(Event::Guest(msg)).is_err() {
                    return;
                }
                if last {
                    // The guest waits for this before it ends the VM, so its final message
                    // is not lost with it; reading goes on to EOF.
                    let _ = w.shutdown(std::net::Shutdown::Write);
                }
            }
            Ok(Accepted::Exec) => {
                if let Err(why) = execs.guest(&msg) {
                    return violation(why);
                }
            }
            Err(v) => return violation(v.0),
        }
    }
}

/// The guest's deadline for its services to become ready, from `Config`'s
/// arrival: what remains of the boot timeout, less [`READY_MARGIN`] (at least
/// 1 ms; without a boot deadline, the most `Config` can carry).
fn ready_timeout(boot_deadline: Option<Instant>, now: Instant) -> u32 {
    match boot_deadline {
        None => u32::MAX,
        Some(d) => {
            let left = d.saturating_duration_since(now).saturating_sub(READY_MARGIN);
            u32::try_from(left.as_millis()).unwrap_or(u32::MAX).max(1)
        }
    }
}

/// Writes queued host messages once `Config` has gone out.
fn writer(stream: &Receiver<UnixStream>, out: &Receiver<Out>, events: &Sender<Event>, files: &FileBudget) {
    struct Closed<'a>(&'a FileBudget);
    impl Drop for Closed<'_> {
        fn drop(&mut self) {
            self.0.close();
        }
    }
    let _closed = Closed(files);
    let Ok(mut s) = stream.recv() else { return };
    for item in out {
        let msg = match &item {
            Out::Stop => return,
            Out::Msg(m) | Out::File(m) => Some(m),
            Out::Raw(_) => None,
        };
        let r = match (msg, &item) {
            (Some(m), _) => {
                let r = write_message(&mut s, m).map_err(|e| match e {
                    kiln_proto::ProtoError::Io(io) => io,
                    other => std::io::Error::other(other.to_string()),
                });
                if matches!(item, Out::File(_)) {
                    files.done();
                }
                r
            }
            (None, Out::Raw(b)) => s.write_all(b),
            (None, _) => Ok(()),
        };
        match r {
            Ok(()) => {}
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                let _ = events.send(Event::Violation("the guest is not reading its control channel".into()));
                return;
            }
            // The VM is gone, or going.
            Err(_) => return,
        }
    }
}

/// Streams guest output to `sink`. A sink that fails (a closed pipe) is dropped,
/// but the guest's output is still read to EOF, so the guest never blocks on it.
/// Every byte read or written counts as movement for the drain bound, and time in
/// a write to the sink does not count against it.
fn copy_out(mut from: UnixStream, mut sink: Box<dyn Write + Send>, p: u32, drain: &Drain, events: &Sender<Event>) {
    let mut buf = vec![0u8; 64 * 1024];
    let mut ok = true;
    loop {
        match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                drain.moved(n);
                if ok {
                    // However long the sink takes, the drain waits for it (after a real end).
                    drain.writing(p, true);
                    ok = write_moving(sink.as_mut(), buf.get(..n).unwrap_or_default(), drain);
                    drain.writing(p, false);
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    drain.ports().remove(&p);
    let _ = events.send(Event::Eof);
}

/// `write_all` and `flush`, counting each write's bytes as they go; false when
/// the sink fails.
fn write_moving(sink: &mut dyn Write, mut bytes: &[u8], drain: &Drain) -> bool {
    while !bytes.is_empty() {
        match sink.write(bytes) {
            Ok(0) => return false,
            Ok(n) => {
                drain.moved(n);
                bytes = bytes.get(n..).unwrap_or_default();
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
    sink.flush().is_ok()
}

/// Serves one connection on port 1029: its header names an exec the host started and
/// one of its streams (anything else is a violation, S5); then it relays that stream.
fn exec_stream(mut stream: UnixStream, execs: &Execs, events: &Sender<Event>, headers: &AtomicUsize) {
    let violation = |why: String| {
        let _ = events.send(Event::Violation(why));
    };
    let read = read_header(&mut stream);
    headers.fetch_sub(1, Ordering::SeqCst);
    let header = match read {
        Ok(h) => h,
        Err(e) => return violation(format!("an exec stream's header: {e}")),
    };
    if let Err(e) = stream.set_read_timeout(None) {
        return violation(format!("an exec stream's header: {e}"));
    }
    let (id, kind) = match ExecStream::parse(header) {
        Ok(h) => h,
        Err(e) => return violation(e.to_string()),
    };
    match execs.connect(id, kind) {
        Err(why) => violation(why),
        Ok(Relay::In(input)) => copy_in(input, stream),
        Ok(Relay::Out(sink)) => {
            copy_plain(stream, sink);
            execs.output_closed(id);
        }
        Ok(Relay::Tty { input, output }) => {
            if let Some(input) = input {
                match stream.try_clone() {
                    Ok(to) => {
                        let _ = spawn("exec-tty-in", move || copy_in(input, to));
                    }
                    Err(e) => return violation(format!("exec {id}'s terminal: {e}")),
                }
            }
            copy_plain(stream, output);
            execs.output_closed(id);
        }
    }
}

/// An exec stream's header, within [`HEADER_TIMEOUT`] in all.
fn read_header(stream: &mut UnixStream) -> std::io::Result<[u8; EXEC_HEADER]> {
    let deadline = Instant::now() + HEADER_TIMEOUT;
    let mut header = [0u8; EXEC_HEADER];
    let mut got = 0;
    while got < EXEC_HEADER {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::Error::from(ErrorKind::TimedOut));
        }
        stream.set_read_timeout(Some(left))?;
        match stream.read(&mut header[got..]) {
            Ok(0) => return Err(std::io::Error::from(ErrorKind::UnexpectedEof)),
            Ok(n) => got += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(header)
}

/// Copies an exec's output to its sink until EOF; a sink that fails is dropped, and the
/// rest is read and discarded, so the guest never blocks on it.
fn copy_plain(mut from: UnixStream, mut sink: Box<dyn Write + Send>) {
    let mut buf = vec![0u8; 64 * 1024];
    let mut ok = true;
    loop {
        match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if ok {
                    ok = sink.write_all(buf.get(..n).unwrap_or_default()).is_ok() && sink.flush().is_ok();
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

/// Copies stdin to the guest; EOF is a half-close.
fn copy_in(mut from: Box<dyn Read + Send>, mut to: UnixStream) {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if to.write_all(buf.get(..n).unwrap_or_default()).is_err() {
                    return;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    let _ = to.shutdown(std::net::Shutdown::Write);
}

/// Copies the terminal's input to the guest, acting on escape sequences. The
/// keys in each read act before its bytes are written, and a guest that stops
/// reading its terminal loses input rather than holding up the keys: a write that
/// makes no progress within the socket's send timeout drops the rest of its bytes,
/// and later input is offered without waiting until the guest reads again.
fn tty_in(mut from: Box<dyn Read + Send>, mut to: UnixStream, escape: bool, events: &Sender<Event>) {
    let mut keys = Escape::default();
    let mut buf = vec![0u8; 4096];
    let mut stalled = false;
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return,
        };
        let read = buf.get(..n).unwrap_or_default();
        let parts = if escape {
            keys.feed(read)
        } else {
            vec![Key::Data(read.to_vec())]
        };
        for k in &parts {
            match k {
                Key::Data(_) => {}
                Key::Shutdown => {
                    let _ = events.send(Event::Shutdown);
                }
                Key::Kill => {
                    let _ = events.send(Event::Kill);
                }
            }
        }
        for k in parts {
            if let Key::Data(d) = k
                && !write_tty(&mut to, &d, &mut stalled)
            {
                return;
            }
        }
    }
}

/// Writes `bytes` to the guest's terminal; false when the connection is gone.
/// See [`tty_in`] for `stalled`.
fn write_tty(to: &mut UnixStream, mut bytes: &[u8], stalled: &mut bool) -> bool {
    while !bytes.is_empty() {
        let r = if *stalled {
            rustix::net::send(&*to, bytes, rustix::net::SendFlags::DONTWAIT).map_err(std::io::Error::from)
        } else {
            to.write(bytes)
        };
        match r {
            Ok(0) => return false,
            Ok(n) => {
                *stalled = false;
                bytes = bytes.get(n..).unwrap_or_default();
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                *stalled = true;
                return true;
            }
            Err(_) => return false,
        }
    }
    true
}
