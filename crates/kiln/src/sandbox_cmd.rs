//! The commands that act on live runs, and those that start copies of them: `ps`, `exec`,
//! `logs`, `stop`, `snapshot create`, `restore` and `fork` (agent sandbox design §6.3).
//! What a run or a snapshot says is sanitised before printing (T8).

use kiln_run::options::PortSpec;

#[derive(clap::Args, Clone, Debug)]
pub struct ExecArgs {
    /// Relay stdin.
    #[arg(short, long)]
    interactive: bool,
    /// Run the command on a terminal.
    #[arg(short, long)]
    tty: bool,
    /// KEY=VALUE, or KEY to pass kiln's own value (repeatable), over the run's own.
    #[arg(short, long = "env", value_name = "KEY[=VALUE]")]
    env: Vec<String>,
    /// The working directory (default: the run's).
    #[arg(short, long, value_name = "DIR")]
    workdir: Option<String>,
    /// USER[:GROUP], by name or id (default: the run's).
    #[arg(short, long)]
    user: Option<String>,
    /// The run's name or id.
    run: String,
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        required = true,
        value_name = "CMD"
    )]
    cmd: Vec<String>,
}

#[derive(clap::Args, Clone, Debug)]
pub struct RestoreArgs {
    /// Run in the background, as kiln run -d.
    #[arg(short, long)]
    detach: bool,
    /// What other kiln commands call the run, instead of its id.
    #[arg(long)]
    name: Option<String>,
    /// The restored run's network policy, as kiln run's --egress (repeatable). The default
    /// is restricted, whatever the snapshot's was.
    #[arg(long, value_name = "POLICY")]
    egress: Vec<String>,
    /// Publish a guest port on the host, as kiln run's -p (repeatable).
    #[arg(short = 'p', long = "publish", value_name = "[ADDRESS:]HOST:GUEST", value_parser = |s: &str| s.parse::<PortSpec>())]
    publish: Vec<PortSpec>,
    /// Seconds from resuming the VM to the guest answering.
    #[arg(long, default_value_t = 30, value_name = "SECS")]
    boot_timeout: u64,
    /// A directory that kiln snapshot create wrote, or a snapshot in the store.
    #[arg(value_name = "DIR|NAME")]
    snapshot: String,
}

#[derive(clap::Args, Clone, Debug)]
pub struct ForkArgs {
    /// How many copies.
    #[arg(short = 'n', long, default_value_t = 1, value_parser = clap::value_parser!(u16).range(1..=64))]
    count: u16,
    /// The copy's name; with more than one, NAME-1, NAME-2 and so on.
    #[arg(long)]
    name: Option<String>,
    /// Publish a guest port of the copy on the host, as kiln run's -p (repeatable; one copy only).
    #[arg(short = 'p', long = "publish", value_name = "[ADDRESS:]HOST:GUEST")]
    publish: Vec<String>,
    /// The run's name or id.
    run: String,
}

#[cfg(target_os = "linux")]
pub use linux::{create, exec, fork, logs, ps, restore, stop};

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::OsString;
    use std::io::{Read, Write};
    use std::os::fd::AsFd;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use anyhow::{Context, Result, bail};
    use kiln_proto::sanitize::clean_line;
    use kiln_run::console::Tailer;
    use kiln_run::control::{Client, ExecRequest};
    use kiln_run::record::{self, Record};
    use kiln_run::rundir::{self, ScratchDir, ScratchInfo};
    use kiln_run::runs::{self, LiveRun};
    use kiln_run::{ChunkSource, RestoreOptions, Run, install_signals, tty};
    use kiln_snapshot::{LAZY_JSON, LazyIndex, StoreSource};
    use kiln_store::Store;
    use serde_json::json;

    use super::*;
    use crate::detach::{self, OUTPUT, OUTPUT_CAP, Starting};
    use crate::run_cmd::{self, EXIT_ERROR};

    /// How often a run is looked at while waiting for it.
    const POLL: Duration = Duration::from_millis(100);

    fn connect(run: &LiveRun) -> Result<Client> {
        Client::connect(&run.dir).with_context(|| {
            format!(
                "run {} cannot be reached (it is starting, ending, or not one that kiln run started)",
                clean_line(run.name())
            )
        })
    }

    fn said(e: String) -> anyhow::Error {
        anyhow::Error::msg(clean_line(&e))
    }

    fn age(started: Option<u64>) -> String {
        let secs = match (rundir::unix_now(), started) {
            (Some(now), Some(then)) => now.saturating_sub(then),
            _ => return "?".into(),
        };
        match secs {
            0..=119 => format!("{secs}s"),
            120..=7199 => format!("{}m", secs / 60),
            7200..=172_799 => format!("{}h", secs / 3600),
            _ => format!("{}d", secs / 86_400),
        }
    }

    pub fn ps(as_json: bool) -> Result<()> {
        let live = runs::live()?;
        let state = |r: &LiveRun| {
            if r.dir.join(kiln_run::control::SOCKET).exists() {
                "running"
            } else {
                "starting"
            }
        };
        if as_json {
            let v: Vec<_> = live
                .iter()
                .map(|r| {
                    json!({
                        "name": r.info.name,
                        "id": r.info.id,
                        "image": r.info.image,
                        "vmm": r.info.vmm_kind,
                        "started": r.info.started,
                        "state": state(r),
                        "dir": r.dir.display().to_string(),
                    })
                })
                .collect();
            println!("{}", serde_json::to_string_pretty(&v)?);
            return Ok(());
        }
        let rows = live.iter().map(|r| {
            [
                clean_line(r.name()),
                r.info.id.clone(),
                clean_line(&r.info.image),
                r.info.vmm_kind.clone(),
                age(r.info.started),
                state(r).into(),
            ]
        });
        let rows: Vec<[String; 6]> = std::iter::once(["NAME", "ID", "IMAGE", "VMM", "AGE", "STATE"].map(String::from))
            .chain(rows)
            .collect();
        let width = |i: usize| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0);
        let widths: [usize; 6] = std::array::from_fn(width);
        for r in &rows {
            let line: Vec<String> = r.iter().zip(widths).map(|(c, w)| format!("{c:<w$}")).collect();
            println!("{}", line.join("  ").trim_end());
        }
        Ok(())
    }

    /// Runs a command in a run's guest; its exit code.
    pub fn exec(args: &ExecArgs) -> Result<u8> {
        let raw_tty = args.tty && args.interactive;
        if raw_tty && !tty::stdin_is_terminal() {
            bail!("the input device is not a TTY (-t with -i needs a terminal on stdin)");
        }
        let signals = install_signals(args.tty)?;
        let client = connect(&runs::find(&args.run)?)?;
        let env = args
            .env
            .iter()
            .filter_map(|e| match e.split_once('=') {
                Some(_) => Some(e.clone()),
                // As kiln run --env.
                None => std::env::var(e).ok().map(|v| format!("{e}={v}")),
            })
            .collect();
        let request = ExecRequest {
            cmd: args.cmd.clone(),
            env,
            working_dir: args.workdir.clone(),
            user: args.user.clone(),
            tty: args
                .tty
                .then(|| tty::window_size().unwrap_or(kiln_proto::WindowSize { rows: 24, cols: 80 })),
            stdin: args.interactive,
        };
        // A pipe, not kiln's own stdin: the run reads it, and must stop when this command ends.
        let stdin = match args.interactive {
            true => Some(rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)?),
            false => None,
        };
        let (out, err) = (std::io::stdout(), std::io::stderr());
        let running = client
            .exec(
                request,
                stdin.as_ref().map(|(r, _)| r.as_fd()),
                out.as_fd(),
                err.as_fd(),
            )
            .map_err(said)?;
        let raw = if raw_tty { Some(tty::RawMode::enter()?) } else { None };
        signals.attach(running.target()?);
        if let Some((_, write)) = stdin {
            std::thread::spawn(move || {
                let mut to = std::fs::File::from(write);
                let mut from = std::io::stdin().lock();
                let mut buf = [0u8; 16 * 1024];
                // Not `io::copy`: what is typed goes on at once, whatever stdin is.
                while let Ok(n @ 1..) = from.read(&mut buf) {
                    if to.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            });
        }
        let code = running.wait();
        drop(raw);
        Ok(u8::try_from(code.map_err(said)?).unwrap_or(EXIT_ERROR))
    }

    fn alive(run: &LiveRun) -> bool {
        rundir::alive(&run.info.kiln)
    }

    pub fn logs(key: &str, follow: bool) -> Result<()> {
        let run = runs::find(key)?;
        let path = run.dir.join(OUTPUT);
        if !path.exists() {
            bail!(
                "run {} is not in the background: its output goes where it was started",
                clean_line(run.name())
            );
        }
        let mut tailer = Tailer::open(&path, OUTPUT_CAP)?;
        let mut out = std::io::stdout().lock();
        loop {
            // Asked first, so what a run wrote last is not missed.
            let more = follow && alive(&run);
            match tailer.copy_new(&mut out).and_then(|_| out.flush()) {
                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => return Ok(()),
                r => r?,
            }
            if !more {
                return Ok(());
            }
            std::thread::sleep(POLL);
        }
    }

    /// Asks a run to stop and waits until it is gone; kills it `time` seconds later, when given.
    pub fn stop(key: &str, time: Option<u64>) -> Result<()> {
        let run = runs::find(key)?;
        connect(&run)?.stop().map_err(said)?;
        let mut kill_at = time.and_then(|t| Instant::now().checked_add(Duration::from_secs(t)));
        while alive(&run) {
            if kill_at.is_some_and(|t| Instant::now() >= t) {
                kill_at = None;
                // One that just ended is what was asked for.
                if let Ok(c) = Client::connect(&run.dir) {
                    let _ = c.kill();
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        println!("{}", clean_line(run.name()));
        Ok(())
    }

    /// `kiln snapshot create`.
    pub fn create(key: &str, dir: &Path, stop: bool, as_json: bool) -> Result<()> {
        let run = runs::find(key)?;
        // The run writes it, from a directory of its own.
        let dir = std::path::absolute(dir)?;
        let paused = connect(&run)?.snapshot(&dir, stop).map_err(said)?;
        while stop && alive(&run) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let shown = clean_line(&dir.display().to_string());
        if as_json {
            let v = json!({"dir": dir.display().to_string(), "pausedMs": paused.as_millis() as u64, "stopped": stop});
            println!("{}", serde_json::to_string_pretty(&v)?);
        } else {
            println!("{shown}");
            if !stop {
                eprintln!("kiln: the guest stood still for {} ms", paused.as_millis());
            }
        }
        eprintln!("kiln: note: a snapshot holds all of the guest's memory, environment and disk, secrets included");
        Ok(())
    }

    /// What a restore reads: a bundle directory, and where its missing files come from.
    struct Source {
        dir: PathBuf,
        chunks: Option<Arc<dyn ChunkSource>>,
        /// Holds `dir`, when this command wrote it.
        _written: Option<tempfile::TempDir>,
    }

    fn source(store: &Store, snapshot: &str) -> Result<Source> {
        let path = Path::new(snapshot);
        if path.is_dir() {
            let lazy = path.join(LAZY_JSON);
            if !lazy.exists() {
                return Ok(Source {
                    dir: path.into(),
                    chunks: None,
                    _written: None,
                });
            }
            // It does not say which registry it came from.
            let index: LazyIndex = serde_json::from_slice(&std::fs::read(&lazy)?).context("reading lazy.json")?;
            let missing = |f: &kiln_snapshot::LazyFile| f.chunks.iter().flatten().any(|d| !store.has_blob(d));
            if index.files.values().any(missing) {
                bail!(
                    "{} was pulled with --lazy and not all of it is in the store: give the name it was pulled as \
                     instead, and what is missing is fetched",
                    clean_line(snapshot)
                );
            }
            return Ok(Source {
                dir: path.into(),
                chunks: Some(Arc::new(StoreSource::new(store.clone(), None))),
                _written: None,
            });
        }
        let digest = kiln_snapshot::resolve(store, snapshot).with_context(|| {
            format!(
                "{} is neither a directory nor a snapshot in the store",
                clean_line(snapshot)
            )
        })?;
        let loaded = kiln_snapshot::load(store, &digest)?;
        // Only a snapshot that is not all here needs its registry.
        let remote = if loaded.manifest.layers.iter().all(|l| store.has_blob(&l.digest)) {
            None
        } else {
            let (r, client) = crate::registry(snapshot).with_context(|| {
                format!(
                    "{} is not all in the store, and its name is no reference",
                    clean_line(snapshot)
                )
            })?;
            Some((client, r.repository().to_string()))
        };
        let written = tempfile::Builder::new()
            .prefix("restore-")
            .tempdir_in(store.tmp_dir())?;
        let dir = written.path().join("bundle");
        kiln_snapshot::write_lazy(store, &loaded, &dir)?;
        Ok(Source {
            dir,
            chunks: Some(Arc::new(StoreSource::new(store.clone(), remote))),
            _written: Some(written),
        })
    }

    /// Runs a snapshot's guest on, as a new run; its exit code.
    pub fn restore(open_store: impl FnOnce() -> Result<Store>, args: &RestoreArgs) -> Result<u8> {
        let t0 = Instant::now();
        let mut opts = RestoreOptions::new("");
        opts.name = args.name.clone();
        opts.boot_timeout = Duration::from_secs(args.boot_timeout);
        if !(args.egress.is_empty() && args.publish.is_empty()) {
            opts.net = Some(run_cmd::net_options(&args.egress, &args.publish)?);
        }
        if args.detach && !detach::is_child() {
            return detach::again();
        }
        let signals = install_signals(false)?;
        let store = open_store()?;
        let source = source(&store, &args.snapshot)?;
        opts.bundle = source.dir.clone();
        opts.chunks = source.chunks.clone();
        let detached = args.detach.then(detach::Child::new);
        let streams = detached
            .as_ref()
            .map_or_else(run_cmd::own_streams, detach::Child::streams);
        let started = Run::restore(&store, &opts, streams, &mut run_cmd::notice, &|| signals.interrupted());
        drop(source);
        run_cmd::drive(started, signals, detached, || Ok(None), t0)
    }

    /// A directory on the store's filesystem for a fork's bundle, which a later run removes
    /// if this command is killed.
    fn workspace(store: &Store) -> Result<ScratchDir> {
        let me = rundir::identity(std::process::id()).context("cannot read /proc/self/stat")?;
        let info = ScratchInfo {
            version: rundir::RUN_INFO_VERSION,
            id: format!("fork-{}-{}", me.pid, me.start_time),
            boot_id: rundir::boot_id(),
            hostname: rundir::hostname(),
            kiln: me,
            vmm: None,
            keep: false,
        };
        Ok(ScratchDir::create(&rundir::scratch_base(store.root())?, &info)?)
    }

    /// The names of `count` copies; `None` when they go by their ids.
    fn names(name: Option<&str>, count: u16) -> Vec<Option<String>> {
        (1..=count)
            .map(|i| name.map(|n| if count == 1 { n.to_string() } else { format!("{n}-{i}") }))
            .collect()
    }

    /// Starts copies of a live run; prints their names. All of them or none.
    pub fn fork(store: &Store, args: &ForkArgs) -> Result<()> {
        if args.count > 1 && !args.publish.is_empty() {
            bail!("-p publishes a port of one copy; -n {} makes more", args.count);
        }
        let run = runs::find(&args.run)?;
        let names = names(args.name.as_deref(), args.count);
        // Before the snapshot, which takes a while; each copy claims its own for good.
        let live = runs::live()?;
        for n in names.iter().flatten() {
            runs::check_name(n)?;
            if live.iter().any(|r| r.info.name.as_deref() == Some(n)) {
                bail!("the name {n} is taken by a live run");
            }
        }
        let client = connect(&run)?;
        let dir = workspace(store)?;
        let bundle = dir.path.join("bundle");
        client.snapshot(&bundle, false).map_err(said)?;
        let policy = Record::read(&bundle)?.net;

        let starting: Vec<Result<Starting>> = names
            .into_iter()
            .map(|name| {
                let mut a: Vec<OsString> = vec!["--store".into(), store.root().into(), "restore".into(), "-d".into()];
                let mut flag = |f: &str, v: &str| a.extend([f.into(), v.into()]);
                if let Some(n) = &name {
                    flag("--name", n);
                }
                for v in policy.iter().flat_map(record::NetPolicy::values) {
                    flag("--egress", &v);
                }
                for p in &args.publish {
                    flag("--publish", p);
                }
                a.extend(["--".into(), bundle.clone().into()]);
                Starting::spawn(a)
            })
            .collect();
        let copies: Vec<Result<String>> = starting
            .into_iter()
            .map(|s| s?.wait()?.map_err(|_| anyhow::anyhow!("a copy did not start")))
            .collect();
        if copies.iter().any(Result::is_err) {
            for name in copies.iter().flatten() {
                if let Ok(copy) = runs::find(name)
                    && let Ok(c) = Client::connect(&copy.dir)
                {
                    let _ = c.kill();
                }
            }
        }
        // Every copy is up and has the bundle's files open.
        drop(dir);
        for name in copies.into_iter().collect::<Result<Vec<_>>>()? {
            println!("{}", clean_line(&name));
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn copies_are_numbered_when_there_are_several() {
            assert_eq!(names(Some("a"), 1), [Some("a".into())]);
            assert_eq!(names(Some("a"), 2), [Some("a-1".into()), Some("a-2".into())]);
            assert_eq!(names(None, 2), [None, None]);
        }
    }
}
