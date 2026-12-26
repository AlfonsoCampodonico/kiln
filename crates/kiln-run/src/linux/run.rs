//! One `kiln run`, start to end (spec §9): resolve, check, prepare the run
//! directory and disks, boot through vmkit, run the session, report.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use kiln_image::artifacts::RegistryFetcher;
use kiln_proto::sanitize::clean_line;
use kiln_proto::{Config, ExitMethod, GUEST_CID};
use kiln_store::Store;
use vmkit::{Backend, Disk, GuestExit, NetSpec, RestoreDisk, RestoreSpec, SnapshotBundle, VmSpec, Vmm, VsockSpec};

use super::console::ConsoleRelay;
use super::control;
use super::restore::RestoreOptions;
use super::session::{Handle, Outcome, Session, SessionOptions, Snapshot, Streams};
use crate::config::{self, Runtime};
use crate::console::{TAIL_LINES, tail};
use crate::error::{Error, Result};
use crate::options::{DEFAULT_DISK, Egress, NetOptions, Protocol, RunOptions, VmmKind};
use crate::persist;
use crate::prepare::{self, InitLayer};
use crate::record::{self, Record};
use crate::rundir::{self, Identity, RUN_INFO_VERSION, RunDir, RunInfo, ScratchDir, ScratchInfo};
use crate::runs;

/// The kernel command line (spec §8.3); vmkit appends the console and its backend's parameters.
pub const CMDLINE: [&str; 7] = [
    "root=/dev/vda",
    "ro",
    "rootfstype=erofs",
    "init=/kiln-init",
    "panic=-1",
    "quiet",
    "loglevel=3",
];

/// How long the guest has to end the VM after its final message (D-3; the
/// scratch disk was synced before `Exited`); longer with `--persist`, whose disk
/// outlives the run.
const END_TIMEOUT: Duration = Duration::from_secs(10);
const END_TIMEOUT_PERSIST: Duration = Duration::from_secs(60);

pub fn backend(kind: VmmKind) -> Backend {
    match kind {
        VmmKind::Firecracker => Backend::Firecracker,
        VmmKind::CloudHypervisor => Backend::CloudHypervisor,
    }
}

pub fn exit_method(vmm: &dyn Vmm) -> ExitMethod {
    match vmm.capabilities().guest_exit {
        GuestExit::Reboot => ExitMethod::Reboot,
        GuestExit::Poweroff => ExitMethod::Poweroff,
    }
}

/// `--net`'s options as vmkit's (spec §9.3).
pub fn net_spec(n: &NetOptions) -> NetSpec {
    use vmkit::net::{Cidr, Egress as E, PortForward, Protocol as P};
    NetSpec {
        egress: match n.egress {
            Egress::Restricted => E::Restricted,
            Egress::DenyAll => E::DenyAll,
            Egress::Open => E::Open,
        },
        allow: n.allow.iter().filter_map(|c| Cidr::new(c.addr, c.prefix)).collect(),
        forwards: n
            .publish
            .iter()
            .map(|p| PortForward {
                protocol: match p.protocol {
                    Protocol::Tcp => P::Tcp,
                    Protocol::Udp => P::Udp,
                },
                address: p.address,
                host: p.host,
                guest: p.guest,
            })
            .collect(),
        // vmkit leaves it off on a host without IPv6 (`vmkit::net::host_has_ipv6`).
        ipv6: true,
        // The host's first resolver.
        dns_host: None,
    }
}

/// The VM: init layer, scratch disk, app layers, and a network when `net` is set (spec §9.1).
#[allow(clippy::too_many_arguments)]
pub fn vm_spec(
    kernel: &Path,
    init_layer: &Path,
    scratch: &Path,
    layers: &[PathBuf],
    cpus: u8,
    memory_mib: u32,
    net: Option<NetSpec>,
    console_log: &Path,
    run_dir: &Path,
) -> VmSpec {
    let mut disks = vec![
        Disk {
            path: init_layer.to_path_buf(),
            read_only: true,
        },
        Disk {
            path: scratch.to_path_buf(),
            read_only: false,
        },
    ];
    disks.extend(layers.iter().map(|p| Disk {
        path: p.clone(),
        read_only: true,
    }));
    VmSpec {
        kernel: kernel.to_path_buf(),
        initramfs: None,
        cmdline: CMDLINE.map(String::from).to_vec(),
        disks,
        vcpus: cpus,
        memory_mib,
        hotplug_memory_mib: 0,
        vsock: Some(VsockSpec { guest_cid: GUEST_CID }),
        net,
        tap: None,
        swap_dir: None,
        console_log: console_log.to_path_buf(),
        run_dir: run_dir.to_path_buf(),
        scratch_dir: None,
    }
}

/// The VMM's identity, from vmkit's PID file, read while a pidfd pins the process.
pub fn vmm_identity(run_dir: &Path) -> Option<Identity> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::process::{Pid, PidfdFlags, pidfd_open};
    let pid: u32 = std::fs::read_to_string(vmkit::sandbox::pid_file(run_dir))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let fd = pidfd_open(Pid::from_raw(i32::try_from(pid).ok()?)?, PidfdFlags::empty()).ok()?;
    let id = rundir::identity(pid)?;
    // Readable means exited: then the start time may belong to another process.
    let zero = Timespec { tv_sec: 0, tv_nsec: 0 };
    let mut fds = [PollFd::new(&fd, PollFlags::IN)];
    (poll(&mut fds, Some(&zero)).ok()? == 0).then_some(id)
}

/// What `restricted` blocks that an `allow=` exception can open whole, by name.
const RESTRICTED: [(&str, &str); 9] = [
    ("everything (0.0.0.0/0)", "0.0.0.0/0"),
    ("the private network 10.0.0.0/8", "10.0.0.0/8"),
    ("the private network 172.16.0.0/12", "172.16.0.0/12"),
    ("the private network 192.168.0.0/16", "192.168.0.0/16"),
    ("the shared (CGNAT) network 100.64.0.0/10", "100.64.0.0/10"),
    ("the link-local network 169.254.0.0/16", "169.254.0.0/16"),
    ("everything (::/0)", "::/0"),
    ("the private (ULA) network fc00::/7", "fc00::/7"),
    ("every IPv4 address, IPv4-mapped (::ffff:0:0/96)", "::ffff:0:0/96"),
];

/// The cloud metadata service most clouds answer on, the same IPv4-mapped (an IPv6
/// exception for it may reach it as IPv4), and AWS's IPv6 address for it.
const METADATA: [std::net::IpAddr; 3] = [
    std::net::IpAddr::V4(std::net::Ipv4Addr::new(169, 254, 169, 254)),
    std::net::IpAddr::V6(std::net::Ipv4Addr::new(169, 254, 169, 254).to_ipv6_mapped()),
    std::net::IpAddr::V6(std::net::Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254)),
];

/// The warnings `--egress` gets before boot: `open`, and `allow=` exceptions that
/// are ignored under it; under `restricted` (or `deny-all`), exceptions that open
/// cloud metadata or a whole range `restricted` exists to block (as `open` does), and those that
/// include the host's outbound address, which the guest can never reach (finding
/// 4.1).
fn egress_warnings(n: &NetSpec, outbound: &[std::net::IpAddr]) -> Vec<String> {
    use vmkit::net::{Cidr, Egress};
    let mut out = Vec::new();
    if n.egress == Egress::Open {
        out.push("warning: --egress open: the guest can reach private networks, the host and cloud metadata".into());
        out.extend(
            n.allow
                .iter()
                .map(|c| format!("warning: --egress allow={c} is ignored: --egress open allows everything")),
        );
        return out;
    }
    for c in &n.allow {
        let covers = |x: &Cidr| c.prefix() <= x.prefix() && c.contains(x.addr());
        let mut opens: Vec<String> = Vec::new();
        opens.extend(
            METADATA
                .iter()
                .filter(|m| c.contains(**m))
                .map(|m| format!("cloud metadata ({m})")),
        );
        opens.extend(
            RESTRICTED
                .iter()
                .filter(|(_, r)| r.parse::<Cidr>().is_ok_and(|x| covers(&x)))
                .map(|(name, _)| name.to_string()),
        );
        if !opens.is_empty() {
            out.push(format!(
                "warning: --egress allow={c} opens {}: the guest can reach it, as with --egress open",
                opens.join(", ")
            ));
        }
        for a in outbound.iter().filter(|a| c.contains(**a)) {
            out.push(format!(
                "warning: --egress allow={c} includes the host's own address {a}, which the guest can never reach"
            ));
        }
    }
    out
}

/// Refuses `allow=` exceptions that cannot work, and warns about wide ones.
fn check_egress(net: Option<&NetSpec>, notice: &mut dyn FnMut(&str)) -> Result<()> {
    let Some(n) = net else { return Ok(()) };
    // pasta gives the VM's namespace the host's outbound addresses, so the guest
    // can never reach them (finding 4.1): an exception for one alone is refused,
    // a wider one that includes one is warned about.
    let outbound: Vec<std::net::IpAddr> = (vmkit::net::outbound_address().map(Into::into).into_iter())
        .chain(
            vmkit::net::host_has_ipv6()
                .then(vmkit::net::outbound_addresses6)
                .into_iter()
                .flatten()
                .map(Into::into),
        )
        .collect();
    n.check_allow(&outbound)
        .map_err(|e| Error::refused(format!("--egress: {e}")))?;
    for w in egress_warnings(n, &outbound) {
        notice(&w);
    }
    Ok(())
}

/// Where a run's directories go, once what dead runs left behind is cleaned up.
struct Place {
    base: PathBuf,
    scratch_base: PathBuf,
    boot_id: String,
    hostname: String,
}

/// A run's directories, recorded in its run.json.
struct Dirs {
    run: RunDir,
    scratch: ScratchDir,
    info: RunInfo,
}

impl Place {
    /// `disk` is the run's `--persist` disk.
    fn clean(store: &Store, disk: Option<&rundir::DiskId>, notice: &mut dyn FnMut(&str)) -> Result<Self> {
        let base = rundir::base_dir()?;
        let (boot_id, hostname) = (rundir::boot_id(), rundir::hostname());
        // Before a --persist disk is opened: a killed VMM that will not die (or could
        // not be killed) and used the same disk may still hold it, and refuses the run.
        let reaped = rundir::kill_orphans(
            &base,
            &boot_id,
            &hostname,
            rundir::alive,
            rundir::kill_identity,
            rundir::ORPHAN_WAIT,
        );
        for line in rundir::reaped_notices(&reaped, disk)? {
            notice(&line);
        }
        let cleanup = rundir::clean_stale(&base, &boot_id, &hostname, rundir::alive);
        if let Some(note) = cleanup.notice(&base) {
            notice(&note);
        }
        // On the store's filesystem, not the run directory's tmpfs (spec §5.3, rev 2.9).
        // Those whose run directories are gone (a reboot or a logout emptied them) are
        // swept by their own identity.
        let scratch_base = rundir::scratch_base(store.root())?;
        let swept = rundir::clean_stale_scratch(
            &scratch_base,
            &boot_id,
            &hostname,
            rundir::alive,
            std::time::SystemTime::now(),
        );
        if let Some(note) = swept.scratch_notice(&scratch_base) {
            notice(&note);
        }
        Ok(Self {
            base,
            scratch_base,
            boot_id,
            hostname,
        })
    }

    /// A new run's directories; `name` must not be a live run's.
    fn create(self, name: Option<&str>, vmm: VmmKind, image: &str, keep: bool) -> Result<Dirs> {
        let mut run = RunDir::create(&self.base)?;
        if keep {
            run.keep();
        }
        let info = RunInfo {
            version: RUN_INFO_VERSION,
            id: run.id.clone(),
            name: name.map(String::from),
            started: rundir::unix_now(),
            kiln: rundir::identity(std::process::id()).ok_or_else(|| Error::refused("cannot read /proc/self/stat"))?,
            vmm: None,
            vmm_kind: vmm.name().into(),
            image: image.into(),
            custom_kernel: None,
            custom_init: None,
            keep,
            scratch_dir: Some(self.scratch_base.join(&run.id).display().to_string()),
            persist: None,
            boot_id: self.boot_id,
            hostname: self.hostname,
        };
        // Recorded before the scratch directory exists, so a stale cleanup always knows of it.
        match name {
            Some(name) => runs::claim(&self.base, name, &info, || run.write_info(&info))?,
            None => run.write_info(&info)?,
        }
        let mut scratch = ScratchDir::create(&self.scratch_base, &ScratchInfo::from(&info))?;
        if keep {
            scratch.keep();
        }
        Ok(Dirs { run, scratch, info })
    }
}

impl Dirs {
    /// Records the VMM that now runs.
    fn record_vmm(&mut self, notice: &mut dyn FnMut(&str)) -> Result<()> {
        self.info.vmm = vmm_identity(&self.run.path);
        if self.info.vmm.is_none() {
            notice(
                "warning: could not read the VMM's identity for run.json; if kiln is killed, its run directory \
                 may be cleaned up while the VMM is still exiting",
            );
        }
        self.run.write_info(&self.info)?;
        self.scratch.write_info(&ScratchInfo::from(&self.info))
    }
}

fn keep_run_dir() -> bool {
    std::env::var_os("KILN_KEEP_RUN_DIR").is_some_and(|v| v == "1")
}

/// The end of a run's state. The scratch directory goes first: while run.json
/// lasts, it records it. When kiln gave up on a VMM that may still run (and use
/// the disks), both directories are left for a later run, whose orphan reaper
/// finds the VMM by its run.json and kills it before anything (a `--persist` disk
/// above all) is reused; the persisted disk's lock is held while this process
/// lives.
fn release(scratch_dir: ScratchDir, run_dir: RunDir, persist: Option<persist::Persisted>, vmm_lost: bool) {
    if vmm_lost {
        scratch_dir.leave();
        run_dir.leave();
        if let Some(p) = persist {
            p.hold();
        }
    } else {
        drop(scratch_dir);
        drop(run_dir);
        drop(persist);
    }
}

/// What a run was made from: what its snapshots record.
struct Origin {
    store: Store,
    /// But for `protocol`, which the guest says when it is suspended.
    record: Record,
    /// An init layer built for this run, not yet in the store.
    built_init: Option<PathBuf>,
}

/// Controls a run from other threads: its session, and snapshots with their record.
#[derive(Clone)]
pub struct RunHandle {
    pub session: Handle,
    origin: Arc<Origin>,
}

impl RunHandle {
    /// A handle of a session that [`Run`] did not start (tests). `built_init` is an init
    /// layer that is not in the store.
    #[doc(hidden)]
    pub fn new(session: Handle, store: Store, record: Record, built_init: Option<PathBuf>) -> Self {
        let origin = Arc::new(Origin {
            store,
            record,
            built_init,
        });
        Self { session, origin }
    }

    /// The guest's config.
    pub fn config(&self) -> &Config {
        &self.origin.record.config
    }

    /// Snapshots the run into `dest` (created 0700; or an empty directory), with its
    /// `kiln.json`, so that [`Run::restore`] can start it again. See [`Handle::snapshot`].
    pub fn snapshot(&self, dest: &Path, stop: bool) -> std::result::Result<Snapshot, String> {
        let shown = clean_line(&dest.display().to_string());
        let made = match record::make_dir(dest) {
            Ok(made) => made,
            Err(e) => return Err(format!("{shown}: {e}")),
        };
        let taken = self.snapshot_into(dest, stop);
        if taken.is_err() && made {
            // This call's own directory, holding part of a snapshot at most.
            let _ = std::fs::remove_dir_all(dest);
        }
        taken
    }

    fn snapshot_into(&self, dest: &Path, stop: bool) -> std::result::Result<Snapshot, String> {
        // First: once the source is stopped there is no second try.
        if let Some(path) = &self.origin.built_init {
            let put = || -> Result<()> {
                self.origin.store.put_bytes(&std::fs::read(path)?)?;
                Ok(())
            };
            put().map_err(|e| format!("adding the init layer to the store: {e}"))?;
        }
        let snapshot = self.session.snapshot(dest, stop)?;
        let record = Record {
            protocol: snapshot.protocol,
            ..self.origin.record.clone()
        };
        record
            .write(dest)
            .map_err(|e| format!("writing {}: {e}", record::FILE))?;
        Ok(snapshot)
    }
}

/// A run in progress.
pub struct Run {
    session: Session,
    console: ConsoleRelay,
    /// Dropped before the directories: it listens in `run_dir`.
    control: Option<control::Server>,
    handle: RunHandle,
    name: String,
    /// Dropped before `run_dir`, whose run.json records it. With `--persist` it holds no
    /// disk, only what snapshots write.
    scratch_dir: ScratchDir,
    run_dir: RunDir,
    /// The `--persist` disk, locked until the VMM is gone; its sidecar is written
    /// once the guest is running.
    persist: Option<persist::Persisted>,
    /// `KILN_KEEP_RUN_DIR=1` at the start.
    keep: bool,
    /// For the message when the VM ends without the guest's final message.
    vmm: VmmKind,
    memory_mib: u32,
    /// The VMM runs in a cgroup with a memory limit.
    limited: bool,
}

/// How a run ended, for the CLI.
#[derive(Debug)]
pub struct Report {
    pub outcome: Outcome,
    /// The sanitised end of the console when the run failed (T8).
    pub console_tail: Vec<String>,
    /// The run directory and the scratch directory, when kept (`KILN_KEEP_RUN_DIR=1`).
    pub kept: Option<(PathBuf, PathBuf)>,
    /// The VMM's own logs, in the run directory.
    pub vmm_logs: Vec<PathBuf>,
    /// Guest memory, and whether the VMM's memory was limited to it plus 256 MiB.
    pub memory_mib: u32,
    pub limited: bool,
}

impl Report {
    /// What to say when the VM ended without the guest's final message (no
    /// `Exited` or `InitFailed`): vmkit's end reason cannot tell why (a VMM killed
    /// for its memory use looks `Exited`), so the likely causes are named, with
    /// where to look.
    pub fn no_final_message(&self) -> String {
        let names = |full: bool| {
            self.vmm_logs
                .iter()
                .map(|p| {
                    if full {
                        p.display().to_string()
                    } else {
                        p.file_name().unwrap_or_default().to_string_lossy().into_owned()
                    }
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        let memory = if self.limited {
            format!(
                "the VMM ran out of memory (it may use --memory plus 256 MiB, {} MiB here; the kernel log shows an \
                 out-of-memory kill)",
                u64::from(self.memory_mib) + 256
            )
        } else {
            "the host ran out of memory (the kernel log shows an out-of-memory kill)".to_string()
        };
        let logs = if self.kept.is_some() {
            format!("the VMM's log is in {}", names(true))
        } else {
            format!(
                "KILN_KEEP_RUN_DIR=1 keeps the run directory, with the VMM's log ({}) and console.log",
                names(false)
            )
        };
        format!(
            "the VM ended without reporting the command's exit (the VMM: {:?}). Likely causes: the VMM failed, or {memory}; \
             {logs}",
            self.outcome.end.reason
        )
    }
}

/// The VMM's own log files in a run directory (vmkit writes them there).
pub fn vmm_logs(kind: VmmKind, run_dir: &Path) -> Vec<PathBuf> {
    match kind {
        VmmKind::Firecracker => vec![run_dir.join("sock/firecracker.log"), run_dir.join("firecracker.stderr")],
        VmmKind::CloudHypervisor => vec![run_dir.join("cloud-hypervisor.log")],
    }
}

impl Run {
    /// Resolves, checks and boots. `notice` gets one-line warnings and notes, before
    /// boot. When `interrupted` turns true during setup (the user's SIGINT or
    /// SIGTERM), setup stops with [`Error::Interrupted`], removing what it made.
    pub fn start(
        store: &Store,
        opts: &RunOptions,
        streams: Streams,
        notice: &mut dyn FnMut(&str),
        interrupted: &dyn Fn() -> bool,
    ) -> Result<Self> {
        let check = || if interrupted() { Err(Error::Interrupted) } else { Ok(()) };
        opts.check()?;
        let net = opts.net.as_ref().map(net_spec);
        check_egress(net.as_ref(), notice)?;
        // The Lima VM's dev loop (spec §10): the macOS store's latest convert of the
        // image, resolved by the tag the import set.
        let mut imported = None;
        if let Some(from) = std::env::var_os("KILN_IMPORT_FROM").filter(|v| !v.is_empty()) {
            match prepare::import_from(store, Path::new(&from), &opts.image) {
                Ok(Some(i)) => {
                    if let Some(note) = &i.note {
                        notice(note);
                    }
                    imported = Some(RunOptions {
                        image: i.image,
                        ..opts.clone()
                    });
                }
                Ok(None) => {}
                Err(e) => notice(&format!("warning: importing from KILN_IMPORT_FROM: {e}")),
            }
        }
        check()?;
        // Held until the VMM has every blob open (spec §5.2).
        let lock = store.lock_shared()?;
        let prepared = prepare::prepare(
            store,
            imported.as_ref().unwrap_or(opts),
            prepare::host_arch(),
            &prepare::CompiledPins,
            &RegistryFetcher::from_env(),
        )?;
        check()?;
        for w in &prepared.warnings {
            notice(&format!("warning: {w}"));
        }
        let vmm = backend(opts.vmm).discover()?;
        let caps = vmm.capabilities();
        config::check_devices(
            prepared.layers.len(),
            net.is_some(),
            caps.available_devices(),
            vmm.name(),
        )?;
        let limited = vmkit::cgroups_available();
        if !limited {
            notice("warning: no systemd user session for a cgroup: the VM's memory and CPU use are not limited");
        }

        let disk = opts.persist.as_deref().and_then(rundir::DiskId::of);
        let place = Place::clean(store, disk.as_ref(), notice)?;
        let keep = keep_run_dir();
        let mut dirs = place.create(opts.name.as_deref(), opts.vmm, &opts.image, keep)?;
        dirs.info.custom_kernel = prepared.custom_kernel.as_ref().map(|p| p.display().to_string());
        dirs.info.custom_init = prepared.custom_init.as_ref().map(|p| p.display().to_string());

        // The pinned kiln-init's layer is a blob in the store, opened by the VMM while
        // the lock is held; one built from --init goes in the run directory.
        let (init_layer, built_init) = match &prepared.init {
            InitLayer::Stored(path) => (path.clone(), None),
            InitLayer::Built(bytes) => {
                let path = dirs.run.path.join("init.erofs");
                std::fs::write(&path, bytes)?;
                (path.clone(), Some(path))
            }
        };
        let (scratch, scratch_bytes, persist_file) = match &opts.persist {
            Some(path) => {
                // Locked first, then decided on and applied under the lock.
                let (disk, lines) = persist::open(
                    path,
                    &prepared.manifest,
                    &prepared.layers,
                    opts.disk,
                    opts.persist_reset,
                    opts.persist_force,
                )?;
                for line in lines {
                    notice(&line);
                }
                let size = disk.file().metadata()?.len();
                // Recorded with the VMM's identity below: a later run's reaper tells
                // whether a VMM that will not die holds this disk.
                dirs.info.persist = rundir::DiskId::of(path);
                (std::fs::canonicalize(path)?, size, Some(disk))
            }
            None => {
                let path = dirs.scratch.path.join("scratch.img");
                let size = opts.disk.unwrap_or(DEFAULT_DISK);
                kiln_image::scratch::create_scratch(&path, size)?;
                (path, size, None)
            }
        };
        let window = if opts.tty { super::tty::window_size() } else { None };
        let config = config::build(
            &prepared.process,
            &prepared.services,
            opts,
            &Runtime {
                hostname: config::hostname(&dirs.run.id),
                layers: prepared.layers.len() as u32,
                scratch_bytes,
                exit_method: exit_method(vmm.as_ref()),
                window,
                host_env: config::host_env(std::env::vars_os()),
                ipv6: vmkit::net::host_has_ipv6(),
            },
        )?;
        check()?;
        let console = ConsoleRelay::start(&dirs.run.path)?;
        let mut spec = vm_spec(
            &prepared.kernel,
            &init_layer,
            &scratch,
            &prepared.layer_paths,
            opts.cpus,
            opts.memory_mib,
            net,
            &console.fifo,
            &dirs.run.path,
        );
        // Where a snapshot's memory goes: never the run directory's tmpfs.
        spec.scratch_dir = Some(dirs.scratch.path.clone());
        let vm = vmm.create(&spec)?;
        dirs.record_vmm(notice)?;
        drop(lock);
        // Dropping the VM kills it; the run's directories go with `dirs`.
        check()?;
        let origin = Origin {
            store: store.clone(),
            record: Record {
                version: record::VERSION,
                protocol: 0,
                image: clean_line(&opts.image),
                manifest: prepared.manifest.to_string(),
                arch: prepared.arch.clone(),
                init: prepared.init_digest.to_string(),
                layers: prepared.layers.iter().map(ToString::to_string).collect(),
                config: config.clone(),
                net: opts.net.as_ref().map(record::NetPolicy::of),
            },
            built_init,
        };
        let session = Session::start(
            vm,
            config,
            streams,
            SessionOptions {
                boot_timeout: opts.boot_timeout,
                stop_timeout: opts.stop_timeout,
                end_timeout: if opts.persist.is_some() {
                    END_TIMEOUT_PERSIST
                } else {
                    END_TIMEOUT
                },
                escape_keys: opts.tty && opts.interactive,
                exec: true,
                ..SessionOptions::default()
            },
        )?;
        Ok(Self::assemble(
            session,
            console,
            dirs,
            persist_file,
            origin,
            opts.vmm,
            opts.memory_mib,
            limited,
            notice,
        ))
    }

    /// Restores a snapshot that [`RunHandle::snapshot`] took, as a new run: as [`Run::start`],
    /// with everything but the network's policy taken from the bundle.
    pub fn restore(
        store: &Store,
        opts: &RestoreOptions,
        streams: Streams,
        notice: &mut dyn FnMut(&str),
        interrupted: &dyn Fn() -> bool,
    ) -> Result<Self> {
        let check = || if interrupted() { Err(Error::Interrupted) } else { Ok(()) };
        opts.check()?;
        let bundle = SnapshotBundle {
            dir: std::path::absolute(&opts.bundle)?,
        };
        let vm_info = bundle.info()?;
        let mut record = Record::read(&bundle.dir)?;
        if record.arch != prepare::host_arch() {
            return Err(Error::refused(format!(
                "the snapshot is of a {} guest, and this host is {}",
                clean_line(&record.arch),
                prepare::host_arch()
            )));
        }
        let kind: VmmKind = vm_info
            .vmm
            .name
            .parse()
            .map_err(|e: String| Error::refused(format!("the snapshot's VMM: {}", clean_line(&e))))?;
        if vm_info.net != record.config.network.is_some() {
            return Err(Error::refused(
                "the bundle and its kiln.json disagree about the network",
            ));
        }
        let net = match (&opts.net, vm_info.net) {
            (Some(n), true) => Some(n.clone()),
            (None, true) => Some(NetOptions::default()),
            (Some(_), false) => {
                return Err(Error::refused(
                    "the snapshot was taken without --net, so a restore cannot add a network (--egress, -p)",
                ));
            }
            (None, false) => None,
        };
        let spec = net.as_ref().map(net_spec);
        check_egress(spec.as_ref(), notice)?;
        if let (Some(ours), Some(theirs)) = (&net, &record.net) {
            let ours = record::NetPolicy::of(ours);
            if ours != *theirs {
                notice(&format!(
                    "note: the snapshot was taken with --egress {}; this restore uses {}",
                    clean_line(&theirs.describe()),
                    ours.describe()
                ));
            }
        }
        check()?;
        // Held until the VMM has every blob open (spec §5.2).
        let lock = store.lock_shared()?;
        let (init, layers) = record.blobs(store, &prepare::CompiledPins, &RegistryFetcher::from_env())?;
        let vmm = backend(kind).discover()?;
        let limited = vmkit::cgroups_available();
        if !limited {
            notice("warning: no systemd user session for a cgroup: the VM's memory and CPU use are not limited");
        }
        let place = Place::clean(store, None, notice)?;
        let mut dirs = place.create(opts.name.as_deref(), kind, &record.image, keep_run_dir())?;
        record.config.hostname = config::hostname(&dirs.run.id);
        record.config.validate()?;
        let console = ConsoleRelay::start(&dirs.run.path)?;
        let mut disks = vec![RestoreDisk::Host(init), RestoreDisk::Captured];
        disks.extend(layers.into_iter().map(RestoreDisk::Host));
        check()?;
        let vm = vmm.restore(
            &bundle,
            &RestoreSpec {
                disks,
                console_log: console.fifo.clone(),
                run_dir: dirs.run.path.clone(),
                net: spec,
                chunks: opts.chunks.clone(),
                scratch_dir: Some(dirs.scratch.path.clone()),
            },
        )?;
        dirs.record_vmm(notice)?;
        drop(lock);
        check()?;
        record.net = net.as_ref().map(record::NetPolicy::of);
        let session = Session::start(
            vm,
            record.config.clone(),
            streams,
            SessionOptions {
                boot_timeout: opts.boot_timeout,
                stop_timeout: record.config.shutdown_grace_secs,
                end_timeout: END_TIMEOUT,
                exec: true,
                restored: Some(record.protocol),
                ..SessionOptions::default()
            },
        )?;
        let origin = Origin {
            store: store.clone(),
            record,
            built_init: None,
        };
        Ok(Self::assemble(
            session,
            console,
            dirs,
            None,
            origin,
            kind,
            vm_info.memory_mib,
            limited,
            notice,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn assemble(
        session: Session,
        console: ConsoleRelay,
        dirs: Dirs,
        persist: Option<persist::Persisted>,
        origin: Origin,
        vmm: VmmKind,
        memory_mib: u32,
        limited: bool,
        notice: &mut dyn FnMut(&str),
    ) -> Self {
        let handle = RunHandle {
            session: session.handle(),
            origin: Arc::new(origin),
        };
        let control = match control::Server::start(&dirs.run.path, handle.clone()) {
            Ok(s) => Some(s),
            Err(e) => {
                notice(&format!(
                    "warning: no control socket ({e}): kiln exec, snapshot and stop cannot reach this run"
                ));
                None
            }
        };
        Run {
            session,
            console,
            keep: dirs.info.keep,
            name: dirs.info.name.clone().unwrap_or_else(|| dirs.run.id.clone()),
            scratch_dir: dirs.scratch,
            run_dir: dirs.run,
            persist,
            control,
            handle,
            vmm,
            memory_mib,
            limited,
        }
    }

    /// Its name, or its id when it has none.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Waits until the guest's main process runs; false when the run failed before.
    pub fn wait_running(&mut self) -> bool {
        self.session.wait_running()
    }

    /// Controls the run from other threads, snapshots included.
    pub fn run_handle(&self) -> RunHandle {
        self.handle.clone()
    }

    pub fn handle(&self) -> Handle {
        self.session.handle()
    }

    pub fn run_dir(&self) -> &Path {
        &self.run_dir.path
    }

    /// Runs to the end; the run's directories are removed unless kept.
    pub fn wait(self) -> Report {
        let Run {
            session,
            console,
            scratch_dir,
            run_dir,
            persist,
            keep,
            control,
            handle: _,
            name: _,
            vmm,
            memory_mib,
            limited,
        } = self;
        let mut session = session;
        // The sidecar names the image once the guest runs it: a run that fails to
        // boot leaves the old sidecar (or none, for a disk it created).
        let mut unrecorded = None;
        if let Some(p) = &persist
            && session.wait_running()
            && let Err(e) = p.record()
        {
            unrecorded = Some(format!(
                "could not record the image in {}: {e}; the next run may refuse the disk",
                persist::sidecar_path(p.path()).display()
            ));
        }
        let mut outcome = session.finish();
        // Its execs have ended with the VM; their clients are told before the socket goes.
        drop(control);
        outcome.warnings.extend(unrecorded);
        let log = console.log.clone();
        console.finish(Duration::from_secs(2));
        let failed = outcome.violation.is_some()
            || outcome.init_failed.is_some()
            || (outcome.exited.is_none() && !outcome.killed);
        let console_tail = if failed { tail(&log, TAIL_LINES) } else { Vec::new() };
        let kept = keep.then(|| (run_dir.path.clone(), scratch_dir.path.clone()));
        let vmm_logs = vmm_logs(vmm, &run_dir.path);
        release(scratch_dir, run_dir, persist, outcome.vmm_lost);
        Report {
            outcome,
            console_tail,
            kept,
            vmm_logs,
            memory_mib,
            limited,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vmkit::{EndReason, VmEnd};

    fn report(kept: bool, limited: bool) -> Report {
        let dir = Path::new("/run/user/1/kiln/abc");
        Report {
            outcome: Outcome {
                exit_code: 125,
                exited: None,
                init_failed: None,
                stages: vec![3, 4, 5, 6, 7],
                hello: true,
                running: true,
                violation: None,
                killed: false,
                end: VmEnd {
                    reason: EndReason::Exited,
                    code: Some(0),
                    signal: None,
                },
                warnings: Vec::new(),
                hello_after: None,
                running_after: None,
                ended_after: None,
                drained_after: Duration::ZERO,
                vmm_lost: false,
            },
            console_tail: Vec::new(),
            kept: kept.then(|| (dir.to_path_buf(), PathBuf::from("/s/scratch/abc"))),
            vmm_logs: vmm_logs(VmmKind::Firecracker, dir),
            memory_mib: 512,
            limited,
        }
    }

    /// kiln's copy of vmkit's fixed addressing (the platform-independent config
    /// builds the guest's `Config` from it) matches vmkit's.
    #[test]
    fn the_guest_addressing_is_vmkits() {
        assert_eq!(config::GUEST, vmkit::net::GUEST);
        assert_eq!(config::GATEWAY, vmkit::net::GATEWAY);
        assert_eq!(config::PREFIX, vmkit::net::PREFIX);
        assert_eq!(config::GUEST6, vmkit::net::GUEST6);
        assert_eq!(config::GATEWAY6, vmkit::net::GATEWAY6);
        assert_eq!(config::PREFIX6, vmkit::net::PREFIX6);
        // `--net` asks vmkit for IPv6 too.
        assert!(net_spec(&NetOptions::default()).ipv6);
    }

    #[test]
    fn net_options_map_onto_vmkit() {
        use std::net::Ipv4Addr;
        let mut n = NetOptions::default();
        let mut set = false;
        n.add_egress("deny-all", &mut set).unwrap();
        n.add_egress("allow=10.1.2.3/16", &mut set).unwrap();
        n.add_egress("allow=192.0.2.7", &mut set).unwrap();
        n.publish = vec!["8080:80".parse().unwrap(), "0.0.0.0:5353:53/udp".parse().unwrap()];
        let spec = net_spec(&n);
        assert_eq!(spec.egress, vmkit::net::Egress::DenyAll);
        assert_eq!(spec.allow[0].to_string(), "10.1.0.0/16");
        let f = &spec.forwards;
        assert_eq!(
            (f[0].address, f[0].host, f[0].guest, f[0].protocol),
            (Ipv4Addr::LOCALHOST, 8080, 80, vmkit::net::Protocol::Tcp)
        );
        assert_eq!(
            (f[1].address, f[1].protocol),
            (Ipv4Addr::UNSPECIFIED, vmkit::net::Protocol::Udp)
        );
        // An exception that is only the host's outbound address is refused before boot;
        // one that includes it still reaches its other addresses.
        assert!(spec.check_allow(&[Ipv4Addr::new(192, 0, 2, 7).into()]).is_err());
        assert!(spec.check_allow(&[Ipv4Addr::new(10, 1, 9, 9).into()]).is_ok());
        // IPv6 exceptions reach vmkit as IPv6 networks.
        n.add_egress("allow=2001:db8::/32", &mut set).unwrap();
        assert_eq!(net_spec(&n).allow[2].to_string(), "2001:db8::/32");
    }

    /// A VMM kiln gave up on keeps its run directory (and run.json, which names
    /// it) for the next run's reaper; otherwise the directories go.
    #[test]
    fn a_lost_vmm_leaves_its_run_directory_for_the_reaper() {
        let base = tempfile::tempdir().unwrap();
        let scratch_base = tempfile::tempdir().unwrap();
        let me = rundir::identity(std::process::id()).unwrap();
        let gone = Identity {
            start_time: me.start_time + 1,
            ..me
        };
        let mut child = std::process::Command::new("sleep").arg("60").spawn().unwrap();
        let vmm = rundir::identity(child.id()).unwrap();
        let (boot, host) = (rundir::boot_id(), rundir::hostname());
        let make = || {
            let d = RunDir::create(base.path()).unwrap();
            let info = RunInfo {
                version: RUN_INFO_VERSION,
                id: d.id.clone(),
                name: None,
                started: None,
                boot_id: boot.clone(),
                hostname: host.clone(),
                kiln: gone,
                vmm: Some(vmm),
                vmm_kind: "firecracker".into(),
                image: "img".into(),
                custom_kernel: None,
                custom_init: None,
                keep: false,
                scratch_dir: None,
                persist: None,
            };
            d.write_info(&info).unwrap();
            (
                ScratchDir::create(scratch_base.path(), &ScratchInfo::from(&info)).unwrap(),
                d,
            )
        };
        let (scratch, ended) = make();
        let paths = [ended.path.clone(), scratch.path.clone()];
        release(scratch, ended, None, false);
        assert!(paths.iter().all(|p| !p.exists()));
        let (scratch, lost) = make();
        let (id, path) = (lost.id.clone(), lost.path.clone());
        let kept = scratch.path.clone();
        release(scratch, lost, None, true);
        assert!(path.join("run.json").exists() && kept.exists());
        // The next run's reaper finds the VMM and kills it; then the sweep collects
        // the directory.
        assert_eq!(
            rundir::kill_orphans(
                base.path(),
                &boot,
                &host,
                rundir::alive,
                rundir::kill_identity,
                rundir::ORPHAN_WAIT
            )
            .into_iter()
            .map(|r| (r.run, r.gone))
            .collect::<Vec<_>>(),
            [(id, true)]
        );
        child.wait().unwrap();
        rundir::clean_stale(base.path(), &boot, &host, rundir::alive);
        assert!(!path.exists());
    }

    #[test]
    fn egress_warnings_name_what_an_exception_opens() {
        use std::net::Ipv4Addr;
        let warnings = |egress: &str, allow: &[&str], outbound: &[std::net::IpAddr]| {
            let mut n = NetOptions::default();
            let mut set = false;
            n.add_egress(egress, &mut set).unwrap();
            for a in allow {
                n.add_egress(&format!("allow={a}"), &mut set).unwrap();
            }
            egress_warnings(&net_spec(&n), outbound)
        };
        // Narrow exceptions under restricted: nothing to say.
        assert!(warnings("restricted", &["10.1.0.0/16", "203.0.113.7"], &[]).is_empty());
        // Whole ranges restricted blocks, and cloud metadata, are named.
        let w = warnings("restricted", &["0.0.0.0/0"], &[]);
        assert!(
            w.len() == 1 && w[0].contains("everything (0.0.0.0/0)") && w[0].contains("cloud metadata"),
            "{w:?}"
        );
        assert!(w[0].contains("as with --egress open"), "{w:?}");
        for (a, want) in [
            ("10.0.0.0/8", "10.0.0.0/8"),
            ("172.16.0.0/12", "172.16.0.0/12"),
            ("192.168.0.0/16", "192.168.0.0/16"),
            ("100.64.0.0/10", "CGNAT"),
            ("169.254.0.0/16", "169.254.0.0/16"),
            ("169.254.169.254", "cloud metadata (169.254.169.254)"),
        ] {
            let w = warnings("restricted", &[a], &[]);
            assert!(w.len() == 1 && w[0].contains(want), "{a}: {w:?}");
        }
        // The same under deny-all; under open the exceptions are ignored.
        let w = warnings("deny-all", &["10.0.0.0/8"], &[]);
        assert!(w.len() == 1 && w[0].contains("10.0.0.0/8"), "{w:?}");
        let w = warnings("open", &["10.0.0.0/8"], &[]);
        assert!(
            w.len() == 2 && w[0].starts_with("warning: --egress open:") && w[1].contains("is ignored"),
            "{w:?}"
        );
        // An exception wider than the host's outbound address: its other addresses work.
        let w = warnings("restricted", &["192.0.2.0/24"], &[Ipv4Addr::new(192, 0, 2, 7).into()]);
        assert!(
            w.len() == 1 && w[0].contains("includes the host's own address 192.0.2.7"),
            "{w:?}"
        );
        // IPv6: the ranges restricted blocks, cloud metadata, and the host's outbound address.
        let w = warnings("restricted", &["::/0"], &[]);
        assert!(
            w.len() == 1
                && w[0].contains("everything (::/0)")
                && w[0].contains("cloud metadata (fd00:ec2::254)")
                && w[0].contains("fc00::/7")
                && !w[0].contains("fe80::/10")
                && !w[0].contains("10.0.0.0/8"),
            "{w:?}"
        );
        for (a, want) in [
            ("fd00::/8", "cloud metadata (fd00:ec2::254)"),
            ("::ffff:0:0/96", "every IPv4 address, IPv4-mapped (::ffff:0:0/96)"),
            ("::ffff:169.254.169.254", "cloud metadata (::ffff:169.254.169.254)"),
        ] {
            let w = warnings("restricted", &[a], &[]);
            assert!(w.len() == 1 && w[0].contains(want), "{a}: {w:?}");
        }
        assert!(warnings("restricted", &["2001:db8::/32"], &[]).is_empty());
        // Link-local destinations never leave the tap's link, whatever the policy.
        assert!(warnings("restricted", &["fe80::/10"], &[]).is_empty());
        let outbound6: std::net::IpAddr = "2001:db8:5::15".parse().unwrap();
        let w = warnings("restricted", &["2001:db8::/32"], &[outbound6]);
        assert!(
            w.len() == 1 && w[0].contains("includes the host's own address 2001:db8:5::15"),
            "{w:?}"
        );
    }

    /// The VM ended without the guest's final message: the likely causes, and
    /// where to look (the run directory goes with the run unless kept).
    #[test]
    fn a_vm_ending_without_a_final_message_names_the_likely_causes() {
        assert_eq!(
            report(false, true).no_final_message(),
            "the VM ended without reporting the command's exit (the VMM: Exited). Likely causes: the VMM failed, \
             or the VMM ran out of memory (it may use --memory plus 256 MiB, 768 MiB here; the kernel log shows an \
             out-of-memory kill); KILN_KEEP_RUN_DIR=1 keeps the run directory, with the VMM's log (firecracker.log, \
             firecracker.stderr) and console.log"
        );
        let kept = report(true, false).no_final_message();
        assert!(kept.contains("the host ran out of memory"), "{kept}");
        assert!(
            kept.ends_with(
                "the VMM's log is in /run/user/1/kiln/abc/sock/firecracker.log, \
                 /run/user/1/kiln/abc/firecracker.stderr"
            ),
            "{kept}"
        );
    }
}
