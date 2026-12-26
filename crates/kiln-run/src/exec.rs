//! The host's record of a session's execs (kiln-shim exec and volumes design §4,
//! threat S5). Ids are the host's. Every exec message the guest sends and every
//! stream it connects on port 1029 is checked here, against an exec the host started,
//! in its expected state, at most once. Anything else is a violation. An exec's exit is
//! reported once the guest's `ExecExited` has arrived and its output streams have
//! reached EOF, so its output is complete when its exit is known.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{Read, Write};
use std::sync::mpsc::Sender;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

use kiln_proto::{ExecStream, GuestMessage, MAX_EXECS, Usage};

/// The exit code reported for an exec the VM's end cut short (killed, as runc reports
/// the execs of a container whose init died).
pub const EXEC_KILLED: i32 = 137;

/// How long starting an exec waits for a snapshot to be over.
const FROZEN_WAIT: Duration = Duration::from_secs(120);

/// Where an exec's events go, with its id.
pub type ExecReport = Sender<(u32, ExecEvent)>;

/// What happened to an exec (or a pod's container, which is one to the host), in this
/// order: `Started` or `Failed`, then `Exited`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecEvent {
    Started,
    /// It never ran; the guest's message (untrusted: sanitise it before printing).
    Failed(String),
    /// A container's memory ran out and the guest's kernel killed in it; `Exited` follows.
    Oom,
    /// Its exit code, or `128 + signal`.
    Exited(i32),
}

/// A question the guest has yet to answer.
pub enum Asked {
    /// `None` when the container is not running.
    Stats(Sender<Option<Usage>>),
    /// `Err` is the guest's reason (untrusted: sanitise it before printing).
    Update(Sender<Result<(), String>>),
}

/// The most questions open at once.
const MAX_ASKED: usize = 256;

/// Where an exec's stdio goes. With a terminal, `stdout` is the terminal's output
/// and `stdin` its input, and `stderr` is unused.
pub struct ExecStreams {
    pub stdin: Option<Box<dyn Read + Send>>,
    pub stdout: Box<dyn Write + Send>,
    pub stderr: Option<Box<dyn Write + Send>>,
}

/// What a connected stream relays.
pub enum Relay {
    /// Host to guest; EOF is a half-close.
    In(Box<dyn Read + Send>),
    /// Guest to host.
    Out(Box<dyn Write + Send>),
    /// The terminal: its output, and its input when the exec has one.
    Tty {
        input: Option<Box<dyn Read + Send>>,
        output: Box<dyn Write + Send>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Sent,
    Started,
    Exited(i32),
}

struct Entry {
    state: State,
    tty: bool,
    stdin: bool,
    streams: Option<ExecStreams>,
    connected: BTreeSet<ExecStream>,
    /// Output streams not yet at EOF.
    open: u8,
    report: ExecReport,
}

impl Entry {
    fn expects(&self, s: ExecStream) -> bool {
        match s {
            ExecStream::Tty => self.tty,
            ExecStream::Stdin => !self.tty && self.stdin,
            ExecStream::Stdout | ExecStream::Stderr => !self.tty,
        }
    }

    /// The streams it has yet to connect.
    fn missing(&self) -> BTreeSet<ExecStream> {
        [
            ExecStream::Stdin,
            ExecStream::Stdout,
            ExecStream::Stderr,
            ExecStream::Tty,
        ]
        .into_iter()
        .filter(|s| self.expects(*s) && !self.connected.contains(s))
        .collect()
    }

    fn send(&self, id: u32, e: ExecEvent) {
        let _ = self.report.send((id, e));
    }
}

/// How many ended execs' late streams are remembered: a guest may also end one without ever
/// connecting them.
const MAX_LATE: usize = 64;

#[derive(Default)]
struct Table {
    live: BTreeMap<u32, Entry>,
    /// Streams an exec had not connected when it ended, oldest first. The guest opened them
    /// before it said so, but on connections of their own, which may be heard of later: an
    /// exec that failed has its outputs, and a short one its stdin.
    late: VecDeque<(u32, BTreeSet<ExecStream>)>,
}

impl Table {
    /// Forgets exec `id`, except for the streams that may still come.
    fn retire(&mut self, id: u32) {
        let Some(e) = self.live.remove(&id) else { return };
        let missing = e.missing();
        if !missing.is_empty() {
            if self.late.len() >= MAX_LATE {
                self.late.pop_front();
            }
            self.late.push_back((id, missing));
        }
    }

    /// Whether this is a stream an ended exec had yet to connect: each may come once.
    fn came_late(&mut self, id: u32, stream: ExecStream) -> bool {
        let Some(i) = self.late.iter().position(|(l, s)| *l == id && s.contains(&stream)) else {
            return false;
        };
        let streams = &mut self.late[i].1;
        streams.remove(&stream);
        if streams.is_empty() {
            self.late.remove(i);
        }
        true
    }
}

/// A session's execs.
pub struct Execs {
    map: Mutex<Table>,
    /// The most at once.
    max: usize,
    /// What was asked of the guest, oldest first: it answers in order. Locked before `door`.
    asked: Mutex<VecDeque<(u32, Asked)>>,
    /// Whether an exec may be added. Locked before `map` where both are.
    door: Mutex<Door>,
    changed: Condvar,
}

#[derive(Default)]
struct Door {
    /// The VM has ended: no exec is added any more.
    ended: bool,
    /// The guest is suspended: adding one waits.
    frozen: bool,
}

impl Default for Execs {
    fn default() -> Self {
        Self::new(MAX_EXECS)
    }
}

impl Execs {
    pub fn new(max: usize) -> Self {
        Self {
            map: Mutex::default(),
            max,
            asked: Mutex::default(),
            door: Mutex::default(),
            changed: Condvar::new(),
        }
    }

    /// Records a question about container `id`, and sends it with `send` (false: it was
    /// not sent) before another can get in between.
    pub fn ask(&self, id: u32, what: Asked, send: impl FnOnce() -> bool) -> Result<(), String> {
        let mut asked = self.asked.lock().unwrap_or_else(|e| e.into_inner());
        if self.door().ended {
            return Err("the VM has ended".into());
        }
        if asked.len() >= MAX_ASKED || !send() {
            return Err("the guest is busy".into());
        }
        asked.push_back((id, what));
        Ok(())
    }

    /// The guest's answer: it must be to the oldest question.
    fn answered(&self, msg: &GuestMessage) -> Result<(), String> {
        let oldest = self.asked.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
        match (msg, oldest) {
            (GuestMessage::Stats(s), Some((id, Asked::Stats(to)))) if s.id == id => {
                let _ = to.send(s.usage.clone());
            }
            (GuestMessage::ContainerUpdated(u), Some((id, Asked::Update(to)))) if u.id == id => {
                let _ = to.send(u.error.clone().map_or(Ok(()), Err));
            }
            _ => return Err("an answer to nothing the host asked".into()),
        }
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, Table> {
        self.map.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn door(&self) -> MutexGuard<'_, Door> {
        self.door.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Holds new execs back for a snapshot; refused while one runs.
    pub fn freeze(&self) -> Result<(), String> {
        let mut door = self.door();
        match self.lock().live.len() {
            0 => {}
            1 => return Err("an exec is running in the guest".into()),
            n => return Err(format!("{n} execs are running in the guest")),
        }
        door.frozen = true;
        Ok(())
    }

    /// Lets execs start again.
    pub fn thaw(&self) {
        self.door().frozen = false;
        self.changed.notify_all();
    }

    /// Records an exec the host is about to start, once no snapshot is being taken. Refused
    /// for a reused id, beyond the most at once, and once the VM has ended.
    pub fn add(&self, id: u32, tty: bool, streams: ExecStreams, report: ExecReport) -> Result<(), String> {
        let (door, wait) = self
            .changed
            .wait_timeout_while(self.door(), FROZEN_WAIT, |d| d.frozen && !d.ended)
            .unwrap_or_else(|e| e.into_inner());
        if door.ended {
            return Err("the VM has ended".into());
        }
        if wait.timed_out() {
            return Err("a snapshot of the guest is taking too long".into());
        }
        let mut map = self.lock();
        if id == 0 || map.live.contains_key(&id) {
            return Err(format!("exec id {id} is in use"));
        }
        if map.live.len() >= self.max {
            return Err(format!("at most {} execs run at once", self.max));
        }
        map.live.insert(
            id,
            Entry {
                state: State::Sent,
                tty,
                stdin: streams.stdin.is_some(),
                streams: Some(streams),
                connected: BTreeSet::new(),
                open: if tty { 1 } else { 2 },
                report,
            },
        );
        Ok(())
    }

    /// Checks a guest exec message and reports it; `Err` is a violation.
    pub fn guest(&self, msg: &GuestMessage) -> Result<(), String> {
        let mut map = self.lock();
        let (id, name) = match msg {
            GuestMessage::ExecStarted(m) => (m.id, "ExecStarted"),
            GuestMessage::ExecExited(m) => (m.id, "ExecExited"),
            GuestMessage::ExecFailed(m) => (m.id, "ExecFailed"),
            GuestMessage::Stats(_) | GuestMessage::ContainerUpdated(_) => {
                drop(map);
                return self.answered(msg);
            }
            _ => return Ok(()),
        };
        let Some(e) = map.live.get_mut(&id) else {
            return Err(format!("{name} for exec {id}, which the host did not start"));
        };
        match (msg, e.state) {
            (GuestMessage::ExecStarted(_), State::Sent) => {
                e.state = State::Started;
                e.send(id, ExecEvent::Started);
            }
            (GuestMessage::ExecFailed(f), State::Sent) => {
                e.send(id, ExecEvent::Failed(f.message.clone()));
                map.retire(id);
            }
            (GuestMessage::ExecExited(x), State::Started) => {
                e.state = State::Exited(x.exit_code());
                if x.oom {
                    e.send(id, ExecEvent::Oom);
                }
                Self::settle(&mut map, id);
            }
            (_, state) => return Err(format!("{name} for exec {id} in state {state:?}")),
        }
        Ok(())
    }

    /// A connection on port 1029 opened with `(id, stream)`: what it relays. `Err` is a
    /// violation (an exec the host did not start, a stream it does not have, a second
    /// connection for one). A stream that an exec opened before it ended is none.
    pub fn connect(&self, id: u32, stream: ExecStream) -> Result<Relay, String> {
        let mut map = self.lock();
        if map.came_late(id, stream) {
            // Nobody waits for it any more: drained, or ended at once.
            return Ok(match stream {
                ExecStream::Stdin => Relay::In(Box::new(std::io::empty())),
                _ => Relay::Out(Box::new(std::io::sink())),
            });
        }
        let Some(e) = map.live.get_mut(&id) else {
            return Err(format!(
                "a {stream:?} stream for exec {id}, which the host did not start"
            ));
        };
        if !e.expects(stream) || !e.connected.insert(stream) {
            return Err(format!("an unexpected {stream:?} stream for exec {id}"));
        }
        let s = e.streams.as_mut().expect("streams are kept until the exec is done");
        let gone = || format!("exec {id}'s {stream:?} stream is gone");
        Ok(match stream {
            ExecStream::Stdin => Relay::In(s.stdin.take().ok_or_else(gone)?),
            ExecStream::Stdout => Relay::Out(std::mem::replace(&mut s.stdout, Box::new(std::io::sink()))),
            // An exec without a stderr sink (containerd gave none): its stderr is discarded.
            ExecStream::Stderr => Relay::Out(s.stderr.take().unwrap_or_else(|| Box::new(std::io::sink()))),
            ExecStream::Tty => Relay::Tty {
                input: s.stdin.take(),
                output: std::mem::replace(&mut s.stdout, Box::new(std::io::sink())),
            },
        })
    }

    /// An output stream of exec `id` reached EOF.
    pub fn output_closed(&self, id: u32) {
        let mut map = self.lock();
        if let Some(e) = map.live.get_mut(&id) {
            e.open = e.open.saturating_sub(1);
            Self::settle(&mut map, id);
        }
    }

    /// Reports the exit once both the guest's `ExecExited` and EOF on every output
    /// stream have arrived, and forgets the exec.
    fn settle(map: &mut Table, id: u32) {
        if let Some(e) = map.live.get(&id)
            && let State::Exited(code) = e.state
            && e.open == 0
        {
            e.send(id, ExecEvent::Exited(code));
            map.retire(id);
        }
    }

    /// The VM has ended: every exec not yet reported ends now (one that never started
    /// fails, the others are killed).
    pub fn end(&self) {
        self.door().ended = true;
        self.changed.notify_all();
        // Whoever asked learns that there is no answer.
        self.asked.lock().unwrap_or_else(|e| e.into_inner()).clear();
        let mut map = self.lock();
        for (id, e) in std::mem::take(&mut map.live) {
            match e.state {
                State::Sent => e.send(id, ExecEvent::Failed("the VM ended before the exec started".into())),
                State::Started => e.send(id, ExecEvent::Exited(EXEC_KILLED)),
                State::Exited(code) => e.send(id, ExecEvent::Exited(code)),
            }
        }
    }

    /// The streams the host's execs may still connect: what a guest may have open on
    /// port 1029 before it has said which stream each is.
    pub fn unconnected(&self) -> usize {
        let map = self.lock();
        let late: usize = map.late.iter().map(|(_, s)| s.len()).sum();
        map.live.values().map(|e| e.missing().len()).sum::<usize>() + late
    }

    /// Execs not yet reported.
    pub fn len(&self) -> usize {
        self.lock().live.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().live.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{Receiver, channel};

    use kiln_proto::{ExecExited, ExecFailed, ExecStarted};

    use super::*;

    fn streams(stdin: bool) -> ExecStreams {
        ExecStreams {
            stdin: stdin.then(|| Box::new(std::io::empty()) as Box<dyn Read + Send>),
            stdout: Box::new(std::io::sink()),
            stderr: Some(Box::new(std::io::sink())),
        }
    }

    fn execs() -> (Execs, ExecReport, Receiver<(u32, ExecEvent)>) {
        let (tx, rx) = channel();
        (Execs::default(), tx, rx)
    }

    fn started(id: u32) -> GuestMessage {
        GuestMessage::ExecStarted(ExecStarted { id })
    }

    fn exited(id: u32, code: i32) -> GuestMessage {
        GuestMessage::ExecExited(ExecExited {
            id,
            signaled: false,
            code,
            oom: false,
        })
    }

    #[test]
    fn exit_waits_for_the_output() {
        let (x, tx, rx) = execs();
        x.add(1, false, streams(true), tx).unwrap();
        assert!(matches!(x.connect(1, ExecStream::Stdout).unwrap(), Relay::Out(_)));
        assert!(matches!(x.connect(1, ExecStream::Stderr).unwrap(), Relay::Out(_)));
        assert!(matches!(x.connect(1, ExecStream::Stdin).unwrap(), Relay::In(_)));
        x.guest(&started(1)).unwrap();
        assert_eq!(rx.try_recv().unwrap(), (1, ExecEvent::Started));
        x.output_closed(1);
        x.guest(&exited(1, 3)).unwrap();
        assert!(rx.try_recv().is_err(), "stderr is still open");
        x.output_closed(1);
        assert_eq!(rx.try_recv().unwrap(), (1, ExecEvent::Exited(3)));
        assert!(x.is_empty());
        assert!(x.guest(&exited(1, 3)).is_err(), "a retired id");
    }

    #[test]
    fn forged_ids_streams_and_sequences_are_violations() {
        let (x, tx, _rx) = execs();
        x.add(1, false, streams(false), tx.clone()).unwrap();
        x.add(2, true, streams(true), tx.clone()).unwrap();
        assert!(x.add(2, false, streams(false), tx.clone()).is_err(), "a reused id");
        assert!(x.add(0, false, streams(false), tx).is_err());
        assert_eq!(x.unconnected(), 2 + 1, "stdout and stderr, and a terminal");
        assert!(x.connect(9, ExecStream::Stdout).is_err(), "not started by the host");
        assert!(x.connect(1, ExecStream::Stdin).is_err(), "no stdin requested");
        assert!(x.connect(1, ExecStream::Tty).is_err(), "not a terminal");
        x.connect(1, ExecStream::Stdout).unwrap();
        assert!(x.connect(1, ExecStream::Stdout).is_err(), "a second stdout");
        assert!(x.connect(2, ExecStream::Stdout).is_err(), "a terminal has no stdout");
        assert!(matches!(
            x.connect(2, ExecStream::Tty).unwrap(),
            Relay::Tty { input: Some(_), .. }
        ));
        assert!(x.guest(&exited(1, 0)).is_err(), "exited before started");
        x.guest(&started(1)).unwrap();
        assert!(x.guest(&started(1)).is_err(), "started twice");
        let failed = GuestMessage::ExecFailed(ExecFailed::new(1, None, "x"));
        assert!(x.guest(&failed).is_err(), "failed after started");
        assert!(x.guest(&started(7)).is_err());
    }

    /// The guest opens an exec's streams before it knows that the command cannot start (or
    /// that it was a short one), and the host may hear of them in any order.
    #[test]
    fn streams_that_come_after_their_exec_ended_are_no_violation() {
        let (x, tx, _rx) = execs();
        x.add(1, false, streams(false), tx.clone()).unwrap();
        x.connect(1, ExecStream::Stdout).unwrap();
        x.guest(&GuestMessage::ExecFailed(ExecFailed::new(1, Some(2), "x")))
            .unwrap();
        assert!(x.is_empty());
        assert_eq!(x.unconnected(), 1);
        assert!(x.connect(1, ExecStream::Stdout).is_err(), "a second stdout");
        assert!(x.connect(1, ExecStream::Stdin).is_err(), "it had none");
        assert!(matches!(x.connect(1, ExecStream::Stderr).unwrap(), Relay::Out(_)));
        x.output_closed(1);
        assert!(x.connect(1, ExecStream::Stderr).is_err(), "a second stderr");

        x.add(2, false, streams(true), tx.clone()).unwrap();
        x.guest(&started(2)).unwrap();
        for s in [ExecStream::Stdout, ExecStream::Stderr] {
            x.connect(2, s).unwrap();
            x.output_closed(2);
        }
        x.guest(&exited(2, 0)).unwrap();
        assert!(matches!(x.connect(2, ExecStream::Stdin).unwrap(), Relay::In(_)));
        assert_eq!(x.unconnected(), 0);

        // A guest that never connects them makes the host remember only so many.
        for id in 3..1000 {
            x.add(id, true, streams(false), tx.clone()).unwrap();
            x.guest(&GuestMessage::ExecFailed(ExecFailed::new(id, None, "x")))
                .unwrap();
        }
        assert_eq!(x.unconnected(), MAX_LATE);
        assert!(x.connect(3, ExecStream::Tty).is_err());
        x.connect(999, ExecStream::Tty).unwrap();
    }

    #[test]
    fn a_frozen_guest_holds_new_execs_back() {
        let (x, tx, _rx) = execs();
        x.add(1, false, streams(false), tx.clone()).unwrap();
        assert!(x.freeze().unwrap_err().contains("an exec is running"));
        x.guest(&GuestMessage::ExecFailed(ExecFailed::new(1, None, "x")))
            .unwrap();
        x.freeze().unwrap();
        std::thread::scope(|s| {
            let added = s.spawn(|| x.add(2, false, streams(false), tx.clone()));
            std::thread::sleep(Duration::from_millis(50));
            assert!(x.is_empty() && !added.is_finished());
            x.thaw();
            added.join().unwrap().unwrap();
        });
        assert_eq!(x.len(), 1);
    }

    #[test]
    fn failures_limits_and_the_end() {
        let (x, tx, rx) = execs();
        for id in 1..=MAX_EXECS as u32 {
            x.add(id, false, streams(false), tx.clone()).unwrap();
        }
        assert!(x.add(99, false, streams(false), tx.clone()).is_err(), "over the limit");
        x.guest(&GuestMessage::ExecFailed(ExecFailed::new(1, Some(2), "not found")))
            .unwrap();
        assert_eq!(rx.try_recv().unwrap(), (1, ExecEvent::Failed("not found".into())));
        x.add(99, false, streams(false), tx.clone()).unwrap();
        x.guest(&started(2)).unwrap();
        let _ = rx.try_recv();
        x.end();
        let events: Vec<_> = rx.try_iter().collect();
        assert!(events.contains(&(2, ExecEvent::Exited(EXEC_KILLED))));
        assert!(events.contains(&(3, ExecEvent::Failed("the VM ended before the exec started".into()))));
        assert_eq!(events.len(), MAX_EXECS);
        assert!(x.add(100, false, streams(false), tx).is_err(), "after the end");
    }

    #[test]
    fn answers_come_in_the_order_of_the_questions() {
        let e = Execs::default();
        let stats = |id| {
            let (tx, rx) = channel();
            e.ask(id, Asked::Stats(tx), || true).unwrap();
            rx
        };
        let (a, b) = (stats(1), stats(2));
        let answer = |id| {
            GuestMessage::Stats(Box::new(kiln_proto::Stats {
                id,
                usage: (id == 1).then(Usage::default),
            }))
        };
        e.guest(&answer(1)).unwrap();
        e.guest(&answer(2)).unwrap();
        assert_eq!((a.recv().unwrap(), b.recv().unwrap()), (Some(Usage::default()), None));
        assert!(e.guest(&answer(2)).is_err(), "not asked");
        let _rx = stats(3);
        assert!(e.guest(&answer(4)).is_err(), "another's");
        // The end answers whoever still waits, and nothing is asked after it.
        let c = stats(5);
        e.end();
        assert!(c.recv().is_err());
        assert!(e.ask(6, Asked::Stats(channel().0), || true).is_err());
    }

    #[test]
    fn an_oom_kill_comes_before_the_exit() {
        let (e, tx, rx) = execs();
        e.add(1, false, streams(false), tx).unwrap();
        e.guest(&started(1)).unwrap();
        for p in [ExecStream::Stdout, ExecStream::Stderr] {
            e.connect(1, p).unwrap();
            e.output_closed(1);
        }
        e.guest(&GuestMessage::ExecExited(ExecExited {
            id: 1,
            signaled: true,
            code: 9,
            oom: true,
        }))
        .unwrap();
        let got: Vec<_> = rx.try_iter().map(|(_, e)| e).collect();
        assert_eq!(got, [ExecEvent::Started, ExecEvent::Oom, ExecEvent::Exited(137)]);
    }
}
