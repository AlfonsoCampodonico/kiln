//! The `kiln` CLI. Every string from an image is sanitised before printing (T8).
#![forbid(unsafe_code)]

mod bench;
mod build_cmd;
#[cfg(target_os = "linux")]
mod detach;
mod run_cmd;
mod sandbox_cmd;
mod snapshot_cmd;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use kiln_image::ImageError;
use kiln_image::{
    BaseImage, BootLayers, ConvertOptions, LocalRequest, Output, RebaseRequest, RegistryRequest, convert_local,
    convert_registry, import_image, load, pull_image, push_image, rebase, resolve_name,
};
use kiln_oci::{OciError, Platform};
use kiln_registry::{Client, DockerConfig, Reference, RegistryError};
use kiln_store::Store;
use serde_json::json;

use kiln_proto::sanitize::clean_line;

#[derive(Parser)]
#[command(name = "kiln", version, about = "Build microVM images from OCI images")]
struct Cli {
    /// Store directory (default: $KILN_HOME, else ~/.local/share/kiln).
    #[arg(long, global = true, value_name = "DIR")]
    store: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Args, Clone)]
struct ConvertArgs {
    /// Platform to convert (os/arch[/variant]); repeatable. Default: the host's.
    #[arg(long = "platform", value_name = "PLATFORM")]
    platforms: Vec<String>,
    /// Squash the bottom layers when there are more app layers than this.
    #[arg(long, default_value_t = 10)]
    max_layers: usize,
    /// Layers converted in parallel (default: available CPUs).
    #[arg(long)]
    jobs: Option<usize>,
    /// The kernel and kiln-init layers: `pinned` adds those this kiln pins, fetched
    /// once by digest; `none` makes a provisional image without them (offline, or
    /// behind a proxy kiln cannot use; `kiln run` then needs --kernel with --allow-custom-kernel).
    #[arg(long, value_enum, default_value_t = BootChoice::Pinned, value_name = "pinned|none")]
    boot_layers: BootChoice,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum BootChoice {
    Pinned,
    None,
}

/// What `--boot-layers none` costs.
const PROVISIONAL_NOTE: &str = "note: --boot-layers none: a provisional image without kernel or kiln-init layers; \
     `kiln run` needs --kernel PATH --allow-custom-kernel for it (kiln-init comes from the pin, or --init)";

impl ConvertArgs {
    fn options(&self) -> ConvertOptions {
        let mut o = ConvertOptions {
            max_layers: self.max_layers,
            // The pinned kernel and kiln-init (spec §6.5), fetched by digest, unless
            // asked for a provisional image.
            boot: match self.boot_layers {
                BootChoice::Pinned => BootLayers::Pinned,
                BootChoice::None => BootLayers::Provisional,
            },
            ..Default::default()
        };
        if let Some(j) = self.jobs {
            o.jobs = j;
        }
        o
    }

    fn platforms(&self) -> Result<Vec<Platform>> {
        let mut seen = std::collections::HashSet::new();
        self.platforms
            .iter()
            .filter(|p| seen.insert(p.as_str()))
            .map(|p| Platform::parse(p).with_context(|| format!("invalid --platform {}", clean_line(p))))
            .collect()
    }
}

#[derive(Subcommand)]
enum Cmd {
    /// Convert an image: a local OCI layout directory or `docker save` archive,
    /// or else a registry reference such as `php:8.4-cli`.
    ///
    /// An existing local path always wins over a reference of the same name;
    /// write the full reference (`docker.io/library/php`) to force the registry.
    /// A source that starts with `./`, `../`, `/` or `~`, or ends in `.tar`,
    /// `.tar.gz` or `.tgz`, is always a path and is never looked up in a registry.
    Convert {
        #[arg(value_name = "PATH|REF")]
        source: String,
        /// Image to pick when a local source holds several (its ref name).
        #[arg(long = "ref", value_name = "NAME")]
        source_ref: Option<String>,
        /// Name for the result (default: <file name>:latest for a path, the
        /// normalised reference for a registry image).
        #[arg(long)]
        tag: Option<String>,
        /// A kiln image this one is built on (usually the converted FROM image).
        /// Records the base/app boundary that `kiln rebase` needs.
        #[arg(long, value_name = "NAME")]
        base: Option<String>,
        #[command(flatten)]
        args: ConvertArgs,
        /// Print a JSON summary.
        #[arg(long)]
        json: bool,
    },
    /// Build a Dockerfile into a kiln image, with potter, BuildKit, Podman or
    /// Buildah: the first that can build here, or the one --builder names.
    Build(Box<build_cmd::BuildArgs>),
    /// Pull a kiln image from a registry, verifying every blob.
    Pull {
        #[arg(value_name = "REF")]
        reference: String,
        /// Local name (default: the normalised reference).
        #[arg(long)]
        tag: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Push a kiln image to a registry.
    Push {
        name: String,
        #[arg(value_name = "REF")]
        reference: String,
        #[arg(long)]
        json: bool,
    },
    /// Copy an image from another (possibly read-only) store, verifying every blob.
    Import {
        #[arg(long = "from-store", value_name = "DIR")]
        from_store: PathBuf,
        name: String,
        /// Local name (default: the same name).
        #[arg(long = "as", value_name = "NAME")]
        as_name: Option<String>,
    },
    /// Show an image's platforms, process and layers.
    Inspect {
        name: String,
        #[arg(long)]
        json: bool,
    },
    /// List tagged images.
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// Swap the base layers under IMAGE from OLD to NEW (usually a patched build
    /// of the same base) without rebuilding. Refuses, naming each failed gate,
    /// when the swap is unsafe.
    Rebase {
        old: String,
        new: String,
        image: String,
        /// Name for the result.
        #[arg(long)]
        tag: String,
        /// The most layers the result may have. By default the image keeps its own
        /// app layering, squashed further only when the new base has more layers
        /// than the old one.
        #[arg(long)]
        max_layers: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// Remove blobs and cache entries no tag reaches.
    Gc,
    /// Take, push, pull and inspect VM snapshots (vmkit bundles as chunked OCI artifacts).
    Snapshot {
        #[command(subcommand)]
        cmd: snapshot_cmd::SnapshotCmd,
    },
    /// Boot an image in a microVM and run its command (Linux with KVM; on macOS,
    /// in a Lima VM).
    Run(Box<run_cmd::RunArgs>),
    /// List this user's live runs on this host.
    Ps {
        #[arg(long)]
        json: bool,
    },
    /// Run a command in a live run's guest, next to its main process; exits with its code.
    Exec(sandbox_cmd::ExecArgs),
    /// Print what the command of a background run wrote.
    Logs {
        /// Go on until the run ends.
        #[arg(short, long)]
        follow: bool,
        /// The run's name or id.
        run: String,
    },
    /// Ask a run to stop, and wait until it has.
    Stop {
        /// Kill it after so many seconds (default: once its own --stop-timeout is over).
        #[arg(short, long, value_name = "SECS")]
        time: Option<u64>,
        /// The run's name or id.
        run: String,
    },
    /// Start a snapshot's guest where it stood, as a new run.
    Restore(sandbox_cmd::RestoreArgs),
    /// Copy a live run: each copy starts where the run stands now, in the background.
    Fork(sandbox_cmd::ForkArgs),
    /// Measure convert performance on a local OCI layout (JSON on stdout).
    Bench {
        path: PathBuf,
        #[command(flatten)]
        args: ConvertArgs,
        /// Size of the synthetic changed top layer (for tests).
        #[arg(long, hide = true, default_value_t = bench::CHANGED_TOP_BYTES)]
        changed_top_bytes: usize,
    },
}

fn open_store(cli: &Cli) -> Result<Store> {
    let root = match &cli.store {
        Some(p) => p.clone(),
        None => Store::default_root()?,
    };
    Store::open(&root).with_context(|| format!("opening store {}", root.display()))
}

/// A registry reference, and a client for its registry with the Docker config's credentials.
fn registry(reference: &str) -> Result<(Reference, Client)> {
    let r = Reference::parse(reference)?;
    let c = client_for(&r)?;
    Ok((r, c))
}

fn client_for(r: &Reference) -> Result<Client> {
    Ok(Client::new(r.registry(), DockerConfig::from_env())?)
}

/// The tag for a registry image: `--tag`, else the normalised reference.
fn reference_tag(tag: Option<&str>, r: &Reference) -> Result<String> {
    match tag {
        Some(t) => {
            kiln_store::check_ref_name(t).context("invalid --tag")?;
            Ok(t.to_string())
        }
        None => {
            let t = r.to_string();
            kiln_store::check_ref_name(&t).context("cannot use the reference as a local name; pass --tag")?;
            Ok(t)
        }
    }
}

/// Whether a source is spelled like a path, so that it is never taken for a registry reference.
fn looks_like_path(source: &str) -> bool {
    ["./", "../", "/", "~"].iter().any(|p| source.starts_with(p))
        || [".tar", ".tar.gz", ".tgz"].iter().any(|s| source.ends_with(s))
}

/// What `kiln convert` was asked to convert, decided before anything is created.
enum Source<'a> {
    Local(&'a Path),
    Registry(Reference, Box<Client>),
}

fn classify_source<'a>(source: &'a str, source_ref: Option<&str>) -> Result<Source<'a>> {
    let path = Path::new(source);
    if path
        .try_exists()
        .with_context(|| format!("cannot access {}", clean_line(source)))?
    {
        return Ok(Source::Local(path));
    }
    if looks_like_path(source) {
        bail!("{}: no such file or directory", clean_line(source));
    }
    if source_ref.is_some() {
        bail!("--ref selects an image inside a local source; it does not apply to registry references");
    }
    let r = Reference::parse(source).with_context(|| {
        format!(
            "{} is not an existing path or a valid image reference",
            clean_line(source)
        )
    })?;
    let c = client_for(&r).map_err(|e| {
        let hint = e.downcast_ref::<RegistryError>().is_some_and(suggests_a_mistyped_path);
        e.context(no_local_path(&r, hint))
    })?;
    Ok(Source::Registry(r, Box::new(c)))
}

/// The registry error inside a convert error, if that is what it is.
fn registry_error(e: &ImageError) -> Option<&RegistryError> {
    match e {
        ImageError::Registry(r) | ImageError::Oci(OciError::Registry(r)) => Some(r),
        _ => None,
    }
}

/// Whether a registry error may just mean the source was meant as a local path
/// that does not exist: the image or its registry was not found, or was refused.
fn suggests_a_mistyped_path(e: &RegistryError) -> bool {
    matches!(
        e,
        RegistryError::NotFound { .. } | RegistryError::Unauthorized { .. } | RegistryError::Resolve { .. }
    )
}

/// The context of a failed registry convert: the reference, and that no local
/// path of that name exists either when the error suggests one was meant.
fn no_local_path(r: &Reference, hint: bool) -> String {
    let r = clean_line(&r.to_string());
    if hint {
        format!("{r} (no such local path either)")
    } else {
        r
    }
}

fn default_tag(path: &Path) -> Result<String> {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| kiln_store::check_ref_name(s).is_ok());
    match stem {
        Some(s) => Ok(format!("{s}:latest")),
        None => bail!(
            "cannot derive a name from {}; pass --tag",
            clean_line(&path.display().to_string())
        ),
    }
}

/// Refuses a name that is a snapshot where an image is expected, saying what to use.
fn refuse_snapshot(store: &Store, name: &str, instead: &str) -> Result<()> {
    if let Ok(d) = resolve_name(store, name)
        && kiln_snapshot::is_snapshot(store, &d)
    {
        bail!("{} is a kiln snapshot, not an image ({instead})", clean_line(name));
    }
    Ok(())
}

/// The plural suffix for a count of `n`.
fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

fn human_size(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u + 1 < UNITS.len() {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

/// What `kiln run` will need for an image `convert` made without some boot layer
/// (the table pins no kernel or no kiln-init for its architecture yet).
fn boot_note(c: &kiln_image::Converted) -> Option<String> {
    let b = c.boot.clone().unwrap_or_default();
    let missing: Vec<(&str, &str)> = [
        ("kernel", "--kernel", b.kernel.is_none()),
        ("kiln-init", "--init", b.init.is_none()),
    ]
    .into_iter()
    .filter(|m| m.2)
    .map(|m| (m.0, m.1))
    .collect();
    if missing.is_empty() {
        return None;
    }
    let names: Vec<&str> = missing.iter().map(|m| m.0).collect();
    let flags: Vec<&str> = missing.iter().map(|m| m.1).collect();
    Some(format!(
        "this kiln pins no {} for {} yet, so the image has no {} layer{}; `kiln run` needs {} for it",
        names.join(" or "),
        clean_line(&c.platform.architecture),
        names.join(" or "),
        if missing.len() > 1 { "s" } else { "" },
        flags.join(" and ")
    ))
}

/// `inspect`'s boot line: the kernel and kiln-init an image names (spec §8.1).
fn boot_line(config: &kiln_image::types::KilnConfig) -> String {
    let kernel = config
        .kernel
        .as_ref()
        .map(|k| format!("kernel {} {}", clean_line(&k.profile), clean_line(&k.version)));
    let init = config
        .init
        .as_ref()
        .map(|i| format!("kiln-init {}", clean_line(&i.version)));
    match (kernel, init) {
        (Some(k), Some(i)) => format!("{k}, {i}"),
        (Some(k), None) => format!("{k}, no init layer (run it with --init)"),
        (None, Some(i)) => format!("{i}, no kernel layer (run it with --kernel)"),
        (None, None) => "none (a provisional image: run it with --kernel and --init)".to_string(),
    }
}

fn convert_summary(out: &Output, tag: &str) -> serde_json::Value {
    json!({
        "tag": tag,
        "digest": out.digest.to_string(),
        "mediaType": out.media_type,
        "layersDownloaded": out.layers_downloaded,
        "bytesDownloaded": out.bytes_downloaded,
        "images": out.images.iter().map(|c| json!({
            "platform": c.platform.to_string(),
            "manifest": c.manifest_digest.to_string(),
            "squashed": c.squashed,
            "boot": c.boot.as_ref().map(|b| json!({
                "kernel": b.kernel.as_ref().map(|k| format!("{}@{}", k.name, k.version)),
                "init": b.init.as_ref().map(|i| i.version),
            })),
            "base": c.base,
            "layers": c.layers.iter().map(|l| json!({
                "erofs": l.erofs.to_string(),
                "size": l.size,
                "cached": l.cached,
                "inherits": l.inherits,
                "sources": l.sources.iter().map(ToString::to_string).collect::<Vec<_>>(),
                "warnings": l.warnings,
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    })
}

fn run(cli: Cli) -> Result<()> {
    match &cli.cmd {
        Cmd::Convert {
            source,
            source_ref,
            tag,
            base,
            args,
            json,
        } => {
            let platforms = args.platforms()?;
            let source = classify_source(source, source_ref.as_deref())?;
            let tag = match &source {
                Source::Local(path) => {
                    let tag = match tag {
                        Some(t) => t.clone(),
                        None => default_tag(path)?,
                    };
                    kiln_store::check_ref_name(&tag).with_context(|| format!("invalid --tag {}", clean_line(&tag)))?;
                    tag
                }
                Source::Registry(r, _) => reference_tag(tag.as_deref(), r)?,
            };
            let store = open_store(&cli)?;
            let mut opts = args.options();
            if let Some(name) = base {
                let image = load(&store, &resolve_name(&store, name)?)
                    .with_context(|| format!("loading the base {}", clean_line(name)))?;
                opts.base = Some(BaseImage {
                    name: name.clone(),
                    image,
                });
            }
            let out = match &source {
                Source::Local(path) => {
                    let req = LocalRequest {
                        source_ref: source_ref.as_deref(),
                        platforms: &platforms,
                        tag: Some(&tag),
                    };
                    convert_local(&store, path, &req, &opts)?
                }
                Source::Registry(r, client) => {
                    let req = RegistryRequest {
                        platforms: &platforms,
                        tag: Some(&tag),
                    };
                    convert_registry(&store, client, r, &req, &opts).map_err(|e| {
                        if matches!(e, ImageError::KilnRemote(_)) {
                            // Already names the reference and says what to do.
                            return anyhow::Error::from(e);
                        }
                        let hint = registry_error(&e).is_some_and(suggests_a_mistyped_path);
                        anyhow::Error::from(e).context(no_local_path(r, hint))
                    })?
                }
            };
            if args.boot_layers == BootChoice::None {
                eprintln!("{PROVISIONAL_NOTE}");
            } else {
                for c in &out.images {
                    if let Some(note) = boot_note(c) {
                        eprintln!("note: {note}");
                    }
                }
            }
            if *json {
                println!("{}", serde_json::to_string_pretty(&convert_summary(&out, &tag))?);
                return Ok(());
            }
            for c in &out.images {
                let cached = c.layers.iter().filter(|l| l.cached).count();
                print!(
                    "{}  {}  {} layer{} ({cached} cached)",
                    clean_line(&c.platform.to_string()),
                    c.manifest_digest,
                    c.layers.len(),
                    plural(c.layers.len())
                );
                match (&c.base, c.squashed) {
                    (Some(b), _) => {
                        print!(", bottom {} from base {}", b.layers, clean_line(&b.name));
                        if c.squashed > 0 {
                            print!(", bottom {} app layers squashed", c.squashed);
                        }
                    }
                    (None, 0) => {}
                    (None, n) => print!(", bottom {n} squashed"),
                }
                println!();
                for w in c.layers.iter().flat_map(|l| &l.warnings) {
                    eprintln!("warning: {}", clean_line(w));
                }
            }
            if out.layers_downloaded > 0 {
                println!(
                    "downloaded {} layer{} ({})",
                    out.layers_downloaded,
                    plural(out.layers_downloaded),
                    human_size(out.bytes_downloaded)
                );
            }
            println!("{} → {}", clean_line(&tag), out.digest);
        }
        Cmd::Build(args) => build_cmd::build(|| open_store(&cli), args)?,
        Cmd::Pull { reference, tag, json } => {
            let store = open_store(&cli)?;
            let (r, client) = registry(reference)?;
            let tag = reference_tag(tag.as_deref(), &r)?;
            let rep = pull_image(&store, &client, &r, &tag)?;
            if *json {
                let v = json!({"tag": tag, "digest": rep.digest.to_string(), "blobs": rep.blobs, "bytes": rep.bytes, "skipped": rep.skipped});
                println!("{}", serde_json::to_string_pretty(&v)?);
                return Ok(());
            }
            println!(
                "{} → {} ({} blobs, {} downloaded)",
                clean_line(&tag),
                rep.digest,
                rep.blobs,
                human_size(rep.bytes)
            );
        }
        Cmd::Push { name, reference, json } => {
            let store = open_store(&cli)?;
            refuse_snapshot(&store, name, "use `kiln snapshot push`")?;
            let (r, client) = registry(reference)?;
            let rep = push_image(&store, &client, name, &r)?;
            if *json {
                let v = json!({"reference": r.to_string(), "digest": rep.digest.to_string(), "blobs": rep.blobs, "bytes": rep.bytes, "skipped": rep.skipped});
                println!("{}", serde_json::to_string_pretty(&v)?);
                return Ok(());
            }
            println!(
                "{} → {} ({} blobs, {} uploaded, {} already present)",
                rep.digest,
                clean_line(&r.to_string()),
                rep.blobs,
                human_size(rep.bytes),
                rep.skipped
            );
        }
        Cmd::Import {
            from_store,
            name,
            as_name,
        } => {
            let store = open_store(&cli)?;
            let src = Store::open_read_only(from_store)?;
            let as_name = as_name.as_deref().unwrap_or(name);
            kiln_store::check_ref_name(as_name).with_context(|| format!("invalid name {}", clean_line(as_name)))?;
            let r = import_image(&store, &src, name, as_name)?;
            println!(
                "{as_name} → {} ({} blobs, {} copied)",
                r.digest,
                r.blobs_copied,
                human_size(r.bytes_copied)
            );
        }
        Cmd::Inspect { name, json } => {
            let store = open_store(&cli)?;
            refuse_snapshot(&store, name, "use `kiln snapshot inspect`")?;
            let loaded = load(&store, &resolve_name(&store, name)?)?;
            if *json {
                let entries: Vec<_> = loaded
                    .entries
                    .iter()
                    .map(|(p, m)| json!({"platform": p.to_string(), "digest": m.digest.to_string(), "manifest": m.manifest, "config": m.config}))
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &json!({"digest": loaded.digest.to_string(), "index": loaded.is_index, "images": entries})
                    )?
                );
                return Ok(());
            }
            println!("{}{}", loaded.digest, if loaded.is_index { " (index)" } else { "" });
            for (p, m) in &loaded.entries {
                let pr = &m.config.process;
                let list = |v: &[String]| v.iter().map(|s| clean_line(s)).collect::<Vec<_>>().join(" ");
                println!("\n{}  {}", clean_line(&p.to_string()), m.digest);
                println!("  entrypoint: {}", list(&pr.entrypoint));
                println!("  cmd:        {}", list(&pr.cmd));
                println!("  workdir:    {}", clean_line(pr.working_dir.as_deref().unwrap_or("/")));
                println!("  user:       {}", clean_line(pr.user.as_deref().unwrap_or("root")));
                for e in &pr.env {
                    println!("  env:        {}", clean_line(e));
                }
                for s in &m.config.services {
                    let sp = &s.process;
                    let argv: Vec<String> = sp.entrypoint.iter().chain(&sp.cmd).cloned().collect();
                    println!(
                        "  service:    {}  ready {}  stop {}  {}",
                        clean_line(&s.name),
                        clean_line(&s.ready.to_string()),
                        clean_line(s.stop_signal.as_deref().unwrap_or("SIGTERM")),
                        list(&argv)
                    );
                }
                let reference = m
                    .config
                    .source
                    .reference
                    .as_deref()
                    .map(|r| format!(" {}", clean_line(r)))
                    .unwrap_or_default();
                println!(
                    "  source:     {}{reference} (unverified provenance)",
                    m.config.source.manifest_digest
                );
                println!("  boot:       {}", boot_line(&m.config));
                if let Some(b) = &m.config.base {
                    println!(
                        "  base:       {} {} (bottom {} layer{})",
                        clean_line(&b.name),
                        b.manifest_digest,
                        b.layers,
                        plural(b.layers)
                    );
                }
                println!("  layers:");
                for l in &m.manifest.layers {
                    let inherits = if l.annotation(kiln_image::types::ANN_INHERITS).is_some() {
                        "  inherits"
                    } else {
                        ""
                    };
                    println!("    {}  {:>10}{inherits}", l.digest, human_size(l.size));
                }
            }
        }
        Cmd::Ls { json } => {
            let store = open_store(&cli)?;
            let mut rows = Vec::new();
            for (name, digest) in store.refs()? {
                let (kind, platforms, size) = if kiln_snapshot::is_snapshot(&store, &digest) {
                    match kiln_snapshot::load(&store, &digest) {
                        Ok(l) => {
                            let arch = l.config.bundle["arch"].as_str().map_or_else(|| "?".into(), clean_line);
                            ("snapshot", arch, l.stored_size())
                        }
                        Err(e) => ("snapshot", format!("<{}>", clean_line(&e.to_string())), 0),
                    }
                } else {
                    match load(&store, &digest) {
                        Ok(l) => {
                            let ps: Vec<String> = l.entries.iter().map(|(p, _)| clean_line(&p.to_string())).collect();
                            let size: u64 = l
                                .entries
                                .iter()
                                .flat_map(|(_, m)| m.manifest.layers.iter().map(|d| d.size))
                                .sum();
                            ("image", ps.join(","), size)
                        }
                        Err(e) => ("image", format!("<{}>", clean_line(&e.to_string())), 0),
                    }
                };
                rows.push((name, digest, kind, platforms, size));
            }
            if *json {
                let v: Vec<_> = rows
                    .iter()
                    .map(|(n, d, k, p, s)| json!({"name": n, "digest": d.to_string(), "type": k, "platforms": p, "size": s}))
                    .collect();
                println!("{}", serde_json::to_string_pretty(&v)?);
                return Ok(());
            }
            println!("{:<32} {:<19} {:<8} {:<24} SIZE", "NAME", "DIGEST", "TYPE", "PLATFORMS");
            for (n, d, k, p, s) in rows {
                // Names are validated when written, but refs.json may have been edited by hand.
                let n = clean_line(&n);
                println!("{n:<32} {:<19} {k:<8} {p:<24} {}", &d.to_string()[..19], human_size(s));
            }
        }
        Cmd::Rebase {
            old,
            new,
            image,
            tag,
            max_layers,
            json,
        } => {
            kiln_store::check_ref_name(tag).with_context(|| format!("invalid --tag {}", clean_line(tag)))?;
            let store = open_store(&cli)?;
            let req = RebaseRequest {
                old,
                new,
                image,
                tag: Some(tag),
                max_layers: *max_layers,
            };
            let opts = ConvertOptions::default();
            let out = match rebase(&store, &req, &opts) {
                Err(ImageError::RebaseRefused(refusals)) => {
                    // One sanitised line per gate, so image text cannot forge lines.
                    eprintln!("kiln: rebase refused:");
                    for r in &refusals {
                        eprintln!("  - {}", clean_line(&r.to_string()));
                    }
                    bail!("rebase refused by {} gate{}", refusals.len(), plural(refusals.len()));
                }
                r => r?,
            };
            if *json {
                let v = json!({
                    "tag": tag,
                    "digest": out.digest.to_string(),
                    "mediaType": out.media_type,
                    "images": out.images.iter().map(|r| json!({
                        "platform": r.platform.to_string(),
                        "manifest": r.manifest_digest.to_string(),
                        "baseLayers": r.base_layers,
                        "reresolved": r.reresolved,
                        "squashed": r.squashed,
                        "app": r.app.iter().map(|l| json!({
                            "erofs": l.erofs.to_string(),
                            "reused": l.reused,
                            "changed": l.changed(),
                        })).collect::<Vec<_>>(),
                    })).collect::<Vec<_>>(),
                });
                println!("{}", serde_json::to_string_pretty(&v)?);
                return Ok(());
            }
            for r in &out.images {
                let changed = r.app.iter().filter(|l| l.changed()).count();
                println!(
                    "{}  {}  {} base layer{}, {} app layer{} ({changed} changed, {} re-resolved)",
                    clean_line(&r.platform.to_string()),
                    r.manifest_digest,
                    r.base_layers,
                    plural(r.base_layers),
                    r.app.len(),
                    plural(r.app.len()),
                    r.reresolved
                );
                for l in &r.app {
                    println!("  {:<8} {}", if l.changed() { "changed" } else { "reused" }, l.erofs);
                }
            }
            println!("{} → {}", clean_line(tag), out.digest);
        }
        Cmd::Gc => {
            // Source layer tars are not referenced by kiln images, so GC frees them
            // (except those `kiln rebase` re-finalises); a later convert re-verifies
            // them from the source. Pinned kernels and
            // kiln-init stay, so cached runs keep working offline (spec §5.2).
            let r = open_store(&cli)?.gc_with_roots(kiln_image::artifacts::gc_roots)?;
            println!(
                "removed {} blobs ({}) and {} cache entries",
                r.blobs_removed,
                human_size(r.bytes_freed),
                r.cache_entries_removed
            );
        }
        Cmd::Snapshot { cmd } => snapshot_cmd::run(open_store(&cli)?, cmd)?,
        Cmd::Run(_) | Cmd::Exec(_) | Cmd::Restore(_) => unreachable!("handled in main"),
        Cmd::Ps { .. } | Cmd::Logs { .. } | Cmd::Stop { .. } | Cmd::Fork(_) => on_runs(&cli)?,
        Cmd::Bench {
            path,
            args,
            changed_top_bytes,
        } => {
            let report = bench::run(path, &args.platforms()?, &args.options(), *changed_top_bytes)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
    }
    Ok(())
}

/// The error chain joined by `: `, skipping causes their parent already prints.
fn error_message(e: &anyhow::Error) -> String {
    let mut msg = String::new();
    for cause in e.chain() {
        let s = cause.to_string();
        if !msg.contains(&s) {
            if !msg.is_empty() {
                msg.push_str(": ");
            }
            msg.push_str(&s);
        }
    }
    msg
}

/// The single, sanitised stderr line for an error (newlines in image text cannot forge lines).
fn render_error(e: &anyhow::Error) -> String {
    format!("kiln: error: {}", clean_line(&error_message(e)))
}

/// Where `kiln run`'s IMAGE is in `args` (argv, program name first), and whether
/// a `--` follows it; `None` when the subcommand is not `run`. Options are skipped
/// with their values, as `kiln`'s own definition says which take one.
fn find_run_image(args: &[OsString]) -> Option<(Option<usize>, bool)> {
    use clap::CommandFactory;
    let root = Cli::command();
    let run = root.find_subcommand("run")?.clone();
    let takes_value = |long: Option<&str>, short: Option<char>| {
        root.get_arguments().chain(run.get_arguments()).any(|a| {
            ((long.is_some() && a.get_long() == long) || (short.is_some() && a.get_short() == short))
                && a.get_action().takes_values()
        })
    };
    let mut in_run = false;
    let mut i = 1;
    while let Some(arg) = args.get(i) {
        let a = arg.to_string_lossy();
        if a == "--" {
            // `kiln run -- IMAGE ...`: clap takes the rest as positionals already.
            return in_run.then_some((None, true));
        } else if let Some(long) = a.strip_prefix("--") {
            if !long.contains('=') && takes_value(Some(long), None) {
                i += 1;
            }
        } else if a.len() > 1 && a.starts_with('-') {
            // A cluster of short flags; one that takes a value ends it.
            let flags: Vec<char> = a.chars().skip(1).collect();
            for (j, &c) in flags.iter().enumerate() {
                if takes_value(None, Some(c)) {
                    if j + 1 == flags.len() {
                        i += 1;
                    }
                    break;
                }
            }
        } else if !in_run {
            if a != "run" {
                return None;
            }
            in_run = true;
        } else {
            let separated = args.get(i + 1).is_some_and(|n| n == "--");
            return Some((Some(i), separated));
        }
        i += 1;
    }
    in_run.then_some((None, false))
}

/// As `docker run`: every argument after IMAGE is the command's, flags included
/// (clap would take kiln's own flags until the command's first word). A `--` is
/// inserted after IMAGE unless one is there.
fn separate_the_command(mut args: Vec<OsString>) -> Vec<OsString> {
    if let Some((Some(image), false)) = find_run_image(&args)
        && image + 1 < args.len()
    {
        args.insert(image + 1, "--".into());
    }
    args
}

/// The commands that end with a guest's exit code.
#[cfg(target_os = "linux")]
fn in_guest(cli: &Cli) -> Option<Result<u8>> {
    Some(match &cli.cmd {
        Cmd::Run(args) => run_cmd::run(|| open_store(cli), args),
        Cmd::Restore(args) => sandbox_cmd::restore(|| open_store(cli), args),
        Cmd::Exec(args) => sandbox_cmd::exec(args),
        _ => return None,
    })
}

#[cfg(not(target_os = "linux"))]
fn in_guest(cli: &Cli) -> Option<Result<u8>> {
    match &cli.cmd {
        Cmd::Run(args) => Some(run_cmd::run(|| open_store(cli), args)),
        Cmd::Restore(_) | Cmd::Exec(_) => Some(Err(needs_linux())),
        _ => None,
    }
}

/// Live runs, snapshots and their copies need Linux with KVM.
#[cfg(not(target_os = "linux"))]
fn needs_linux() -> anyhow::Error {
    anyhow::anyhow!("this command needs Linux with KVM; on macOS, use it in the Lima VM that kiln run explains")
}

/// The other commands about live runs.
#[cfg(target_os = "linux")]
fn on_runs(cli: &Cli) -> Result<()> {
    match &cli.cmd {
        Cmd::Ps { json } => sandbox_cmd::ps(*json),
        Cmd::Logs { follow, run } => sandbox_cmd::logs(run, *follow),
        Cmd::Stop { time, run } => sandbox_cmd::stop(run, *time),
        Cmd::Fork(args) => sandbox_cmd::fork(&open_store(cli)?, args),
        _ => unreachable!("not about live runs"),
    }
}

#[cfg(not(target_os = "linux"))]
fn on_runs(_: &Cli) -> Result<()> {
    Err(needs_linux())
}

fn main() -> ExitCode {
    // Many-layer images keep a few files open per layer; macOS defaults to 256.
    // Best effort: the hard limit may already be the soft one.
    let _ = rlimit::increase_nofile_limit(u64::MAX);
    let args: Vec<OsString> = std::env::args_os().collect();
    let cli = match Cli::try_parse_from(separate_the_command(args.clone())) {
        Ok(cli) => cli,
        // Help and version exit 0; usage errors of `kiln run` exit 125, as
        // `docker run`'s do; other subcommands keep clap's 2.
        Err(e) if e.exit_code() != 0 && find_run_image(&args).is_some() => {
            let _ = e.print();
            return ExitCode::from(run_cmd::EXIT_ERROR);
        }
        Err(e) => e.exit(),
    };
    // These exit with their command's code, and 125 for kiln's own errors.
    if let Some(done) = in_guest(&cli) {
        return match done {
            Ok(code) => ExitCode::from(code),
            Err(e) => {
                eprintln!("{}", render_error(&e));
                ExitCode::from(run_cmd::EXIT_ERROR)
            }
        };
    }
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{}", render_error(&e));
            match e.is::<build_cmd::Interrupted>() {
                true => ExitCode::from(build_cmd::EXIT_INTERRUPTED),
                false => ExitCode::FAILURE,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_missing_or_refused_images_suggest_a_mistyped_path() {
        let not_found = RegistryError::NotFound {
            what: "manifest",
            url: "u".into(),
            detail: String::new(),
        };
        let unauthorized = RegistryError::Unauthorized {
            url: "u".into(),
            status: 401,
            detail: String::new(),
        };
        let resolve = RegistryError::Resolve {
            host: "h".into(),
            source: std::io::Error::other("no such host"),
        };
        for e in [not_found, unauthorized, resolve] {
            assert!(suggests_a_mistyped_path(&e), "{e}");
            let e = ImageError::Oci(OciError::Registry(e));
            assert!(registry_error(&e).is_some_and(suggests_a_mistyped_path), "{e}");
        }
        assert!(!suggests_a_mistyped_path(&RegistryError::Schema1));
        assert!(registry_error(&ImageError::UnsupportedPlatform("linux/s390x".into())).is_none());
        let r = Reference::parse("php:8.4-cli").unwrap();
        assert_eq!(
            no_local_path(&r, true),
            "docker.io/library/php:8.4-cli (no such local path either)"
        );
        assert_eq!(no_local_path(&r, false), "docker.io/library/php:8.4-cli");
    }

    fn argv(args: &[&str]) -> Vec<OsString> {
        ["kiln"].iter().chain(args).map(OsString::from).collect()
    }

    fn run_cmd_of(args: &[&str]) -> Vec<String> {
        let all: Vec<&str> = ["run"].iter().chain(args).copied().collect();
        let cli = Cli::try_parse_from(separate_the_command(argv(&all))).unwrap();
        match cli.cmd {
            Cmd::Run(r) => r.options().unwrap().cmd,
            _ => unreachable!(),
        }
    }

    /// As `docker run`: everything after IMAGE is the command, a `--` right after
    /// IMAGE only separates it, and a later `--` is the command's own.
    #[test]
    fn the_command_after_the_image() {
        assert_eq!(run_cmd_of(&["img", "a", "--", "b"]), ["a", "--", "b"]);
        assert_eq!(run_cmd_of(&["img", "--", "a", "--", "b"]), ["a", "--", "b"]);
        assert_eq!(run_cmd_of(&["img", "--", "-x"]), ["-x"]);
        assert_eq!(run_cmd_of(&["img", "sh", "-c", "x"]), ["sh", "-c", "x"]);
        // Flags after IMAGE belong to the command, kiln's own included.
        assert_eq!(run_cmd_of(&["img", "-i", "--persist"]), ["-i", "--persist"]);
        assert_eq!(
            run_cmd_of(&["-e", "A=1", "img", "-t", "--net", "-p", "80"]),
            ["-t", "--net", "-p", "80"]
        );
        assert!(run_cmd_of(&["img"]).is_empty());
        assert!(run_cmd_of(&["img", "--"]).is_empty());
    }

    #[test]
    fn the_image_is_found_past_options_and_their_values() {
        let at = |args: &[&str]| find_run_image(&argv(args));
        assert_eq!(at(&["run", "img"]), Some((Some(2), false)));
        assert_eq!(at(&["--store", "/s", "run", "-it", "img", "x"]), Some((Some(5), false)));
        assert_eq!(
            at(&["run", "--vmm", "ch", "-e", "K", "-eK=v", "--cpus=2", "img", "--", "x"]),
            Some((Some(8), true))
        );
        assert_eq!(
            at(&["run", "-ie", "K", "--kernel", "/k", "img"]),
            Some((Some(6), false))
        );
        assert_eq!(at(&["run", "--interactive"]), Some((None, false)));
        assert_eq!(at(&["--store", "run", "ls"]), None);
        assert_eq!(at(&["ls", "run"]), None);
        assert_eq!(at(&["--version"]), None);
        assert_eq!(at(&["run", "--", "img", "-i"]), Some((None, true)));
    }

    #[test]
    fn render_error_is_one_sanitised_line() {
        let e = anyhow::anyhow!("bad path \x1b[31mevil\nkiln: error: forged").context("converting");
        let s = render_error(&e);
        assert!(!s.contains('\x1b'));
        assert!(!s.contains('\n'));
        assert!(s.starts_with("kiln: error: converting: "));
        assert!(s.contains("[31mevil kiln: error: forged"));
    }
}
