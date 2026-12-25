//! Suspend and resume (agent sandbox design §3). For a snapshot the host asks init to close
//! every connection, and init then connects again, in this VM or in one restored from the
//! snapshot. It may be frozen at any point in between and wake up on another host, so
//! nothing here trusts a connection: whatever fails is closed and tried again.

use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::sync::mpsc::Sender;
use std::time::Duration;

use kiln_proto::{
    Config, GuestMessage, HOST_CID, HostMessage, PROTOCOL_VERSION, ProtoError, Reconnect, Resume, port, read_message,
    write_message,
};
use rustix::fs::{Mode, OFlags};
use rustix::net::sockopt::{Timeout, set_socket_timeout};

use super::gate::Gate;
use super::sys::{self, Vsock};
use super::{CONTROL, Event, control, identity};
use crate::error::{Failure, Result};

/// How long one attempt waits for the host to accept, and then to answer.
const CONNECT: Duration = Duration::from_millis(500);
const ANSWER: Duration = Duration::from_secs(5);
/// Between attempts: the host listens again once the snapshot is taken.
const RETRY: Duration = Duration::from_millis(5);

/// Closes every connection for the host's `Suspend`, and returns once the host has resumed
/// this guest. `config.hostname` is then the new one. The control reader has already ended.
pub fn suspend(config: &mut Config, gate: &Gate, events: &Sender<Event>) -> Result<()> {
    gate.shut();
    {
        let mut control = lock();
        // Failures are the host's end, and it learns of them from EOF, as of the rest.
        let _ = write_message(&mut *control, &GuestMessage::Suspended);
        control.shutdown();
    }
    let (stream, reader) = loop {
        match back(config) {
            Ok(up) => break up,
            Err(Stop::Violation(f)) => return Err(f),
            Err(Stop::Retry) => std::thread::sleep(RETRY),
        }
    };
    *lock() = stream;
    control::read(reader, events.clone())?;
    gate.open();
    Ok(())
}

fn lock() -> std::sync::MutexGuard<'static, Vsock> {
    let control = CONTROL.get().expect("the control channel is up");
    control.lock().unwrap_or_else(|e| e.into_inner())
}

enum Stop {
    /// The connection failed: open another.
    Retry,
    /// The host broke the protocol.
    Violation(Failure),
}

impl From<rustix::io::Errno> for Stop {
    fn from(_: rustix::io::Errno) -> Self {
        Stop::Retry
    }
}

/// One attempt: `Reconnect`, `Resume`, and `Running` once it is applied.
fn back(config: &mut Config) -> std::result::Result<(Vsock, Vsock), Stop> {
    let mut stream = Vsock::connect_timeout(HOST_CID, port::CONTROL, CONNECT)?;
    let mut reader = stream.try_clone()?;
    set_socket_timeout(&stream, Timeout::Recv, Some(ANSWER))?;
    let resume = handshake(&mut stream, &mut reader)?;
    set_socket_timeout(&stream, Timeout::Recv, None)?;
    apply(config, &resume);
    write_message(&mut stream, &GuestMessage::Running).map_err(|_| Stop::Retry)?;
    Ok((stream, reader))
}

fn handshake(to: &mut impl Write, from: &mut impl Read) -> std::result::Result<Resume, Stop> {
    let hello = GuestMessage::Reconnect(Reconnect {
        protocol: PROTOCOL_VERSION,
    });
    write_message(to, &hello).map_err(|_| Stop::Retry)?;
    match read_message::<_, HostMessage>(from) {
        Ok(Some(HostMessage::Resume(r))) => Ok(r),
        Ok(Some(other)) => Err(Stop::Violation(Failure::msg(format!(
            "protocol violation: expected Resume, got {other:?}"
        )))),
        Ok(None) | Err(ProtoError::Io(_) | ProtoError::Truncated) => Err(Stop::Retry),
        Err(e) => Err(Stop::Violation(Failure::msg(format!("protocol violation: {e}")))),
    }
}

/// Separates this guest from others of the same snapshot. What fails is reported on the
/// console: the guest is better off running than not.
fn apply(config: &mut Config, r: &Resume) {
    let report = |what: &str, r: io::Result<()>| {
        if let Err(e) = r {
            eprintln!("kiln-init: {what} after a resume: {e}");
        }
    };
    report("mix in the host's entropy", reseed(&r.entropy));
    let now = rustix::time::Timespec {
        tv_sec: r.unix_secs as i64,
        tv_nsec: r.unix_nanos.into(),
    };
    report(
        "set the clock",
        rustix::time::clock_settime(rustix::time::ClockId::Realtime, now).map_err(Into::into),
    );
    if r.hostname != config.hostname {
        report("set the hostname", identity::rename(config, &r.hostname));
        config.hostname.clone_from(&r.hostname);
    }
}

fn reseed(entropy: &[u8]) -> io::Result<()> {
    // The guest's root may hold anything at this path: a FIFO must not block init.
    let flags = OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = rustix::fs::open("/dev/urandom", flags, Mode::empty())?;
    rustix::io::write(&fd, entropy)?;
    sys::reseed_crng(fd.as_fd())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;

    use super::*;

    fn answered(answer: impl FnOnce(UnixStream) + Send + 'static) -> std::result::Result<Resume, Stop> {
        let (mut ours, mut theirs) = UnixStream::pair().unwrap();
        let host = std::thread::spawn(move || {
            assert_eq!(
                read_message::<_, GuestMessage>(&mut theirs).unwrap(),
                Some(GuestMessage::Reconnect(Reconnect {
                    protocol: PROTOCOL_VERSION
                }))
            );
            answer(theirs);
        });
        let mut reader = ours.try_clone().unwrap();
        let r = handshake(&mut ours, &mut reader);
        host.join().unwrap();
        r
    }

    #[test]
    fn a_lost_connection_is_retried_and_a_wrong_answer_is_not() {
        assert!(matches!(answered(drop), Err(Stop::Retry)));
        assert!(matches!(
            answered(|mut s| s.write_all(&[40, 0]).unwrap()),
            Err(Stop::Retry)
        ));
        let wrong = answered(|mut s| write_message(&mut s, &HostMessage::Suspend).unwrap());
        assert!(matches!(wrong, Err(Stop::Violation(f)) if f.message.contains("expected Resume")));
        let resume = Resume {
            hostname: "b".into(),
            unix_secs: 1,
            unix_nanos: 0,
            entropy: vec![1; kiln_proto::ENTROPY_BYTES],
        };
        let sent = resume.clone();
        let got = answered(move |mut s| write_message(&mut s, &HostMessage::Resume(sent)).unwrap());
        assert!(matches!(got, Ok(r) if r == resume));
    }
}
