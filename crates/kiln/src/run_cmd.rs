//! `kiln run` (spec §9.7). On Linux it boots the image through `kiln-run`; elsewhere
//! it explains how to use the Lima VM (spec §10) and exits with 125.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use kiln_run::options::{DEFAULT_CPUS, DEFAULT_MEMORY_MIB, DEFAULT_STOP_TIMEOUT, NetOptions, PortSpec, parse_size};
use kiln_run::{RunOptions, VmmKind};

#[cfg(target_os = "linux")]
use crate::detach;

/// The exit code for errors before the guest runs, as `docker run` uses it.
pub const EXIT_ERROR: u8 = 125;

#[derive(clap::Args, Clone, Debug)]
pub struct RunArgs {
    /// The VMM: firecracker (the default) or cloud-hypervisor.
    #[arg(long, default_value = "firecracker", value_parser = |s: &str| s.parse::<VmmKind>())]
    vmm: VmmKind,
    /// Run in the background: print the run's name once its command runs. kiln ps, logs,
    /// exec and stop take that name.
    #[arg(short, long, conflicts_with_all = ["interactive", "tty"])]
    detach: bool,
    /// What other kiln commands call the run, instead of its id.
    #[arg(long)]
    name: Option<String>,
    #[arg(long, default_value_t = DEFAULT_CPUS)]
    cpus: u8,
    /// Guest memory in MiB.
    #[arg(long, default_value_t = DEFAULT_MEMORY_MIB, value_name = "MiB")]
    memory: u32,
    /// Keep stdin open and relay it to the guest.
    #[arg(short, long)]
    interactive: bool,
    /// Run the command on a terminal (with -i, kiln's terminal goes raw;
    /// Ctrl-] q stops the guest, Ctrl-] k kills it).
    #[arg(short, long)]
    tty: bool,
    /// The scratch disk's size (default 4G, or a persisted disk's size; a multiple
    /// of 4096, at least 64M).
    #[arg(long, value_name = "SIZE", value_parser = parse_size)]
    disk: Option<u64>,
    /// Keep the scratch disk in this file across runs (with a PATH.kiln.json sidecar).
    #[arg(long, value_name = "PATH")]
    persist: Option<PathBuf>,
    /// Recreate the --persist disk.
    #[arg(long)]
    persist_reset: bool,
    /// Reuse the --persist disk although it was used with other layers.
    #[arg(long)]
    persist_force: bool,
    /// Give the guest a network (eth0, egress through the host).
    #[arg(long)]
    net: bool,
    /// With --net: restricted (the default), deny-all, open, or allow=CIDR, IPv4 or IPv6 (repeatable).
    #[arg(long, value_name = "POLICY")]
    egress: Vec<String>,
    /// With --net: publish a guest port on the host, [ADDRESS:]HOST:GUEST[/tcp|udp]
    /// (repeatable). The address defaults to 127.0.0.1; 0.0.0.0 publishes it on
    /// every address.
    #[arg(short = 'p', long = "publish", value_name = "[ADDRESS:]HOST:GUEST", value_parser = |s: &str| s.parse::<PortSpec>())]
    publish: Vec<PortSpec>,
    /// KEY=VALUE, or KEY to pass kiln's own value (repeatable).
    #[arg(short, long = "env", value_name = "KEY[=VALUE]")]
    env: Vec<String>,
    /// Seconds between asking the main process to stop and killing it.
    #[arg(long, default_value_t = DEFAULT_STOP_TIMEOUT, value_name = "SECS")]
    stop_timeout: u32,
    /// Seconds from starting the VM to the command running.
    #[arg(long, default_value_t = 30, value_name = "SECS")]
    boot_timeout: u64,
    /// Boot this kernel instead of the image's pinned one (needs --allow-custom-kernel).
    #[arg(long, value_name = "PATH")]
    kernel: Option<PathBuf>,
    #[arg(long)]
    allow_custom_kernel: bool,
    /// Boot this static kiln-init instead of the pinned one (needs --allow-custom-init).
    #[arg(long, value_name = "PATH")]
    init: Option<PathBuf>,
    #[arg(long)]
    allow_custom_init: bool,
    /// The image: a name or digest in the store.
    image: String,
    /// The command, replacing the image's cmd (its entrypoint stays).
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, value_name = "CMD")]
    cmd: Vec<String>,
}

impl RunArgs {
    pub fn options(&self) -> Result<RunOptions> {
        let net = if self.net {
            Some(net_options(&self.egress, &self.publish)?)
        } else {
            if !self.egress.is_empty() || !self.publish.is_empty() {
                anyhow::bail!("--egress and -p need --net");
            }
            None
        };
        let o = RunOptions {
            image: self.image.clone(),
            name: self.name.clone(),
            vmm: self.vmm,
            cpus: self.cpus,
            memory_mib: self.memory,
            interactive: self.interactive,
            tty: self.tty,
            disk: self.disk,
            persist: self.persist.clone(),
            persist_reset: self.persist_reset,
            persist_force: self.persist_force,
            net,
            env: self.env.clone(),
            cmd: self.cmd.clone(),
            stop_timeout: self.stop_timeout,
            boot_timeout: Duration::from_secs(self.boot_timeout),
            kernel: self.kernel.clone(),
            allow_custom_kernel: self.allow_custom_kernel,
            init: self.init.clone(),
            allow_custom_init: self.allow_custom_init,
        };
        o.check()?;
        Ok(o)
    }
}

/// `--egress` and `-p` as options.
pub fn net_options(egress: &[String], publish: &[PortSpec]) -> Result<NetOptions> {
    let mut n = NetOptions {
        publish: publish.to_vec(),
        ..NetOptions::default()
    };
    let mut policy_set = false;
    for e in egress {
        n.add_egress(e, &mut policy_set).map_err(anyhow::Error::msg)?;
    }
    Ok(n)
}

/// Runs the image; returns the exit code.
#[cfg(target_os = "linux")]
pub fn run(open_store: impl FnOnce() -> Result<kiln_store::Store>, args: &RunArgs) -> Result<u8> {
    use kiln_run::{Run, Streams, install_signals, tty};

    let t0 = std::time::Instant::now();
    let opts = args.options()?;
    if args.detach && !detach::is_child() {
        return detach::again();
    }
    // Before anything slow: an interrupt during setup aborts it cleanly (137).
    let signals = install_signals(opts.tty)?;
    let store = open_store()?;
    let store = &store;
    crate::refuse_snapshot(store, &opts.image, "kiln restore starts it")?;
    let raw_tty = opts.tty && opts.interactive;
    if raw_tty && !tty::stdin_is_terminal() {
        anyhow::bail!("the input device is not a TTY (-t with -i needs a terminal on stdin)");
    }
    let detached = args.detach.then(detach::Child::new);
    let streams = match &detached {
        Some(d) => d.streams(),
        None => Streams {
            stdin: opts
                .interactive
                .then(|| Box::new(std::io::stdin()) as Box<dyn std::io::Read + Send>),
            ..own_streams()
        },
    };
    let started = Run::start(store, &opts, streams, &mut notice, &|| signals.interrupted());
    let raw = || {
        if raw_tty {
            tty::RawMode::enter().map(Some)
        } else {
            Ok(None)
        }
    };
    drive(started, signals, detached, raw, t0)
}

/// kiln's own stdout and stderr, and no stdin.
#[cfg(target_os = "linux")]
pub fn own_streams() -> kiln_run::Streams {
    kiln_run::Streams {
        stdin: None,
        stdout: Box::new(std::io::stdout()),
        stderr: Box::new(std::io::stderr()),
    }
}

/// Prints a run's one-line notice.
#[cfg(target_os = "linux")]
pub fn notice(line: &str) {
    eprintln!("kiln: {}", kiln_proto::sanitize::clean_line(line));
}

/// Takes a run that has started (or failed to) to its end, and reports it; the exit code.
#[cfg(target_os = "linux")]
pub fn drive(
    started: kiln_run::Result<kiln_run::Run>,
    signals: kiln_run::Forwarder,
    detached: Option<detach::Child>,
    raw: impl FnOnce() -> std::io::Result<Option<kiln_run::tty::RawMode>>,
    t0: std::time::Instant,
) -> Result<u8> {
    use kiln_proto::sanitize::clean_line;
    use kiln_run::EXIT_KILLED;

    let mut run = match started {
        Ok(run) => run,
        // A user's kill before the guest ran, as an interrupt before Hello is.
        Err(kiln_run::Error::Interrupted) => {
            eprintln!("kiln: interrupted before the guest started");
            return Ok(u8::try_from(EXIT_KILLED).unwrap_or(EXIT_ERROR));
        }
        Err(e) => return Err(e.into()),
    };
    let booting = t0.elapsed();
    signals.attach(run.handle());
    for name in signals.dropped() {
        eprintln!("kiln: note: {name} arrived before the guest started and was not forwarded to it");
    }
    // A failure from here drops the run, and the session kills its VM.
    let raw = raw()?;
    if let Some(d) = detached {
        d.follow(&mut run)?;
    }
    let report = run.wait();
    drop(raw);
    drop(signals);
    let o = &report.outcome;
    for w in &o.warnings {
        eprintln!("kiln: warning: {}", clean_line(w));
    }
    if let Some(v) = &o.violation {
        eprintln!("kiln: the VM was killed: {}", clean_line(v));
    } else if let Some(f) = &o.init_failed {
        // describe() is sanitised already; cleaned here too so this file is obviously safe.
        eprintln!("kiln: {}", clean_line(&f.describe()));
    } else if o.exited.is_none() && !o.killed {
        eprintln!("kiln: {}", report.no_final_message());
    } else if let Some(line) = o.exited.as_ref().and_then(|e| e.describe_service()) {
        // describe_service() is sanitised already.
        eprintln!("kiln: {}", clean_line(&line));
    }
    if !report.console_tail.is_empty() {
        eprintln!("kiln: the end of the guest's console:");
        // Sanitised by console::tail already; cleaned here too (T8).
        for l in &report.console_tail {
            eprintln!("  | {}", clean_line(l));
        }
    }
    if std::env::var_os("KILN_TIMINGS").is_some_and(|v| v == "1") {
        let ms = |d: Option<Duration>| d.map_or("-".to_string(), |d| d.as_millis().to_string());
        eprintln!(
            "kiln: timings (ms): setup and VMM create {}; VM start to Hello {}, to Running {}, to the VMM's exit {}, \
             to the output's end {}; total {}",
            booting.as_millis(),
            ms(o.hello_after),
            ms(o.running_after),
            ms(o.ended_after),
            o.drained_after.as_millis(),
            t0.elapsed().as_millis()
        );
    }
    if let Some((dir, scratch)) = &report.kept {
        eprintln!("kiln: run directory kept: {}", dir.display());
        eprintln!("kiln: scratch directory kept: {}", scratch.display());
    }
    Ok(u8::try_from(o.exit_code).unwrap_or(EXIT_ERROR))
}

#[cfg(not(target_os = "linux"))]
pub fn run(_open_store: impl FnOnce() -> Result<kiln_store::Store>, args: &RunArgs) -> Result<u8> {
    args.options()?;
    eprintln!("{}", kiln_run::LIMA_INSTRUCTIONS);
    Ok(EXIT_ERROR)
}
