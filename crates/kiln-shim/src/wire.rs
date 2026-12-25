//! The shim's channel to a VM worker (design §7.4): JSON objects, one per line, on a
//! Unix socketpair that is the worker's fd 3. The first line to the worker is its plan;
//! after that, each line is a message of at most [`MAX_LINE`] bytes.

use std::io::{self, BufRead, BufReader, Read, Write};

use kiln_proto::{ContainerStart, ContainerUpdate, ExecStart, Usage, VolumeFile};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// The longest message line.
pub const MAX_LINE: usize = 64 << 10;
/// The longest line to a worker: a container's volumes' files (at most 32 MiB, base64)
/// and what starts it. The worker trusts its shim. Lines from a worker stay at [`MAX_LINE`].
pub const MAX_TO_WORKER: usize = 48 << 20;
/// The worker's end of the channel.
pub const WORKER_FD: i32 = 3;

/// From the shim to a worker, whose VM boots as soon as it is ready.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum ToWorker {
    /// Kill the VM.
    Kill {},
    /// Start a container; its FIFOs came just before, on the fd channel. `files` are its
    /// files volumes' first generations, by the guest's volume id.
    Container {
        start: Box<ContainerStart>,
        files: Vec<(u32, Vec<VolumeFile>)>,
    },
    /// Start an exec; its FIFOs came just before, too. Containers and execs share their ids.
    Exec(Box<ExecStart>),
    ExecSignal {
        id: u32,
        signal: i32,
    },
    ExecResize {
        id: u32,
        rows: u16,
        cols: u16,
    },
    /// Stop relaying stdin: the guest sees EOF.
    ExecCloseStdin {
        id: u32,
    },
    /// A files volume's new generation (kubelet updated it).
    Files {
        volume: u32,
        files: Vec<VolumeFile>,
    },
    /// Change a container's limits. This and what follows are answered by `Reply`.
    Update {
        req: u64,
        update: ContainerUpdate,
    },
    Stats {
        req: u64,
        id: u32,
    },
    /// Have this much of the VM's pluggable memory plugged in.
    Plug {
        req: u64,
        mib: u32,
    },
}

/// From a worker to the shim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum FromWorker {
    /// Preparation is done, and the VM boots.
    Ready {},
    /// The VMM runs. The listener for the guest's shares came just before, on the fd channel.
    Started {},
    /// Preparation or boot failed.
    Failed {
        message: String,
    },
    /// Something for the shim's log.
    Warning {
        message: String,
    },
    ExecStarted {
        id: u32,
    },
    /// The container or exec could not start (its `Start` returns the message).
    ExecFailed {
        id: u32,
        message: String,
    },
    /// Its exit code (`128 + signal`; 137 when its VM ended first).
    ExecExited {
        id: u32,
        code: i32,
        /// A container that the kernel's OOM killer killed in.
        oom: bool,
    },
    Reply {
        req: u64,
        error: Option<String>,
        /// The answer to `Stats` (none: the container is not running).
        usage: Option<Box<Usage>>,
    },
    /// The VM ended. Unless the host killed it, `why` says what is known, for the logs of
    /// the containers that ran.
    Ended {
        why: Vec<String>,
    },
}

/// Writes `m` as one line.
pub fn send<T: Serialize>(w: &mut impl Write, m: &T) -> io::Result<()> {
    let mut line = serde_json::to_vec(m).map_err(io::Error::other)?;
    line.push(b'\n');
    w.write_all(&line)?;
    w.flush()
}

/// Reads lines as messages.
pub struct Lines<R> {
    r: BufReader<R>,
}

impl<R: Read> Lines<R> {
    pub fn new(r: R) -> Self {
        Self { r: BufReader::new(r) }
    }

    /// The next message; `None` at EOF.
    pub fn read<T: DeserializeOwned>(&mut self) -> io::Result<Option<T>> {
        self.read_within(MAX_LINE)
    }

    /// The next message of at most `max` bytes; `None` at EOF.
    pub fn read_within<T: DeserializeOwned>(&mut self, max: usize) -> io::Result<Option<T>> {
        let mut buf = Vec::new();
        let n = (&mut self.r).take(max as u64 + 1).read_until(b'\n', &mut buf)?;
        if n == 0 {
            return Ok(None);
        }
        if buf.pop() != Some(b'\n') {
            let why = if buf.len() >= max {
                "a line over the size limit"
            } else {
                "a partial line before EOF"
            };
            return Err(io::Error::new(io::ErrorKind::InvalidData, why));
        }
        serde_json::from_slice(&buf)
            .map(Some)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_round_trip_and_cap() {
        let to = [
            (ToWorker::Kill {}, r#"{"kill":{}}"#),
            (
                ToWorker::ExecSignal { id: 2, signal: 15 },
                r#"{"execSignal":{"id":2,"signal":15}}"#,
            ),
            (ToWorker::ExecCloseStdin { id: 2 }, r#"{"execCloseStdin":{"id":2}}"#),
            (ToWorker::Plug { req: 1, mib: 128 }, r#"{"plug":{"req":1,"mib":128}}"#),
            (
                ToWorker::Files {
                    volume: 1,
                    files: vec![VolumeFile {
                        path: "a".into(),
                        mode: 0o644,
                        uid: 0,
                        gid: 0,
                        data: b"hi".to_vec(),
                    }],
                },
                r#"{"files":{"volume":1,"files":[{"path":"a","mode":420,"uid":0,"gid":0,"data":"aGk="}]}}"#,
            ),
        ];
        let from = [
            (FromWorker::Ready {}, r#"{"ready":{}}"#),
            (
                FromWorker::Failed { message: "no".into() },
                r#"{"failed":{"message":"no"}}"#,
            ),
            (
                FromWorker::ExecExited {
                    id: 3,
                    code: 137,
                    oom: true,
                },
                r#"{"execExited":{"id":3,"code":137,"oom":true}}"#,
            ),
            (
                FromWorker::Reply {
                    req: 1,
                    error: None,
                    usage: None,
                },
                r#"{"reply":{"req":1,"error":null,"usage":null}}"#,
            ),
            (
                FromWorker::Ended { why: vec!["x".into()] },
                r#"{"ended":{"why":["x"]}}"#,
            ),
        ];
        let mut stream = Vec::new();
        for (m, json) in &to {
            assert_eq!(serde_json::to_string(m).unwrap(), *json);
            send(&mut stream, m).unwrap();
        }
        let mut lines = Lines::new(stream.as_slice());
        for (m, _) in &to {
            assert_eq!(lines.read::<ToWorker>().unwrap().as_ref(), Some(m));
        }
        assert_eq!(lines.read::<ToWorker>().unwrap(), None);
        for (m, json) in &from {
            assert_eq!(serde_json::to_string(m).unwrap(), *json);
        }
        let long = format!("{{\"failed\":{{\"message\":\"{}\"}}}}\n", "x".repeat(70 << 10));
        assert!(Lines::new(long.as_bytes()).read::<FromWorker>().is_err());
        assert!(
            Lines::new(long.as_bytes())
                .read_within::<FromWorker>(MAX_TO_WORKER)
                .unwrap()
                .is_some()
        );
        assert!(
            Lines::new(&b"{\"ready\":{}}"[..]).read::<FromWorker>().is_err(),
            "no newline"
        );
        assert!(Lines::new(&b"{\"what\":1}\n"[..]).read::<FromWorker>().is_err());
    }
}
