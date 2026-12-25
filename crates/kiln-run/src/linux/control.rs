//! `<run_dir>/kiln.sock`: how other `kiln` commands reach a run (agent sandbox design §6.2).
//!
//! The socket is in the run directory, which only this user can enter, and outside the part
//! of it the VMM sees. A connection carries one request, a line of JSON, answered with lines
//! of JSON. An exec's stdio crosses as descriptors (`SCM_RIGHTS`) with its request, so its
//! bytes do not pass through here; its client then sends signals and terminal sizes, and
//! when the client goes away the exec gets SIGHUP. Both sides must be the same version of
//! kiln: the protocol is private and has no compatibility to keep.

use std::fs::File;
use std::io::{self, BufRead, BufReader, IoSlice, IoSliceMut, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use kiln_proto::{ExecStart, HostMessage, MAX_FRAME, Process, ProtoError, WindowSize, write_message};
use rustix::event::{PollFd, PollFlags, poll};
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer, SendAncillaryMessage,
    SendFlags, recvmsg, sendmsg,
};
use serde::{Deserialize, Serialize};

use super::run::RunHandle;
use super::signals::SignalTarget;
use crate::exec::{ExecEvent, ExecStreams};

/// The socket's name in the run directory.
pub const SOCKET: &str = "kiln.sock";
/// The longest line either side reads.
const MAX_LINE: usize = 1 << 20;
/// How long a client has to send its request, and to take an answer.
const CLIENT_WAIT: Duration = Duration::from_secs(10);
const MAX_FDS: usize = 3;
const VERSION: &str = env!("CARGO_PKG_VERSION");
const SIGHUP: i32 = 1;

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Request {
    /// The client's version of kiln.
    kiln: String,
    op: Op,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
enum Op {
    /// With its stdin (when it has one), stdout and stderr (without a terminal).
    Exec(ExecRequest),
    #[serde(rename_all = "camelCase")]
    Snapshot {
        dest: PathBuf,
        stop: bool,
    },
    Stop,
    Kill,
}

/// A command to run in the guest, next to its main process.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExecRequest {
    pub cmd: Vec<String>,
    /// Added to the main process's environment.
    pub env: Vec<String>,
    /// The main process's when `None`, as `user` is.
    pub working_dir: Option<String>,
    pub user: Option<String>,
    /// Run it on a terminal of this size.
    pub tty: Option<WindowSize>,
    /// Its stdin is relayed.
    pub stdin: bool,
}

/// What an exec's client sends after its request.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
enum ToExec {
    Signal(i32),
    Resize(WindowSize),
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
enum Reply {
    /// The request failed, or the exec never ran.
    Failed(String),
    /// The exec's exit code.
    Exited(i32),
    #[serde(rename_all = "camelCase")]
    Snapshot { paused_ms: u64 },
    /// A stop or kill was passed on.
    Done,
}

fn line(value: &impl Serialize) -> io::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// Sends the first line of a connection, with `fds`.
fn send_request(sock: &UnixStream, request: &Request, fds: &[BorrowedFd<'_>]) -> io::Result<()> {
    let bytes = line(request)?;
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
    let mut cmsg = SendAncillaryBuffer::new(&mut space);
    if !fds.is_empty() && !cmsg.push(SendAncillaryMessage::ScmRights(fds)) {
        return Err(io::Error::other("too many descriptors"));
    }
    let n = sendmsg(sock, &[IoSlice::new(&bytes)], &mut cmsg, SendFlags::NOSIGNAL)?;
    (&*sock).write_all(bytes.get(n..).unwrap_or_default())
}

/// Reads the first line of a connection, and the descriptors that came with it. The client
/// of an exec may send more lines at once: what follows the first is returned too.
fn recv_request(sock: &UnixStream) -> io::Result<(Request, Vec<OwnedFd>, Vec<u8>)> {
    let (mut bytes, mut fds) = (Vec::new(), Vec::new());
    let mut buf = vec![0u8; 64 * 1024];
    let end = loop {
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
        let mut cmsg = RecvAncillaryBuffer::new(&mut space);
        let r = match recvmsg(
            sock,
            &mut [IoSliceMut::new(&mut buf)],
            &mut cmsg,
            RecvFlags::CMSG_CLOEXEC,
        ) {
            Err(rustix::io::Errno::INTR) => continue,
            r => r?,
        };
        for m in cmsg.drain() {
            if let RecvAncillaryMessage::ScmRights(received) = m {
                fds.extend(received);
            }
        }
        if r.bytes == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let from = bytes.len();
        bytes.extend_from_slice(buf.get(..r.bytes).unwrap_or_default());
        if r.flags.contains(ReturnFlags::CTRUNC) || fds.len() > MAX_FDS {
            return Err(io::Error::other("too many descriptors"));
        }
        if let Some(i) = bytes.iter().skip(from).position(|&b| b == b'\n') {
            break from + i;
        }
        if bytes.len() > MAX_LINE {
            return Err(io::Error::other("the request is too long"));
        }
    };
    let rest = bytes.split_off(end + 1);
    // The version first: another one's request may not parse.
    #[derive(Deserialize)]
    struct Versioned {
        kiln: String,
    }
    let theirs: Versioned = serde_json::from_slice(&bytes)?;
    if theirs.kiln != VERSION {
        return Err(io::Error::other(format!(
            "this run belongs to kiln {VERSION}, and the command is kiln {}",
            theirs.kiln
        )));
    }
    Ok((serde_json::from_slice(&bytes)?, fds, rest))
}

type Connections = Arc<Mutex<Vec<(UnixStream, JoinHandle<()>)>>>;

/// Serves a run's control socket until dropped.
#[doc(hidden)]
pub struct Server {
    path: PathBuf,
    wake: OwnedFd,
    accept: Option<JoinHandle<()>>,
    connections: Connections,
}

impl Server {
    pub fn start(run_dir: &Path, run: RunHandle) -> io::Result<Self> {
        let path = run_dir.join(SOCKET);
        let listener = UnixListener::bind(&path)?;
        listener.set_nonblocking(true)?;
        let (wake_r, wake) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)?;
        let connections = Connections::default();
        let ids = Arc::new(AtomicU32::new(1));
        let accept = std::thread::Builder::new().name("control-accept".into()).spawn({
            let connections = connections.clone();
            move || {
                loop {
                    let mut fds = [
                        PollFd::new(&listener, PollFlags::IN),
                        PollFd::new(&wake_r, PollFlags::IN),
                    ];
                    match poll(&mut fds, None) {
                        Ok(_) | Err(rustix::io::Errno::INTR) => {}
                        Err(_) => return,
                    }
                    if !fds[1].revents().is_empty() {
                        return;
                    }
                    let Ok((sock, _)) = listener.accept() else {
                        // Nothing to accept after all, or no descriptors left for it.
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    };
                    let _ = sock.set_nonblocking(false);
                    let Ok(ours) = sock.try_clone() else { continue };
                    let (run, ids) = (run.clone(), ids.clone());
                    let spawned = std::thread::Builder::new()
                        .name("control".into())
                        .spawn(move || serve(&sock, &run, &ids));
                    let mut open = connections.lock().unwrap_or_else(|e| e.into_inner());
                    open.retain(|(_, t)| !t.is_finished());
                    if let Ok(t) = spawned {
                        open.push((ours, t));
                    }
                }
            }
        })?;
        Ok(Self {
            path,
            wake,
            accept: Some(accept),
            connections,
        })
    }
}

impl Drop for Server {
    /// The session has ended: every request still open is answered, then the socket goes.
    fn drop(&mut self) {
        let _ = rustix::io::write(&self.wake, b"x");
        if let Some(t) = self.accept.take() {
            let _ = t.join();
        }
        let _ = std::fs::remove_file(&self.path);
        let open = std::mem::take(&mut *self.connections.lock().unwrap_or_else(|e| e.into_inner()));
        for (sock, _) in &open {
            // Ends the wait for a request that has not come.
            let _ = sock.shutdown(std::net::Shutdown::Read);
        }
        for (_, t) in open {
            let _ = t.join();
        }
    }
}

fn serve(sock: &UnixStream, run: &RunHandle, ids: &AtomicU32) {
    let _ = sock.set_read_timeout(Some(CLIENT_WAIT));
    let _ = sock.set_write_timeout(Some(CLIENT_WAIT));
    let reply = match recv_request(sock) {
        Ok((request, fds, rest)) => answer(sock, run, ids, request.op, fds, rest),
        Err(e) => Reply::Failed(e.to_string()),
    };
    if let Ok(bytes) = line(&reply) {
        let _ = (&*sock).write_all(&bytes);
    }
    let _ = sock.shutdown(std::net::Shutdown::Both);
}

fn answer(sock: &UnixStream, run: &RunHandle, ids: &AtomicU32, op: Op, fds: Vec<OwnedFd>, rest: Vec<u8>) -> Reply {
    if matches!(op, Op::Exec(_) | Op::Snapshot { .. }) && !run.session.started() {
        return Reply::Failed("the run is still starting".into());
    }
    match op {
        Op::Exec(request) => exec(sock, run, ids, request, fds, rest).map_or_else(Reply::Failed, Reply::Exited),
        Op::Snapshot { dest, stop } => match run.snapshot(&dest, stop) {
            Ok(s) => Reply::Snapshot {
                paused_ms: u64::try_from(s.paused.as_millis()).unwrap_or(u64::MAX),
            },
            Err(e) => Reply::Failed(e),
        },
        Op::Stop => {
            run.session.terminate();
            Reply::Done
        }
        Op::Kill => {
            run.session.kill();
            Reply::Done
        }
    }
}

fn exec(
    sock: &UnixStream,
    run: &RunHandle,
    ids: &AtomicU32,
    request: ExecRequest,
    fds: Vec<OwnedFd>,
    rest: Vec<u8>,
) -> Result<i32, String> {
    if fds.len() != usize::from(request.stdin) + 1 + usize::from(request.tty.is_none()) {
        return Err("the exec's descriptors are missing".into());
    }
    let mut fds = fds.into_iter().map(File::from);
    let mut next = || fds.next().ok_or("the exec's descriptors are missing");
    let streams = ExecStreams {
        stdin: match request.stdin {
            true => Some(Box::new(next()?)),
            false => None,
        },
        stdout: Box::new(next()?),
        stderr: match request.tty {
            None => Some(Box::new(next()?)),
            Some(_) => None,
        },
    };
    let main = &run.config().process;
    let process = Process {
        entrypoint: Vec::new(),
        cmd: request.cmd,
        env: main.env.iter().chain(&request.env).cloned().collect(),
        working_dir: request.working_dir.or_else(|| main.working_dir.clone()),
        user: request.user.or_else(|| main.user.clone()),
    };
    // Never 0, which is no exec's id.
    let id = ids.fetch_add(1, Ordering::Relaxed).max(1);
    let (report, events) = channel();
    let start = ExecStart {
        id,
        process,
        tty: request.tty,
        stdin: request.stdin,
        container: None,
    };
    // Checked and measured here: what the guest refuses, or what does not fit a frame, would
    // end the run.
    let mut frame = Vec::new();
    match write_message(&mut frame, &HostMessage::ExecStart(start.clone())) {
        Ok(()) => {}
        Err(ProtoError::Oversize(n)) => {
            return Err(format!(
                "the command and its environment take {n} bytes, over the guest's {MAX_FRAME}"
            ));
        }
        Err(e) => return Err(e.to_string()),
    }
    run.session.exec(start, streams, report)?;

    let done = Arc::new(AtomicBool::new(false));
    let _ = sock.set_read_timeout(None);
    let from_client = sock.try_clone().and_then(|sock| {
        let (session, done) = (run.session.clone(), done.clone());
        std::thread::Builder::new().name("control-exec".into()).spawn(move || {
            let mut lines = BufReader::new(io::Cursor::new(rest).chain(&sock));
            while let Some(m) = read_line::<ToExec>(&mut lines) {
                match m {
                    ToExec::Signal(sig) if (1..=31).contains(&sig) => session.exec_signal(id, sig),
                    ToExec::Signal(_) => {}
                    ToExec::Resize(size) => session.exec_window_size(id, size),
                }
            }
            // The client is gone, as a terminal that was closed.
            if !done.load(Ordering::SeqCst) {
                session.exec_signal(id, SIGHUP);
            }
        })
    });
    let result = loop {
        match events.recv() {
            // A run's exec is no container: the guest never says `Oom` of it.
            Ok((_, ExecEvent::Started | ExecEvent::Oom)) => {}
            Ok((_, ExecEvent::Failed(why))) => break Err(why),
            Ok((_, ExecEvent::Exited(code))) => break Ok(code),
            Err(_) => break Err("the run has ended".into()),
        }
    };
    done.store(true, Ordering::SeqCst);
    let _ = sock.shutdown(std::net::Shutdown::Read);
    if let Ok(t) = from_client {
        let _ = t.join();
    }
    result
}

/// The next line; `None` at EOF, and for one that is too long or not a `T`.
fn read_line<T: for<'a> Deserialize<'a>>(r: &mut impl BufRead) -> Option<T> {
    let mut bytes = Vec::new();
    r.take(MAX_LINE as u64).read_until(b'\n', &mut bytes).ok()?;
    if bytes.last() != Some(&b'\n') {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

/// A connection to a run.
pub struct Client(UnixStream);

impl Client {
    pub fn connect(run_dir: &Path) -> io::Result<Self> {
        UnixStream::connect(run_dir.join(SOCKET)).map(Self)
    }

    fn call(&self, op: Op, fds: &[BorrowedFd<'_>]) -> Result<(), String> {
        let request = Request {
            kiln: VERSION.into(),
            op,
        };
        send_request(&self.0, &request, fds).map_err(|e| format!("the run's control socket: {e}"))
    }

    fn reply(&self) -> Result<Reply, String> {
        match read_line(&mut BufReader::new(&self.0)) {
            Some(Reply::Failed(why)) => Err(why),
            Some(r) => Ok(r),
            None => Err("the run has ended".into()),
        }
    }

    /// Snapshots the guest into `dest`, an absolute path; how long it stood still.
    pub fn snapshot(&self, dest: &Path, stop: bool) -> Result<Duration, String> {
        self.call(
            Op::Snapshot {
                dest: dest.to_path_buf(),
                stop,
            },
            &[],
        )?;
        match self.reply()? {
            Reply::Snapshot { paused_ms } => Ok(Duration::from_millis(paused_ms)),
            r => Err(format!("an unexpected answer: {r:?}")),
        }
    }

    /// Asks the guest to stop, as SIGTERM to its `kiln run` does.
    pub fn stop(&self) -> Result<(), String> {
        self.call(Op::Stop, &[])?;
        self.reply().map(drop)
    }

    /// Kills the VM.
    pub fn kill(&self) -> Result<(), String> {
        self.call(Op::Kill, &[])?;
        self.reply().map(drop)
    }

    /// Starts an exec with these descriptors: `stdin` exactly when the request has one, and
    /// `stderr` when it has no terminal. `stdin` should be one that ends with this process,
    /// such as a pipe: the run reads it.
    pub fn exec(
        self,
        request: ExecRequest,
        stdin: Option<BorrowedFd<'_>>,
        stdout: BorrowedFd<'_>,
        stderr: BorrowedFd<'_>,
    ) -> Result<ExecClient, String> {
        let tty = request.tty.is_some();
        let fds: Vec<BorrowedFd<'_>> = stdin
            .into_iter()
            .chain([stdout])
            .chain((!tty).then_some(stderr))
            .collect();
        self.call(Op::Exec(request), &fds)?;
        Ok(ExecClient(self))
    }
}

/// A running exec; dropping it hangs up.
pub struct ExecClient(Client);

impl ExecClient {
    /// Its exit code, once it has ended and its output is written.
    pub fn wait(&self) -> Result<i32, String> {
        match self.0.reply()? {
            Reply::Exited(code) => Ok(code),
            r => Err(format!("an unexpected answer: {r:?}")),
        }
    }

    /// Passes signals and terminal sizes on.
    pub fn target(&self) -> io::Result<ExecTarget> {
        self.0.0.try_clone().map(ExecTarget)
    }
}

/// Where a client's own signals go: its exec.
pub struct ExecTarget(UnixStream);

impl ExecTarget {
    fn send(&self, m: &ToExec) {
        if let Ok(bytes) = line(m) {
            let _ = (&self.0).write_all(&bytes);
        }
    }
}

impl SignalTarget for ExecTarget {
    fn interrupt(&self) {
        self.signal(2);
    }

    fn terminate(&self) {
        self.signal(15);
    }

    fn signal(&self, sig: i32) {
        self.send(&ToExec::Signal(sig));
    }

    fn window_size(&self, size: WindowSize) {
        self.send(&ToExec::Resize(size));
    }
}
