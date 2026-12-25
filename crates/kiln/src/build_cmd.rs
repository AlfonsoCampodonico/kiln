//! `kiln build` (spec §6): hands a Dockerfile to a builder (potter, BuildKit,
//! Podman or Buildah) and makes a kiln image of the result. kiln has no
//! Dockerfile engine of its own.

use std::ffi::OsString;
use std::io::{BufRead, BufReader, IsTerminal, Read, Write};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow, bail};
use kiln_image::{
    BootLayers, ConvertOptions, ImageError, LocalRequest, convert_local, load, resolve_name, with_boot_layers,
};
use kiln_oci::{OciError, Platform};
use kiln_proto::sanitize::clean_line;
use kiln_store::{Digest, Store};
use rustix::process::{Pid, Signal, kill_process};
use serde_json::json;
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};

use crate::{BootChoice, human_size, plural};

/// The exit code of an interrupted build, as a shell reports SIGINT.
pub const EXIT_INTERRUPTED: u8 = 130;

/// The user stopped the build.
#[derive(Debug, thiserror::Error)]
#[error("the build was interrupted")]
pub struct Interrupted;

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum BuilderChoice {
    /// The first of the others that can build here, in this order.
    Auto,
    /// `RUN` steps in kiln microVMs; needs potter, and Linux with KVM.
    Potter,
    /// `buildctl` when $BUILDKIT_HOST is set, else `docker buildx`.
    Buildkit,
    Podman,
    Buildah,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum Executor {
    Vm,
    Ns,
}

#[derive(clap::Args, Clone, Debug)]
pub struct BuildArgs {
    /// The Dockerfile (default: CONTEXT/Dockerfile).
    #[arg(short, long, value_name = "PATH")]
    file: Option<PathBuf>,
    /// Name for the result (default: <the context directory's name>:latest).
    #[arg(short, long)]
    tag: Option<String>,
    /// The Dockerfile stage to build (default: the last).
    #[arg(long, value_name = "STAGE")]
    target: Option<String>,
    /// A build argument, KEY=VALUE, or KEY for its value in the environment (repeatable).
    #[arg(long = "build-arg", value_name = "KEY[=VALUE]")]
    build_args: Vec<String>,
    /// A secret for `RUN --mount=type=secret`: id=ID,src=FILE (repeatable).
    #[arg(long = "secret", value_name = "id=ID,src=FILE", value_parser = secret_arg)]
    secrets: Vec<String>,
    /// Platform to build (os/arch[/variant]); repeatable. Default: the host's.
    #[arg(long = "platform", value_name = "PLATFORM")]
    platforms: Vec<String>,
    /// Run every step again, ignoring the builder's cache.
    #[arg(long)]
    no_cache: bool,
    /// What builds the Dockerfile.
    #[arg(long, value_enum, default_value_t = BuilderChoice::Auto)]
    builder: BuilderChoice,
    /// Where potter runs steps: vm (its default here), or ns, Linux namespaces,
    /// which need no KVM and isolate less. Chooses potter.
    #[arg(long, value_enum)]
    executor: Option<Executor>,
    /// The most app layers the image may have (default 10); the bottom ones are squashed.
    #[arg(long)]
    max_layers: Option<usize>,
    /// The kernel and kiln-init layers, as for `kiln convert`.
    #[arg(long, value_enum, default_value_t = BootChoice::Pinned, value_name = "pinned|none")]
    boot_layers: BootChoice,
    /// Print a JSON summary.
    #[arg(long)]
    json: bool,
    /// The build context, a directory.
    context: PathBuf,
}

/// `id=ID,src=FILE`: the one form every builder takes.
fn secret_arg(s: &str) -> Result<String, String> {
    match s.split_once(',').map(|(a, b)| (a.split_once('='), b.split_once('='))) {
        Some((Some(("id", id)), Some(("src", src)))) if !id.is_empty() && !src.is_empty() && !src.contains(',') => {
            Ok(s.to_string())
        }
        _ => Err("expected id=ID,src=FILE".into()),
    }
}

/// A build, checked before anything runs. The paths are absolute, so none can be
/// read as a flag or a URL.
struct Request<'a> {
    args: &'a BuildArgs,
    context: PathBuf,
    file: PathBuf,
    tag: String,
    /// Never empty: the host's by default.
    platforms: Vec<Platform>,
}

impl<'a> Request<'a> {
    fn new(args: &'a BuildArgs) -> Result<Self> {
        let shown = |p: &Path| clean_line(&p.display().to_string());
        let context = std::path::absolute(&args.context)?;
        if !context.is_dir() {
            bail!("the build context {} is not a directory", shown(&args.context));
        }
        let file = match &args.file {
            Some(f) => std::path::absolute(f)?,
            None => context.join("Dockerfile"),
        };
        if !file.is_file() {
            bail!("{}: no such Dockerfile (name another with -f)", shown(&file));
        }
        if args.max_layers == Some(0) {
            bail!("--max-layers must be at least 1");
        }
        let tag = match &args.tag {
            Some(t) => t.clone(),
            None => {
                let dir = context.canonicalize()?;
                let name = dir.file_name().and_then(|n| n.to_str()).map(|n| format!("{n}:latest"));
                name.filter(|n| kiln_store::check_ref_name(n).is_ok())
                    .ok_or_else(|| anyhow!("cannot derive a name from {}; pass --tag", shown(&dir)))?
            }
        };
        kiln_store::check_ref_name(&tag).with_context(|| format!("invalid --tag {}", clean_line(&tag)))?;
        let mut platforms: Vec<Platform> = Vec::new();
        for p in &args.platforms {
            let p = Platform::parse(p).with_context(|| format!("invalid --platform {}", clean_line(p)))?;
            if !platforms.contains(&p) {
                platforms.push(p);
            }
        }
        if platforms.is_empty() {
            platforms.push(Platform::host());
        }
        Ok(Request {
            args,
            context,
            file,
            tag,
            platforms,
        })
    }

    fn platform_list(&self) -> String {
        let list: Vec<String> = self.platforms.iter().map(Platform::to_string).collect();
        list.join(",")
    }

    /// Whether some `RUN` step needs another architecture's programs to run here.
    fn foreign(&self) -> bool {
        self.platforms
            .iter()
            .any(|p| p.architecture != Platform::host().architecture)
    }

    /// The flags that `docker buildx build`, `podman build` and `buildah build` share.
    fn docker_flags(&self, c: &mut Command) {
        c.arg("--platform").arg(self.platform_list());
        c.arg("--file").arg(&self.file);
        if let Some(t) = &self.args.target {
            c.arg("--target").arg(t);
        }
        for a in &self.args.build_args {
            c.arg("--build-arg").arg(a);
        }
        for s in &self.args.secrets {
            c.arg("--secret").arg(s);
        }
        if self.args.no_cache {
            c.arg("--no-cache");
        }
    }
}

/// A builder that can build here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Builder {
    Potter,
    Buildctl,
    Buildx,
    Podman,
    Buildah,
}

impl Builder {
    fn describe(self) -> &'static str {
        match self {
            Builder::Potter => "potter",
            Builder::Buildctl => "BuildKit (buildctl)",
            Builder::Buildx => "BuildKit (docker buildx)",
            Builder::Podman => "Podman",
            Builder::Buildah => "Buildah",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Builder::Potter => "potter",
            Builder::Buildctl | Builder::Buildx => "buildkit",
            Builder::Podman => "podman",
            Builder::Buildah => "buildah",
        }
    }
}

/// Why a builder cannot be used.
struct Unusable {
    /// Its program is here, so the user may expect it to be used.
    installed: bool,
    why: String,
}

impl Unusable {
    fn missing(program: &str) -> Self {
        Unusable {
            installed: false,
            why: format!("{program} is not on PATH"),
        }
    }

    fn installed(why: impl Into<String>) -> Self {
        Unusable {
            installed: true,
            why: why.into(),
        }
    }
}

fn on_path(program: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .any(|d| std::fs::metadata(d.join(program)).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

/// Runs a query of a builder's program: its stdout, or the end of its stderr.
fn query(c: &mut Command) -> Result<String, String> {
    let out = c.stdin(Stdio::null()).output().map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let last = stderr.lines().rev().find(|l| !l.trim().is_empty());
    Err(last.map_or_else(|| out.status.to_string(), |l| clean_line(l.trim())))
}

fn probe_potter(req: &Request) -> Result<Builder, Unusable> {
    if !on_path("potter") {
        return Err(Unusable::missing("potter"));
    }
    if !cfg!(target_os = "linux") {
        return Err(Unusable::installed(
            "potter builds only on Linux (on macOS, in the Lima VM)",
        ));
    }
    if !req.platforms.iter().all(|p| p.matches(&Platform::host())) || req.platforms.len() > 1 {
        return Err(Unusable::installed(format!(
            "potter builds only for this machine's platform, {}, not {}",
            Platform::host(),
            req.platform_list()
        )));
    }
    if req.args.executor != Some(Executor::Ns)
        && let Err(e) = std::fs::File::options().read(true).write(true).open("/dev/kvm")
    {
        return Err(Unusable::installed(format!(
            "potter runs steps in microVMs, and /dev/kvm cannot be opened: {e} \
             (--executor ns builds without KVM, in Linux namespaces, which isolate less)"
        )));
    }
    Ok(Builder::Potter)
}

fn probe_buildkit() -> Result<Builder, Unusable> {
    if let Some(host) = std::env::var_os("BUILDKIT_HOST").filter(|h| !h.is_empty()) {
        if !on_path("buildctl") {
            return Err(Unusable::installed(
                "$BUILDKIT_HOST is set, but buildctl is not on PATH (unset it to use docker buildx)",
            ));
        }
        return match query(Command::new("buildctl").args(["debug", "workers"])) {
            Ok(_) => Ok(Builder::Buildctl),
            Err(e) => Err(Unusable::installed(format!(
                "buildctl cannot reach BuildKit at {}: {e}",
                clean_line(&host.to_string_lossy())
            ))),
        };
    }
    if !on_path("docker") {
        return Err(Unusable {
            installed: false,
            why: "neither $BUILDKIT_HOST is set nor docker is on PATH".into(),
        });
    }
    let info = query(Command::new("docker").args(["buildx", "inspect"]))
        .map_err(|e| Unusable::installed(format!("docker buildx does not work: {e}")))?;
    let builder = buildx_builder(&info)
        .map_err(|e| Unusable::installed(format!("docker buildx has no working builder: {}", clean_line(&e))))?;
    if builder.driver != "docker" {
        return Ok(Builder::Buildx);
    }
    // The Docker daemon's own BuildKit writes OCI only from the containerd image store.
    let status = query(Command::new("docker").args(["info", "--format", "{{json .DriverStatus}}"]))
        .map_err(|e| Unusable::installed(format!("docker info failed: {e}")))?;
    if status.contains("io.containerd.snapshotter") {
        return Ok(Builder::Buildx);
    }
    Err(Unusable::installed(format!(
        "the buildx builder {} uses the docker driver without the containerd image store, which cannot export \
         OCI images; create one that can: docker buildx create --name kiln --driver docker-container --use",
        clean_line(&builder.name)
    )))
}

#[derive(Debug, PartialEq, Eq)]
struct BuildxBuilder {
    name: String,
    driver: String,
}

/// The builder that `docker buildx inspect` describes. It exits 0 for one whose
/// daemon is gone, with no driver and an `Error:` line.
fn buildx_builder(info: &str) -> Result<BuildxBuilder, String> {
    let field = |key: &str| {
        let value = info.lines().find_map(|l| l.strip_prefix(key));
        value.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
    };
    match field("Driver:") {
        Some(driver) => Ok(BuildxBuilder {
            name: field("Name:").unwrap_or_default(),
            driver,
        }),
        None => Err(field("Error:").unwrap_or_else(|| "it names no driver".into())),
    }
}

/// `podman` or `buildah`; `podman info` fails where its machine is stopped (macOS).
fn probe_containers(program: &str, builder: Builder) -> Result<Builder, Unusable> {
    if !on_path(program) {
        return Err(Unusable::missing(program));
    }
    match query(Command::new(program).arg("info")) {
        Ok(_) => Ok(builder),
        Err(e) => Err(Unusable::installed(format!("{program} does not work: {e}"))),
    }
}

type Probe<'p> = (&'static str, &'p dyn Fn() -> Result<Builder, Unusable>);

/// The first builder that can be used. The reasons why better ones cannot are
/// told when they are installed; when none can, all are.
fn first_usable(probes: &[Probe], note: &mut dyn FnMut(String)) -> Result<Builder> {
    let mut reasons = Vec::new();
    for (name, probe) in probes {
        match probe() {
            Ok(b) => return Ok(b),
            Err(u) => {
                if u.installed {
                    note(format!("not using {name}: {}", u.why));
                }
                reasons.push(format!("{name} ({})", u.why));
            }
        }
    }
    bail!(
        "no builder for the Dockerfile; kiln build needs one of: {}",
        reasons.join("; ")
    )
}

fn choose(req: &Request) -> Result<Builder> {
    let potter = || probe_potter(req);
    let podman = || probe_containers("podman", Builder::Podman);
    let buildah = || probe_containers("buildah", Builder::Buildah);
    let choice = match (req.args.builder, req.args.executor) {
        // An executor is potter's: asking for one asks for potter.
        (BuilderChoice::Auto, Some(_)) => BuilderChoice::Potter,
        (c, Some(_)) if c != BuilderChoice::Potter => bail!("--executor applies only to --builder potter"),
        (c, _) => c,
    };
    let one = |r: Result<Builder, Unusable>| r.map_err(|u| anyhow!(u.why));
    match choice {
        BuilderChoice::Potter => one(potter()),
        BuilderChoice::Buildkit => one(probe_buildkit()),
        BuilderChoice::Podman => one(podman()),
        BuilderChoice::Buildah => one(buildah()),
        BuilderChoice::Auto => first_usable(
            &[
                ("potter", &potter),
                ("BuildKit", &probe_buildkit),
                ("Podman", &podman),
                ("Buildah", &buildah),
            ],
            &mut |n| eprintln!("kiln: {n}"),
        ),
    }
}

/// What a finished program left: how it ended, and whether it tried to run another
/// architecture's program (known only when its output was watched).
struct Finished {
    status: ExitStatus,
    exec_format: bool,
}

/// How a program's output reaches the user. kiln's stdout carries only kiln's result.
enum Show<'f> {
    /// stdout and stderr both to kiln's stderr, a terminal included.
    Direct,
    /// The same through kiln, which looks for `exec format error`.
    Watched,
    /// stdout's lines go to this; stderr is kiln's.
    Lines(&'f mut dyn FnMut(&str)),
}

/// Runs a builder's program to its end. A signal that stops kiln stops the program
/// first, so that it cleans up after itself; the result is then [`Interrupted`].
fn run(mut c: Command, show: Show) -> Result<Finished> {
    let program = c.get_program().to_string_lossy().into_owned();
    c.stdin(Stdio::null());
    let mut pipe = None;
    match &show {
        Show::Direct => {
            c.stdout(std::io::stderr().as_fd().try_clone_to_owned()?);
        }
        Show::Watched => {
            let (r, w) = std::io::pipe()?;
            c.stdout(w.try_clone()?).stderr(w);
            pipe = Some(r);
        }
        Show::Lines(_) => {
            c.stdout(Stdio::piped());
        }
    }
    let mut signals = signal_hook::iterator::Signals::new([SIGINT, SIGTERM, SIGHUP])?;
    let handle = signals.handle();
    let interrupted = AtomicBool::new(false);
    let mut child = c.spawn().with_context(|| format!("running {program}"))?;
    drop(c); // Its copies of the pipe's writing end.
    let pid = Pid::from_child(&child);
    // A terminal's Ctrl-C reaches the program by itself; a second copy would make
    // it give up on cleaning up.
    let terminal = std::io::stderr().is_terminal();
    let (status, exec_format) = std::thread::scope(|s| {
        s.spawn(|| {
            for signal in signals.forever() {
                interrupted.store(true, Ordering::Relaxed);
                if signal != SIGINT || !terminal {
                    let _ = kill_process(pid, if signal == SIGINT { Signal::INT } else { Signal::TERM });
                }
            }
        });
        let shown = match show {
            Show::Direct => Ok(false),
            Show::Watched => watch(pipe.take().expect("made above"), &mut std::io::stderr()),
            Show::Lines(line) => each_line(child.stdout.take().expect("piped above"), line).map(|()| false),
        };
        let status = child.wait();
        handle.close();
        (status, shown)
    });
    if interrupted.load(Ordering::Relaxed) {
        return Err(Interrupted.into());
    }
    Ok(Finished {
        status: status.with_context(|| format!("waiting for {program}"))?,
        exec_format: exec_format.with_context(|| format!("reading {program}'s output"))?,
    })
}

fn each_line(from: impl Read, line: &mut dyn FnMut(&str)) -> std::io::Result<()> {
    let mut from = BufReader::new(from);
    let mut buf = Vec::new();
    while from.read_until(b'\n', &mut buf)? > 0 {
        line(String::from_utf8_lossy(&buf).trim_end_matches(['\n', '\r']));
        buf.clear();
    }
    Ok(())
}

/// Copies `from` to `to`; whether it says `exec format error`.
fn watch(from: impl Read, to: &mut dyn Write) -> std::io::Result<bool> {
    let mut found = false;
    let mut from = BufReader::new(from);
    let mut buf = Vec::new();
    while from.read_until(b'\n', &mut buf)? > 0 {
        // A closed stderr must not stop the build.
        let _ = to.write_all(&buf);
        found |= String::from_utf8_lossy(&buf)
            .to_ascii_lowercase()
            .contains("exec format error");
        buf.clear();
    }
    Ok(found)
}

/// Runs a build that writes OCI, and explains how it failed.
fn run_build(req: &Request, c: Command) -> Result<()> {
    let program = c.get_program().to_string_lossy().into_owned();
    let show = if req.foreign() { Show::Watched } else { Show::Direct };
    let done = run(c, show)?;
    if done.status.success() {
        return Ok(());
    }
    if done.exec_format {
        bail!(
            "{program} could not run another architecture's programs ({}): install emulators where it builds \
             (docker run --privileged --rm tonistiigi/binfmt --install all), or use a builder of that architecture",
            req.platform_list()
        );
    }
    bail!("the build failed: {program} ended with {}", done.status)
}

/// One field of the comma-separated values `--output` and `--local` take.
fn csv_field(key: &str, path: &Path) -> Result<OsString> {
    let path = path
        .to_str()
        .ok_or_else(|| anyhow!("{} is not UTF-8", clean_line(&path.display().to_string())))?;
    let field = format!("{key}={path}");
    Ok(if field.contains([',', '"']) {
        format!("\"{}\"", field.replace('"', "\"\"")).into()
    } else {
        field.into()
    })
}

fn oci_output(layout: &Path) -> Result<OsString> {
    let mut o = OsString::from("type=oci,tar=false,");
    o.push(csv_field("dest", layout)?);
    Ok(o)
}

fn buildx_command(req: &Request, layout: &Path) -> Result<Command> {
    let mut c = Command::new("docker");
    // Attestations would be extra manifests in the index, which kiln has no use for.
    c.args(["buildx", "build", "--provenance=false", "--sbom=false"]);
    if req.foreign() {
        // Its output goes through kiln, not to a terminal.
        c.arg("--progress=plain");
    }
    req.docker_flags(&mut c);
    c.arg("--output").arg(oci_output(layout)?).arg(&req.context);
    Ok(c)
}

fn buildctl_command(req: &Request, layout: &Path, env: &dyn Fn(&str) -> Option<String>) -> Result<Command> {
    let (Some(dir), Some(name)) = (req.file.parent(), req.file.file_name()) else {
        bail!("{} names no file", clean_line(&req.file.display().to_string()));
    };
    let opt = |key: &str, value: &std::ffi::OsStr| {
        let mut o = OsString::from(format!("{key}="));
        o.push(value);
        o
    };
    let mut c = Command::new("buildctl");
    c.args(["build", "--frontend", "dockerfile.v0"]);
    if req.foreign() {
        c.arg("--progress=plain");
    }
    c.arg("--local").arg(opt("context", req.context.as_os_str()));
    c.arg("--local").arg(opt("dockerfile", dir.as_os_str()));
    c.arg("--opt").arg(opt("filename", name));
    c.arg("--opt").arg(format!("platform={}", req.platform_list()));
    if let Some(t) = &req.args.target {
        c.arg("--opt").arg(format!("target={t}"));
    }
    for a in &req.args.build_args {
        // buildctl knows no `KEY` alone: its value comes from the environment, and
        // one that is unset is left out, as Docker does.
        let a = match a.contains('=') {
            true => Some(a.clone()),
            false => env(a).map(|v| format!("{a}={v}")),
        };
        if let Some(a) = a {
            c.arg("--opt").arg(format!("build-arg:{a}"));
        }
    }
    for s in &req.args.secrets {
        c.arg("--secret").arg(s);
    }
    if req.args.no_cache {
        c.arg("--no-cache");
    }
    c.arg("--output").arg(oci_output(layout)?);
    Ok(c)
}

/// Podman and Buildah build into their own storage, and the result is copied out.
/// Their layers stay there, as the cache of the next build.
fn containers_build(req: &Request, program: &str, dir: &Path, layout: &Path) -> Result<()> {
    let mut oci = OsString::from("oci:");
    oci.push(layout);
    let mut build = Command::new(program);
    build.arg("build");
    if program == "buildah" {
        // As `podman build` does by default: without it Buildah caches nothing.
        build.arg("--layers");
    }
    req.docker_flags(&mut build);
    let iid = dir.join("iid");
    let list = (req.platforms.len() > 1).then(|| {
        let unique = dir
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_ascii_lowercase();
        format!("localhost/kiln-build:{}", unique.trim_start_matches(['.', '-']))
    });
    match &list {
        Some(l) => build.arg("--manifest").arg(l),
        None => build.arg("--iidfile").arg(&iid),
    };
    build.arg(&req.context);
    run_build(req, build)?;
    let mut copy = Command::new(program);
    match (&list, program) {
        (Some(l), _) => copy.args(["manifest", "push", "--all", "--quiet"]).arg(l).arg(&oci),
        (None, program) => {
            let id = std::fs::read_to_string(&iid).with_context(|| format!("reading the image id {program} wrote"))?;
            let id = id.trim().trim_start_matches("sha256:").to_string();
            match program {
                // `save` also works where Podman runs in a machine (macOS); `push` to a directory does not.
                "podman" => copy
                    .args(["save", "--quiet", "--format", "oci-dir", "--output"])
                    .arg(layout)
                    .arg(id),
                _ => copy.args(["push", "--quiet"]).arg(id).arg(&oci),
            }
        }
    };
    let copied = run(copy, Show::Direct);
    if let Some(l) = &list {
        // The list only: the images it names stay as the cache.
        let _ = query(Command::new(program).args(["manifest", "rm"]).arg(l));
    }
    let status = copied?.status;
    if !status.success() {
        bail!("exporting the image failed: {program} ended with {status}");
    }
    Ok(())
}

/// Builds an OCI layout with `builder` and converts it.
fn build_oci(store: &Store, req: &Request, builder: Builder, boot: BootLayers) -> Result<Digest> {
    // Held all along: `kiln gc` clears the store's `tmp/`, where the layout goes.
    let _lock = store.lock_shared()?;
    let dir = tempfile::Builder::new()
        .prefix("build-")
        .tempdir_in(std::path::absolute(store.tmp_dir())?)?;
    let layout = dir.path().join("oci");
    match builder {
        Builder::Buildx => run_build(req, buildx_command(req, &layout)?)?,
        Builder::Buildctl => run_build(req, buildctl_command(req, &layout, &|k| std::env::var(k).ok())?)?,
        Builder::Podman => containers_build(req, "podman", dir.path(), &layout)?,
        Builder::Buildah => containers_build(req, "buildah", dir.path(), &layout)?,
        Builder::Potter => unreachable!("potter writes kiln images"),
    }
    let mut opts = ConvertOptions {
        boot,
        ..Default::default()
    };
    if let Some(n) = req.args.max_layers {
        opts.max_layers = n;
    }
    let local = LocalRequest {
        source_ref: None,
        platforms: &req.platforms,
        tag: Some(&req.tag),
    };
    let out = convert_local(store, &layout, &local, &opts).map_err(|e| {
        let stale = matches!(e, ImageError::Oci(OciError::MissingPlatform { .. }))
            && matches!(builder, Builder::Podman | Builder::Buildah);
        let e = anyhow::Error::from(e);
        match stale {
            true => e.context(
                "converting the build's result (Podman and Buildah can take another platform's `FROM scratch` \
                 stage from their cache; try --no-cache)",
            ),
            false => e.context("converting the build's result"),
        }
    })?;
    for w in out.images.iter().flat_map(|i| &i.layers).flat_map(|l| &l.warnings) {
        eprintln!("warning: {}", clean_line(w));
    }
    Ok(out.digest)
}

/// The command line and what follows from it are agreed with potter (docs/building.md).
fn potter_command(req: &Request, store: &Path) -> Command {
    let mut c = Command::new("potter");
    c.env("KILN_HOME", store);
    c.args(["build", "--progress", "json", "--executor"]);
    c.arg(match req.args.executor {
        Some(Executor::Ns) => "ns",
        _ => "vm",
    });
    c.arg("--file").arg(&req.file);
    c.arg("--tag").arg(&req.tag);
    if let Some(t) = &req.args.target {
        c.arg("--stage").arg(t);
    }
    for a in &req.args.build_args {
        c.arg("--build-arg").arg(a);
    }
    for s in &req.args.secrets {
        c.arg("--secret").arg(s);
    }
    if req.args.no_cache {
        c.arg("--no-cache");
    }
    if let Some(n) = req.args.max_layers {
        c.arg("--max-layers").arg(n.to_string());
    }
    c.arg("--").arg(&req.context);
    c
}

/// What one line of potter's `--progress json` says.
#[derive(Debug, PartialEq, Eq)]
enum PotterEvent {
    Say(String),
    Built(String),
    /// Nothing to show: an event kiln does not know, or one potter also tells on stderr.
    Other,
}

fn potter_event(line: &str) -> PotterEvent {
    let Ok(e) = serde_json::from_str::<serde_json::Value>(line) else {
        return PotterEvent::Other;
    };
    let text = |k: &str| clean_line(e[k].as_str().unwrap_or_default());
    let step = |state: String| PotterEvent::Say(format!("[{}] {}: {state}", text("target"), text("step")));
    match e["event"].as_str().unwrap_or_default() {
        "step_start" => step("running".into()),
        "cache_hit" => step("cached".into()),
        "sealed" => step(format!("done ({:.1}s)", e["secs"].as_f64().unwrap_or_default())),
        "failed" => step("failed".into()),
        "log" => PotterEvent::Say(format!("[{}/{}] {}", text("target"), text("step"), text("line"))),
        "warning" => PotterEvent::Say(format!("warning: {}", text("message"))),
        "target_built" => PotterEvent::Built(e["digest"].as_str().unwrap_or_default().to_string()),
        _ => PotterEvent::Other,
    }
}

/// Builds with potter, which writes a kiln image into the store itself, and adds
/// the boot layers its images lack.
fn build_potter(store: &Store, req: &Request, boot: BootLayers) -> Result<Digest> {
    let mut built = None;
    let mut line = |l: &str| match potter_event(l) {
        PotterEvent::Say(s) => eprintln!("{s}"),
        PotterEvent::Built(d) => built = Some(d),
        PotterEvent::Other => {}
    };
    let c = potter_command(req, &std::path::absolute(store.root())?);
    let status = run(c, Show::Lines(&mut line))?.status;
    // Its exit codes: 1 a step failed, 2 a Dockerfile (or usage) it refuses, 3 a
    // sandbox violation, 4 the machine lacks something. Another builder is never
    // tried by itself: it would run the steps with less isolation.
    match status.code() {
        Some(0) => {}
        Some(1) => bail!("the build failed: a step failed in potter"),
        Some(2) => bail!("potter refused the build; --builder buildkit takes Dockerfiles that potter does not"),
        Some(3) => bail!("potter stopped the build: a step or a layer broke out of its limits"),
        Some(4) => bail!("potter could not build on this machine; --builder picks another builder"),
        _ => bail!("the build failed: potter ended with {status}"),
    }
    let digest = built.ok_or_else(|| anyhow!("potter reported no image"))?;
    let digest = Digest::parse(&digest).context("potter reported a bad digest")?;
    let _lock = store.lock_shared()?;
    let digest = with_boot_layers(store, &digest, &boot).context("reading the image potter built")?;
    store.set_ref(&req.tag, &digest)?;
    Ok(digest)
}

pub fn build(open_store: impl FnOnce() -> Result<Store>, args: &BuildArgs) -> Result<()> {
    let req = Request::new(args)?;
    let store = open_store()?;
    let builder = choose(&req)?;
    eprintln!("kiln: building {} with {}", clean_line(&req.tag), builder.describe());
    let boot = match args.boot_layers {
        BootChoice::Pinned => BootLayers::Pinned,
        BootChoice::None => BootLayers::Provisional,
    };
    // Before the build, which may be long, and before potter tags its image.
    {
        let _lock = store.lock_shared()?;
        for p in &req.platforms {
            kiln_image::fetch_boot_layers(&store, &boot, &p.architecture)?;
        }
    }
    let digest = match builder {
        Builder::Potter => build_potter(&store, &req, boot)?,
        _ => build_oci(&store, &req, builder, boot)?,
    };
    if args.boot_layers == BootChoice::None {
        eprintln!("{}", crate::PROVISIONAL_NOTE);
    }
    let image = load(&store, &resolve_name(&store, &digest.to_string())?)?;
    let layers = |m: &kiln_image::KilnManifest| -> Vec<(Digest, u64)> {
        let app = m.manifest.layers.iter();
        app.filter(|l| l.media_type == kiln_image::types::KILN_LAYER)
            .map(|l| (l.digest.clone(), l.size))
            .collect()
    };
    if args.json {
        let v = json!({
            "tag": req.tag,
            "digest": digest.to_string(),
            "builder": builder.name(),
            "images": image.entries.iter().map(|(p, m)| json!({
                "platform": p.to_string(),
                "manifest": m.digest.to_string(),
                "layers": layers(m).iter().map(|(d, size)| json!({"erofs": d.to_string(), "size": size}))
                    .collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    for (p, m) in &image.entries {
        let layers = layers(m);
        println!(
            "{}  {}  {} layer{} ({})",
            clean_line(&p.to_string()),
            m.digest,
            layers.len(),
            plural(layers.len()),
            human_size(layers.iter().map(|l| l.1).sum())
        );
    }
    println!("{} → {digest}", clean_line(&req.tag));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        build: BuildArgs,
    }

    fn args(argv: &[&str]) -> BuildArgs {
        Cli::try_parse_from(["build"].iter().chain(argv)).unwrap().build
    }

    fn request(args: &BuildArgs) -> Request<'_> {
        Request {
            args,
            context: "/src/app".into(),
            file: "/src/app/docker/Dockerfile.prod".into(),
            tag: "app:1".into(),
            platforms: match args.platforms.is_empty() {
                true => vec![Platform::host()],
                false => args.platforms.iter().map(|p| Platform::parse(p).unwrap()).collect(),
            },
        }
    }

    fn argv(c: &Command) -> Vec<String> {
        c.get_args().map(|a| a.to_str().unwrap().to_string()).collect()
    }

    const FULL: [&str; 12] = [
        "--target",
        "prod",
        "--build-arg",
        "A=1",
        "--build-arg",
        "FROM_ENV",
        "--build-arg",
        "UNSET",
        "--secret",
        "id=tok,src=/run/tok",
        "--no-cache",
        ".",
    ];

    /// The contract with potter: a change here needs one there.
    #[test]
    fn potter_gets_the_agreed_command_line() {
        let a = args(&[&["--max-layers", "5"], &FULL[..]].concat());
        let c = potter_command(&request(&a), Path::new("/kiln"));
        let want = "build --progress json --executor vm --file /src/app/docker/Dockerfile.prod --tag app:1 \
                    --stage prod --build-arg A=1 --build-arg FROM_ENV --build-arg UNSET \
                    --secret id=tok,src=/run/tok --no-cache --max-layers 5 -- /src/app";
        assert_eq!(argv(&c).join(" "), want);
        assert_eq!(
            c.get_envs().collect::<Vec<_>>(),
            [("KILN_HOME".as_ref(), Some("/kiln".as_ref()))]
        );
        let a = args(&["--executor", "ns", "."]);
        assert!(
            argv(&potter_command(&request(&a), Path::new("/k")))
                .join(" ")
                .contains("--executor ns ")
        );
    }

    #[test]
    fn buildctl_resolves_build_args_from_the_environment() {
        let a = args(&FULL);
        let env = |k: &str| (k == "FROM_ENV").then(|| "from env".to_string());
        let c = buildctl_command(&request(&a), Path::new("/t/oci"), &env).unwrap();
        let host = Platform::host();
        assert_eq!(
            argv(&c),
            [
                "build",
                "--frontend",
                "dockerfile.v0",
                "--local",
                "context=/src/app",
                "--local",
                "dockerfile=/src/app/docker",
                "--opt",
                "filename=Dockerfile.prod",
                "--opt",
                &format!("platform={host}"),
                "--opt",
                "target=prod",
                "--opt",
                "build-arg:A=1",
                "--opt",
                "build-arg:FROM_ENV=from env",
                "--secret",
                "id=tok,src=/run/tok",
                "--no-cache",
                "--output",
                "type=oci,tar=false,dest=/t/oci",
            ]
        );
    }

    #[test]
    fn output_paths_with_commas_are_quoted() {
        assert_eq!(
            oci_output(Path::new("/a,b/\"c")).unwrap(),
            "type=oci,tar=false,\"dest=/a,b/\"\"c\""
        );
    }

    #[test]
    fn a_buildx_builder_without_a_daemon_is_an_error() {
        let ok = "Name:   default\nDriver: docker\n\nNodes:\nName: default\n";
        assert_eq!(
            buildx_builder(ok),
            Ok(BuildxBuilder {
                name: "default".into(),
                driver: "docker".into()
            })
        );
        let dead = "Name:          default\nDriver:        \nError:         failed to connect\n";
        assert_eq!(buildx_builder(dead), Err("failed to connect".into()));
    }

    #[test]
    fn auto_takes_the_first_usable_builder_and_says_why_not_a_better_one() {
        let missing = || Err(Unusable::missing("potter"));
        let broken = || Err(Unusable::installed("no daemon"));
        let good = || Ok(Builder::Podman);
        let never = || -> Result<Builder, Unusable> { panic!("probed after a usable one") };
        let mut notes = Vec::new();
        let probes: [Probe; 4] = [
            ("potter", &missing),
            ("BuildKit", &broken),
            ("Podman", &good),
            ("x", &never),
        ];
        assert_eq!(first_usable(&probes, &mut |n| notes.push(n)).unwrap(), Builder::Podman);
        assert_eq!(notes, ["not using BuildKit: no daemon"]);
        let e = first_usable(&probes[..2], &mut |_| {}).unwrap_err().to_string();
        assert!(
            e.ends_with("needs one of: potter (potter is not on PATH); BuildKit (no daemon)"),
            "{e}"
        );
    }

    #[test]
    fn exec_format_errors_are_seen_and_the_output_still_shown() {
        let mut to = Vec::new();
        let out = b"#5 0.1 exec /bin/sh: Exec format error\nlast";
        assert!(watch(&out[..], &mut to).unwrap());
        assert_eq!(to, out);
        assert!(!watch(&b"fine\n"[..], &mut to).unwrap());
    }

    #[test]
    fn potter_events_are_shown_sanitised() {
        let say = |l| match potter_event(l) {
            PotterEvent::Say(s) => s,
            e => panic!("{e:?}"),
        };
        assert_eq!(
            say(r#"{"event":"sealed","target":"app","step":"run-1","secs":1.26}"#),
            "[app] run-1: done (1.3s)"
        );
        assert_eq!(
            say("{\"event\":\"log\",\"target\":\"app\",\"step\":\"s\",\"line\":\"a\\u001b[2Jb\\nkiln: forged\"}"),
            "[app/s] a[2Jb kiln: forged"
        );
        assert_eq!(
            potter_event(r#"{"event":"target_built","digest":"sha256:ab","more":1}"#),
            PotterEvent::Built("sha256:ab".into())
        );
        for l in [r#"{"event":"new"}"#, "not json", r#"{"event":"error","message":"x"}"#] {
            assert_eq!(potter_event(l), PotterEvent::Other);
        }
    }

    #[test]
    fn secrets_take_one_form() {
        assert!(secret_arg("id=a,src=/x").is_ok());
        for bad in [
            "id=a",
            "src=/x,id=a",
            "id=,src=/x",
            "id=a,env=X",
            "id=a,src=/x,type=file",
        ] {
            assert!(secret_arg(bad).is_err(), "{bad}");
        }
    }
}
