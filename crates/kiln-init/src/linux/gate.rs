//! Output relays that can let go of the host (agent sandbox design §3): around a snapshot
//! every relay keeps what it has read and not yet sent, closes its connection and waits;
//! afterwards it connects again and goes on where it was.

use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rustix::event::{EventfdFlags, PollFd, PollFlags, eventfd, poll};

use crate::error::{Context, Result};

/// How long a relay tries to reach the host again before it gives up, as it would on a
/// failed write: the process then gets SIGPIPE.
const RECONNECT: Duration = Duration::from_secs(10);
const RETRY: Duration = Duration::from_millis(10);

#[derive(Default)]
struct State {
    shut: bool,
    /// Relays running, and those of them waiting for the gate to open.
    live: usize,
    parked: usize,
}

/// Stops and restarts the relays behind it.
pub struct Gate {
    state: Mutex<State>,
    changed: Condvar,
    /// Readable while the gate is shut: wakes relays out of their polls.
    wake: OwnedFd,
}

impl Gate {
    pub fn new() -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            state: Mutex::default(),
            changed: Condvar::new(),
            wake: eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK).context("eventfd")?,
        }))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Returns once every relay has closed its connection.
    pub fn shut(&self) {
        self.lock().shut = true;
        let _ = rustix::io::write(&self.wake, &1u64.to_ne_bytes());
        let state = self.lock();
        drop(self.changed.wait_while(state, |s| s.parked < s.live));
    }

    pub fn open(&self) {
        let _ = rustix::io::read(&self.wake, &mut [0u8; 8]);
        self.lock().shut = false;
        self.changed.notify_all();
    }

    fn is_shut(&self) -> bool {
        self.lock().shut
    }

    /// Waits for the gate to open. The caller holds no connection.
    fn park(&self) {
        let mut state = self.lock();
        state.parked += 1;
        self.changed.notify_all();
        state = self
            .changed
            .wait_while(state, |s| s.shut)
            .unwrap_or_else(|e| e.into_inner());
        state.parked -= 1;
    }

    fn leave(&self) {
        self.lock().live -= 1;
        self.changed.notify_all();
    }

    /// Waits until `fd` has one of `want` or the gate shuts.
    fn wait(&self, fd: impl AsFd, want: PollFlags) {
        let mut fds = [
            PollFd::from_borrowed_fd(fd.as_fd(), want),
            PollFd::new(&self.wake, PollFlags::IN),
        ];
        let _ = poll(&mut fds, None);
    }
}

/// Copies the pipe `from` to the connection `to` until EOF, or an error on a side, then
/// calls `finish` on the connection. Each time `gate` shuts, the connection is dropped; once
/// it opens, `connect` makes the next one. Connections must not block.
pub fn relay<S>(
    name: &str,
    gate: &Arc<Gate>,
    mut from: File,
    to: S,
    connect: impl Fn() -> io::Result<S> + Send + 'static,
    finish: fn(&S),
) -> Result<JoinHandle<()>>
where
    S: Write + AsFd + Send + 'static,
{
    let gate = gate.clone();
    gate.lock().live += 1;
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let mut to = Some(to);
            let mut buf = vec![0u8; 64 * 1024];
            let (mut at, mut len) = (0, 0);
            let mut lost: Option<Instant> = None;
            loop {
                if gate.is_shut() {
                    drop(to.take());
                    gate.park();
                    lost = None;
                    continue;
                }
                let Some(stream) = &mut to else {
                    match connect() {
                        Ok(s) => to = Some(s),
                        Err(_) if lost.get_or_insert_with(Instant::now).elapsed() < RECONNECT => {
                            std::thread::sleep(RETRY);
                        }
                        Err(_) => break,
                    }
                    continue;
                };
                if at < len {
                    match stream.write(&buf[at..len]) {
                        Ok(0) => break,
                        Ok(n) => at += n,
                        Err(e) if e.kind() == ErrorKind::Interrupted => {}
                        Err(e) if e.kind() == ErrorKind::WouldBlock => gate.wait(&*stream, PollFlags::OUT),
                        // The gate may have shut because the host went away with it.
                        Err(_) if gate.is_shut() => {}
                        Err(_) => break,
                    }
                    continue;
                }
                gate.wait(&from, PollFlags::IN);
                if gate.is_shut() {
                    continue;
                }
                match from.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => (at, len) = (0, n),
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            if let Some(stream) = &to {
                finish(stream);
            }
            drop(to);
            gate.leave();
        })
        .context(format!("spawn the {name} relay"))
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc::{Receiver, channel};

    use super::*;

    /// A relay from the returned pipe end to connections handed out by the receiver.
    fn fixture() -> (Arc<Gate>, File, Receiver<UnixStream>, JoinHandle<()>) {
        let gate = Gate::new().unwrap();
        let (r, w) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).unwrap();
        let (tx, rx) = channel();
        let connect = move || {
            let (ours, theirs) = UnixStream::pair()?;
            ours.set_nonblocking(true)?;
            tx.send(theirs).map_err(io::Error::other)?;
            Ok(ours)
        };
        let first = connect().unwrap();
        let t = relay("test", &gate, File::from(r), first, connect, |s: &UnixStream| {
            let _ = s.shutdown(std::net::Shutdown::Write);
        })
        .unwrap();
        (gate, File::from(w), rx, t)
    }

    fn all(mut s: UnixStream) -> Vec<u8> {
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut out = Vec::new();
        s.read_to_end(&mut out).unwrap();
        out
    }

    #[test]
    fn nothing_is_lost_or_repeated_across_connections() {
        let (gate, mut w, rx, t) = fixture();
        const LINES: u32 = 200_000;
        let writer = std::thread::spawn(move || {
            for n in 0..LINES {
                writeln!(w, "{n}").unwrap();
            }
        });
        let reader = std::thread::spawn(move || {
            let mut out = Vec::new();
            let mut connections = 0;
            while let Ok(s) = rx.recv() {
                connections += 1;
                out.extend(all(s));
            }
            (out, connections)
        });
        for _ in 0..5 {
            std::thread::sleep(Duration::from_millis(2));
            gate.shut();
            gate.open();
        }
        writer.join().unwrap();
        t.join().unwrap();
        let (out, connections) = reader.join().unwrap();
        assert!(connections >= 1);
        let expected: Vec<u8> = (0..LINES).flat_map(|n| format!("{n}\n").into_bytes()).collect();
        assert!(out == expected, "{} bytes, not {}", out.len(), expected.len());
    }

    /// A host that does not read must not keep the relay from parking.
    #[test]
    fn a_relay_blocked_on_a_full_connection_parks_with_what_it_holds() {
        let (gate, mut w, rx, t) = fixture();
        let first = rx.recv().unwrap();
        let data: Vec<u8> = (0..1u32 << 18).flat_map(u32::to_le_bytes).collect();
        let sent = data.clone();
        let writer = std::thread::spawn(move || w.write_all(&sent).unwrap());
        std::thread::sleep(Duration::from_millis(100));
        gate.shut();
        let mut out = all(first);
        assert!(out.len() < data.len());
        gate.open();
        out.extend(all(rx.recv().unwrap()));
        assert!(out == data);
        writer.join().unwrap();
        t.join().unwrap();
        // With no relay left the gate shuts at once.
        gate.shut();
    }
}
