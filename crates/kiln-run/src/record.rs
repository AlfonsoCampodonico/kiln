//! `kiln.json`, next to `bundle.json` in a snapshot's bundle: what kiln needs to run the
//! guest again (agent sandbox design §4). A bundle can come from someone else, so what is
//! read here is bounded, parsed strictly and checked, names no host path, and never decides
//! the restored run's network policy.

use std::fs::{DirBuilder, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use kiln_image::artifacts::{self, Fetcher};
use kiln_proto::sanitize::clean_line;
use kiln_proto::{Config, Mode, PROTOCOL_VERSION, SUSPEND_VERSION};
use kiln_store::{Digest, Store};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::options::{Egress, NetOptions};
use crate::prepare::Pins;

pub const FILE: &str = "kiln.json";
pub const VERSION: u32 = 1;
/// The most of it that is read: a `Config` is at most one control frame.
const MAX: u64 = 4 << 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Record {
    pub version: u32,
    /// The control protocol's version that the guest speaks.
    pub protocol: u32,
    /// The image as its run named it, for messages.
    pub image: String,
    /// Its platform manifest's digest.
    pub manifest: String,
    /// `arm64` or `amd64`.
    pub arch: String,
    /// The digest of the init layer, the first disk.
    pub init: String,
    /// The digests of the app layers: the disks after the scratch disk.
    pub layers: Vec<String>,
    /// What the guest was started with.
    pub config: Config,
    /// The network policy its run had, for information; present exactly when it had a network.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net: Option<NetPolicy>,
}

/// `--egress`, as its values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NetPolicy {
    /// `restricted`, `deny-all` or `open`.
    pub egress: String,
    /// The `allow=` exceptions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<String>,
}

impl NetPolicy {
    pub fn of(net: &NetOptions) -> Self {
        Self {
            egress: match net.egress {
                Egress::Restricted => "restricted",
                Egress::DenyAll => "deny-all",
                Egress::Open => "open",
            }
            .into(),
            allow: net.allow.iter().map(|c| format!("{}/{}", c.addr, c.prefix)).collect(),
        }
    }

    /// The `--egress` values that give this policy.
    pub fn values(&self) -> Vec<String> {
        std::iter::once(self.egress.clone())
            .chain(self.allow.iter().map(|c| format!("allow={c}")))
            .collect()
    }

    pub fn describe(&self) -> String {
        self.values().join(", ")
    }
}

fn bad(why: impl std::fmt::Display) -> Error {
    Error::refused(format!("the snapshot's {FILE}: {}", clean_line(&why.to_string())))
}

impl Record {
    /// Writes it into the bundle `dir`.
    pub fn write(&self, dir: &Path) -> std::io::Result<()> {
        let mut o = OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        let mut f = o.open(dir.join(FILE))?;
        f.write_all(&serde_json::to_vec_pretty(self)?)?;
        f.write_all(b"\n")?;
        f.sync_all()
    }

    /// Reads and checks the bundle `dir`'s.
    pub fn read(dir: &Path) -> Result<Self> {
        let mut o = OpenOptions::new();
        o.read(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::custom_flags(
            &mut o,
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
        );
        let file = o.open(dir.join(FILE)).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => Error::refused(format!(
                "{} has no {FILE}: it is not a snapshot that kiln snapshot create took",
                clean_line(&dir.display().to_string())
            )),
            _ => bad(e),
        })?;
        if !file.metadata()?.is_file() {
            return Err(bad("not a regular file"));
        }
        let mut bytes = Vec::new();
        file.take(MAX + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX {
            return Err(bad(format!("over {MAX} bytes")));
        }
        Self::parse(&bytes)
    }

    fn parse(bytes: &[u8]) -> Result<Self> {
        // The version first: a later one may have fields this kiln does not know.
        #[derive(Deserialize)]
        struct Versioned {
            version: u32,
        }
        let v: Versioned = serde_json::from_slice(bytes).map_err(bad)?;
        if v.version != VERSION {
            return Err(bad(format!("version {} (this kiln reads {VERSION})", v.version)));
        }
        let r: Self = serde_json::from_slice(bytes).map_err(bad)?;
        r.check()?;
        Ok(r)
    }

    fn check(&self) -> Result<()> {
        if !(SUSPEND_VERSION..=PROTOCOL_VERSION).contains(&self.protocol) {
            return Err(bad(format!(
                "its guest speaks protocol {} (this kiln restores {SUSPEND_VERSION} to {PROTOCOL_VERSION})",
                self.protocol
            )));
        }
        for d in self.layers.iter().chain([&self.init, &self.manifest]) {
            Digest::parse(d).map_err(bad)?;
        }
        let c = &self.config;
        c.validate().map_err(bad)?;
        if c.mode != Mode::Run
            || c.tty.is_some()
            || c.interactive
            || !c.volumes.is_empty()
            || c.pod_disk.is_some()
            || c.layers as usize != self.layers.len()
        {
            return Err(bad("a config no snapshot is taken of"));
        }
        Ok(())
    }

    /// The init layer's and the app layers' files in the store. A pinned kiln-init's layer
    /// is made when it is missing; anything else must be there.
    pub fn blobs(&self, store: &Store, pins: &dyn Pins, fetcher: &dyn Fetcher) -> Result<(PathBuf, Vec<PathBuf>)> {
        let init = Digest::parse(&self.init).map_err(bad)?;
        if !store.has_blob(&init)
            && let Some(pin) = pins.init(&self.arch)
        {
            let bin = artifacts::ensure(store, &pin, fetcher)?;
            artifacts::init_layer_blob(store, &bin)?;
        }
        if !store.has_blob(&init) {
            return Err(Error::refused(format!(
                "the snapshot's kiln-init layer {init} is neither in the store nor this kiln's: restore it with the \
                 kiln that took it"
            )));
        }
        let mut layers = Vec::new();
        for d in &self.layers {
            let d = Digest::parse(d).map_err(bad)?;
            if !store.has_blob(&d) {
                return Err(Error::refused(format!(
                    "layer {d} of the snapshot's image is not in the store: pull {} first (its manifest was {})",
                    clean_line(&self.image),
                    self.manifest
                )));
            }
            layers.push(store.blob_path(&d));
        }
        Ok((store.blob_path(&init), layers))
    }
}

/// Makes `dir` ready to hold a bundle: created 0700 (true), or already there and empty (false).
pub fn make_dir(dir: &Path) -> std::io::Result<bool> {
    let mut b = DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    match b.create(dir) {
        Ok(()) => return Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    if std::fs::read_dir(dir)?.next().is_some() {
        return Err(std::io::Error::other("the directory is not empty"));
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use kiln_image::artifacts::Pin;
    use kiln_proto::{ExitMethod, Process, Scratch};

    use super::*;
    use crate::prepare::Table;

    fn record(layers: &[Digest]) -> Record {
        let digest = Digest::of(b"x").to_string();
        Record {
            version: VERSION,
            protocol: PROTOCOL_VERSION,
            image: "img".into(),
            manifest: digest.clone(),
            arch: "amd64".into(),
            init: digest,
            layers: layers.iter().map(ToString::to_string).collect(),
            config: Config {
                process: Process {
                    cmd: vec!["sh".into()],
                    ..Process::default()
                },
                stop_signal: 15,
                tty: None,
                interactive: false,
                hostname: "h".into(),
                network: None,
                layers: layers.len() as u32,
                scratch: Scratch { size_bytes: 64 << 20 },
                exit_method: ExitMethod::Reboot,
                shutdown_grace_secs: 10,
                volumes: Vec::new(),
                pod_disk: None,
                services: Vec::new(),
                ready_timeout_ms: None,
                mode: Mode::Run,
                disks: Vec::new(),
                source_date_epoch: None,
            },
            net: Some(NetPolicy {
                egress: "restricted".into(),
                allow: vec!["10.0.0.1/32".into()],
            }),
        }
    }

    #[test]
    fn a_record_survives_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let r = record(&[Digest::of(b"a")]);
        r.write(dir.path()).unwrap();
        assert_eq!(Record::read(dir.path()).unwrap(), r);
        assert!(r.write(dir.path()).is_err(), "never overwritten");
        assert_eq!(r.net.unwrap().describe(), "restricted, allow=10.0.0.1/32");
    }

    #[test]
    fn a_hostile_record_is_refused() {
        let refused = |change: &dyn Fn(&mut serde_json::Value), why: &str| {
            let mut v = serde_json::to_value(record(&[Digest::of(b"a")])).unwrap();
            change(&mut v);
            let e = Record::parse(&serde_json::to_vec(&v).unwrap()).unwrap_err().to_string();
            assert!(e.contains(why), "{e} (expected {why})");
            assert!(!e.contains('\u{1b}'), "{e:?}");
        };
        refused(&|v| v["version"] = 2.into(), "version 2");
        refused(&|v| v["protocol"] = 3.into(), "protocol 3");
        refused(&|v| v["protocol"] = (PROTOCOL_VERSION + 1).into(), "protocol");
        refused(&|v| v["layers"][0] = "../../etc/passwd".into(), "kiln.json");
        refused(&|v| v["init"] = "\u{1b}[31m".into(), "kiln.json");
        refused(&|v| v["layers"] = serde_json::json!([]), "no snapshot");
        refused(&|v| v["config"]["interactive"] = true.into(), "no snapshot");
        refused(&|v| v["config"]["hostname"] = "a b".into(), "hostname");
        refused(&|v| v["path"] = "/etc".into(), "unknown field");
    }

    #[test]
    fn only_a_small_regular_file_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let err = |d: &Path| Record::read(d).unwrap_err().to_string();
        assert!(err(dir.path()).contains("not a snapshot that kiln"));
        let path = dir.path().join(FILE);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/etc/hostname", &path).unwrap();
            assert!(err(dir.path()).contains(FILE));
            std::fs::remove_file(&path).unwrap();
        }
        std::fs::File::create(&path).unwrap().set_len(MAX + 1).unwrap();
        assert!(err(dir.path()).contains("over"));
    }

    struct NoFetch;

    impl Fetcher for NoFetch {
        fn fetch(&self, _: &Pin, _: &Store) -> kiln_image::Result<()> {
            panic!("nothing is pinned")
        }
    }

    #[test]
    fn a_missing_layer_names_the_image_to_pull() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let (a, b) = (store.put_bytes(b"a").unwrap(), Digest::of(b"b"));
        let mut r = record(&[a.clone(), b.clone()]);
        let blobs = |r: &Record| r.blobs(&store, &Table(&[]), &NoFetch).map_err(|e| e.to_string());
        assert!(blobs(&r).unwrap_err().contains("kiln-init"));
        r.init = store.put_bytes(b"init").unwrap().to_string();
        let e = blobs(&r).unwrap_err();
        assert!(e.contains(&b.to_string()) && e.contains("pull img"), "{e}");
        store.put_bytes(b"b").unwrap();
        let (init, layers) = blobs(&r).unwrap();
        assert_eq!(std::fs::read(init).unwrap(), b"init");
        assert_eq!(layers, [store.blob_path(&a), store.blob_path(&b)]);
    }
}
