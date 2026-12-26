//! `-d`: a run in the background (agent sandbox design §6.1).
//!
//! kiln starts itself again with the same arguments, in a session of its own. That child
//! owns the run. Its stdout is a pipe on which it says the run's name once the guest's
//! command runs; a failure before that goes to its stderr, which is relayed, and its exit
//! code becomes this one's. From then on what it prints goes to `kiln.log`, and the guest's
//! output to `output.log`, in the run directory.

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use anyhow::{Context, Result};
use kiln_run::console::SharedRing;
use kiln_run::{Run, Streams};

use crate::run_cmd::EXIT_ERROR;

/// Set for the child.
const CHILD: &str = "KILN_DETACHED_CHILD";
/// The guest's output, in the run directory.
pub const OUTPUT: &str = "output.log";
/// The most it holds; the oldest goes first.
pub const OUTPUT_CAP: u64 = 16 << 20;
/// How long a child's last words are waited for, once it has said its run's name or ended.
const LAST_WORDS: Duration = Duration::from_millis(500);

pub fn is_child() -> bool {
    std::env::var_os(CHILD).is_some_and(|v| v == "1")
}

/// Runs this very command line in the background; prints the run's name.
pub fn again() -> Result<u8> {
    let args = std::env::args_os().skip(1).collect();
    Ok(match Starting::spawn(args)?.wait()? {
        Ok(name) => {
            println!("{name}");
            0
        }
        Err(code) => code,
    })
}

/// A run being started in the background.
pub struct Starting {
    child: std::process::Child,
    stdout: std::process::ChildStdout,
    /// Disconnected once the child's stderr has been relayed.
    relayed: Receiver<()>,
}

impl Starting {
    /// Starts `kiln <args>`, which must be a command that takes `-d`.
    pub fn spawn(args: Vec<OsString>) -> Result<Self> {
        let mut child = Command::new(std::env::current_exe().context("finding kiln's own path")?)
            .arg0("kiln")
            .args(args)
            .env(CHILD, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("starting kiln in the background")?;
        let stdout = child.stdout.take().context("the child's stdout")?;
        let mut stderr = child.stderr.take().context("the child's stderr")?;
        let (done, relayed) = channel();
        std::thread::spawn(move || {
            let _done = done;
            let _ = std::io::copy(&mut stderr, &mut std::io::stderr());
        });
        Ok(Self { child, stdout, relayed })
    }

    /// The run's name once its command runs, or the exit code of a run that failed before.
    pub fn wait(mut self) -> Result<std::result::Result<String, u8>> {
        let mut line = String::new();
        // A name is short; nothing else is written there.
        let _ = BufReader::new((&mut self.stdout).take(1024)).read_line(&mut line);
        let named = line.strip_suffix('\n').map(String::from);
        let result = match named {
            Some(name) => Ok(name),
            None => {
                let code = self.child.wait()?.code();
                Err(code
                    .and_then(|c| u8::try_from(c).ok())
                    .filter(|&c| c != 0)
                    .unwrap_or(EXIT_ERROR))
            }
        };
        let _ = self.relayed.recv_timeout(LAST_WORDS);
        Ok(result)
    }
}

/// The child's side.
pub struct Child {
    output: SharedRing,
}

impl Child {
    /// Leaves the terminal and the session of whoever started kiln.
    pub fn new() -> Self {
        let _ = rustix::process::setsid();
        Self {
            output: SharedRing::default(),
        }
    }

    /// The guest's: both into `output.log`.
    pub fn streams(&self) -> Streams {
        Streams {
            stdin: None,
            stdout: Box::new(self.output.clone()),
            stderr: Box::new(self.output.clone()),
        }
    }

    /// Opens the logs, waits for the guest's command to run and says so. A run that fails
    /// before is left for the caller to report, on the stderr it still has.
    pub fn follow(self, run: &mut Run) -> Result<()> {
        self.output
            .open(&run.run_dir().join(OUTPUT), OUTPUT_CAP)
            .with_context(|| format!("creating {OUTPUT}"))?;
        if !run.wait_running() {
            return Ok(());
        }
        let log = std::fs::File::create_new(run.run_dir().join("kiln.log")).context("creating kiln.log")?;
        rustix::stdio::dup2_stderr(&log)?;
        let mut stdout = std::io::stdout().lock();
        if writeln!(stdout, "{}", run.name())
            .and_then(|()| stdout.flush())
            .is_err()
        {
            // Whoever asked for it is gone, and nobody would know of the run.
            eprintln!("kiln: the command that started this run was interrupted");
            run.handle().terminate();
        }
        rustix::stdio::dup2_stdout(&log)?;
        Ok(())
    }
}
