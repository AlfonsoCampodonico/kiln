//! Reading a pod's volumes for its guest (kiln-shim exec and volumes design §5.2). The
//! shim reads them as root, since kubelet often makes their files `0400` root, so it
//! reads only what kubelet wrote: a files volume's directory under the pod's
//! `volumes/kubernetes.io~<plugin>/`, walked without following a link, taking regular
//! files and directories only, within the generation limits (threat V-1, V-2). Volumes of
//! other plugins are not read here: they are served to the guest while the container runs
//! (`kiln-share`), and this module only decides that the host path is the pod's.

use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use kiln_proto::{
    MAX_VOLUME_BYTES, MAX_VOLUME_FILES, Volume, VolumeFile, VolumeKind, check_generation, check_relative_path,
};

use crate::error::{Error, Result};
use crate::mounts::{Delivery, FILES_PLUGINS, Source};

/// kubelet's link to a files volume's current generation.
pub const DATA: &str = "..data";
/// The most bytes of files across a container's volumes (they travel in its worker's plan).
pub const MAX_TOTAL_BYTES: u64 = 32 << 20;

/// The volumes of one container, as the guest gets them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Resolved {
    pub volumes: Vec<Volume>,
    /// The files volumes' content, by index in `volumes`.
    pub files: Vec<FilesVolume>,
    /// What to serve for the `Share` volumes, by index in `volumes`.
    pub shares: Vec<SharedPath>,
}

/// A host path served to the guest; its volume's `share` is a placeholder until then.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedPath {
    pub index: u32,
    pub path: PathBuf,
    /// One regular file, and not a directory.
    pub file: bool,
    pub read_only: bool,
}

/// What of the host decides how a volume is delivered.
pub struct Host<'a> {
    pub tmpfs: TmpfsSize<'a>,
    /// `/proc/self/mountinfo`.
    pub mounts: &'a str,
}

/// One files volume's content, and where to look for its updates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilesVolume {
    pub index: u32,
    /// The directory kubelet updates (`None`: a `subPath` file, which kubelet never updates).
    pub dir: Option<PathBuf>,
    /// The `..data` target the content was read from.
    pub generation: String,
    pub files: Vec<VolumeFile>,
}

/// How the host sees a directory's filesystem: a tmpfs's size, or `None` when it is not
/// a tmpfs.
pub type TmpfsSize<'a> = &'a dyn Fn(&Path) -> Option<u64>;

fn refused(what: impl std::fmt::Display) -> Error {
    Error::invalid(format!("kiln cannot deliver {what}"))
}

/// The placeholder for a share's id.
const UNSHARED: u32 = 1;

/// Resolves a container's volumes, reading the files volumes' content.
pub fn resolve(volumes: &[Delivery], host: &Host<'_>) -> Result<Resolved> {
    let mut out = Resolved::default();
    let mut total = 0u64;
    for Delivery {
        path: dest,
        source,
        read_only,
    } in volumes
    {
        let index = out.volumes.len() as u32;
        let mut share = |path: &Path, read_only: bool| -> Result<VolumeKind> {
            let t = std::fs::symlink_metadata(path)
                .map_err(|e| refused(format!("{dest}: {}: {e}", path.display())))?
                .file_type();
            if !t.is_dir() && !t.is_file() {
                return Err(refused(format!(
                    "{dest}: {} is neither a directory nor a regular file",
                    path.display()
                )));
            }
            out.shares.push(SharedPath {
                index,
                path: path.to_path_buf(),
                file: t.is_file(),
                read_only,
            });
            Ok(VolumeKind::Share {
                share: UNSHARED,
                file: t.is_file(),
            })
        };
        let kind = match source {
            Source::Files(dir) => {
                let (generation, files) = read_files(dir)?;
                total += files.iter().map(|f| f.data.len() as u64).sum::<u64>();
                out.files.push(FilesVolume {
                    index,
                    dir: Some(dir.clone()),
                    generation,
                    files,
                });
                VolumeKind::Files { file: false }
            }
            Source::SubPath { pod, volume, source } => match subpath(pod, volume, source, dest, host)? {
                SubPath::File(file) => {
                    total += file.data.len() as u64;
                    out.files.push(FilesVolume {
                        index,
                        dir: None,
                        generation: String::new(),
                        files: vec![file],
                    });
                    VolumeKind::Files { file: true }
                }
                SubPath::EmptyDir(sub) => VolumeKind::EmptyDir {
                    name: volume.clone(),
                    sub_path: Some(sub),
                },
                SubPath::Shared { read_only: always } => share(source, *read_only || always)?,
            },
            Source::EmptyDir { name, dir } => match (host.tmpfs)(dir) {
                Some(size) => VolumeKind::Tmpfs {
                    size_bytes: Some(size),
                    name: Some(name.clone()),
                },
                None => VolumeKind::EmptyDir {
                    name: name.clone(),
                    sub_path: None,
                },
            },
            Source::Tmpfs { size } => VolumeKind::Tmpfs {
                size_bytes: *size,
                name: None,
            },
            Source::Share(path) => share(path, *read_only)?,
        };
        let v = Volume {
            path: dest.clone(),
            kind,
            read_only: *read_only,
        };
        v.validate()
            .map_err(|e| refused(format!("the volume at {dest}: {e}")))?;
        out.volumes.push(v);
    }
    if out.volumes.len() > kiln_proto::MAX_VOLUMES {
        return Err(refused(format!(
            "{} volumes (at most {})",
            out.volumes.len(),
            kiln_proto::MAX_VOLUMES
        )));
    }
    if total > MAX_TOTAL_BYTES {
        return Err(refused(format!(
            "{total} bytes of volume files (at most {MAX_TOTAL_BYTES} per container)"
        )));
    }
    Ok(out)
}

/// The target of a files volume's `..data`, when it has kubelet's layout: one name
/// starting with `..`.
pub fn generation(dir: &Path) -> Result<Option<String>> {
    match std::fs::symlink_metadata(dir.join(DATA)) {
        Ok(m) if m.file_type().is_symlink() => {
            let target = std::fs::read_link(dir.join(DATA))?;
            let target = target.to_str().unwrap_or("");
            if !target.starts_with("..") || target.contains('/') || target == ".." {
                return Err(refused(format!("{}: ..data points at {target:?}", dir.display())));
            }
            Ok(Some(target.to_string()))
        }
        Ok(_) => Err(refused(format!("{}: ..data is not a link", dir.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// A files volume's current files and their generation: the `..data` generation's
/// directory, or (without kubelet's layout) the directory itself.
pub fn read_files(dir: &Path) -> Result<(String, Vec<VolumeFile>)> {
    let generation = generation(dir)?;
    let root = match &generation {
        Some(g) => dir.join(g),
        None => dir.to_path_buf(),
    };
    let mut files = Vec::new();
    walk(&root, "", &mut files, &mut 0)?;
    check_generation(&files).map_err(|e| refused(format!("{}: {e}", dir.display())))?;
    Ok((generation.unwrap_or_default(), files))
}

fn walk(dir: &Path, rel: &str, out: &mut Vec<VolumeFile>, bytes: &mut u64) -> Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<std::io::Result<_>>()?;
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name();
        let name = name
            .to_str()
            .ok_or_else(|| refused(format!("a file name in {} that is not UTF-8", dir.display())))?;
        let path = if rel.is_empty() {
            name.to_string()
        } else {
            format!("{rel}/{name}")
        };
        check_relative_path("volume", &path).map_err(|e| refused(e.to_string()))?;
        let t = e.file_type()?;
        if t.is_dir() {
            walk(&e.path(), &path, out, bytes)?;
        } else if t.is_file() {
            if out.len() >= MAX_VOLUME_FILES {
                return Err(refused(format!("{}: over {MAX_VOLUME_FILES} files", dir.display())));
            }
            let file = read_file(&e.path(), path, MAX_VOLUME_BYTES - *bytes)?;
            *bytes += file.data.len() as u64;
            out.push(file);
        } else {
            return Err(refused(format!(
                "{}: {path} is not a regular file or directory",
                dir.display()
            )));
        }
    }
    Ok(())
}

/// One regular file, opened without following a link and without blocking (a FIFO),
/// read up to `max` bytes.
fn read_file(path: &Path, name: String, max: u64) -> Result<VolumeFile> {
    use rustix::fs::{Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let f = std::fs::File::from(
        rustix::fs::open(path, flags, Mode::empty()).map_err(|e| refused(format!("{}: {e}", path.display())))?,
    );
    let m = f.metadata()?;
    if !m.is_file() {
        return Err(refused(format!("{}: not a regular file", path.display())));
    }
    if m.len() > max {
        return Err(refused(format!(
            "{}: over the {MAX_VOLUME_BYTES}-byte limit of a volume",
            path.display()
        )));
    }
    let mut data = Vec::new();
    f.take(max + 1).read_to_end(&mut data)?;
    if data.len() as u64 > max {
        return Err(refused(format!(
            "{}: over the {MAX_VOLUME_BYTES}-byte limit of a volume",
            path.display()
        )));
    }
    Ok(VolumeFile {
        path: name,
        mode: m.mode() & 0o7777,
        uid: m.uid(),
        gid: m.gid(),
        data,
    })
}

enum SubPath {
    File(VolumeFile),
    /// A directory of an `emptyDir`, which lives in the guest: its path there.
    EmptyDir(String),
    Shared {
        read_only: bool,
    },
}

/// One line of `mountinfo`.
struct Mounted {
    device: String,
    /// The part of the filesystem that is mounted.
    root: PathBuf,
    at: PathBuf,
}

fn mounted(mountinfo: &str) -> impl DoubleEndedIterator<Item = Mounted> {
    // Spaces and the like are octal escapes.
    let path = |s: &str| -> PathBuf {
        use std::os::unix::ffi::OsStringExt;
        let (mut out, mut b) = (Vec::new(), s.as_bytes());
        while let Some((&c, rest)) = b.split_first() {
            let code = (c == b'\\')
                .then(|| rest.get(..3).and_then(|d| std::str::from_utf8(d).ok()))
                .flatten()
                .and_then(|d| u8::from_str_radix(d, 8).ok());
            match code {
                Some(n) => (out, b) = ([out, vec![n]].concat(), &rest[3..]),
                None => {
                    out.push(c);
                    b = rest;
                }
            }
        }
        std::ffi::OsString::from_vec(out).into()
    };
    mountinfo.lines().filter_map(move |l| {
        let mut f = l.split(' ').skip(2);
        Some(Mounted {
            device: f.next()?.into(),
            root: path(f.next()?),
            at: path(f.next()?),
        })
    })
}

/// How a `subPath` mount is delivered. kubelet binds the part of the volume at `source`,
/// so the mount table says what it is a part of: a volume of the pod's, or something the
/// pod may not have (a hostPath's subPath looks the same otherwise).
fn subpath(pod: &Path, volume: &str, source: &Path, dest: &str, host: &Host<'_>) -> Result<SubPath> {
    let volumes = pod.join("volumes");
    let has = |plugin: &str| {
        std::fs::symlink_metadata(volumes.join(format!("kubernetes.io~{plugin}")).join(volume))
            .is_ok_and(|m| m.is_dir())
    };
    if FILES_PLUGINS.iter().any(|p| has(p)) {
        let name = Path::new(dest)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| check_relative_path("volume", n).is_ok())
            .unwrap_or("file")
            .to_string();
        return match std::fs::symlink_metadata(source) {
            Ok(m) if m.is_file() => read_file(source, name, MAX_VOLUME_BYTES).map(SubPath::File),
            Ok(_) => Ok(SubPath::Shared { read_only: true }),
            Err(e) => Err(refused(format!("{dest}: {e}"))),
        };
    }
    let part = mounted(host.mounts)
        .rfind(|m| m.at == source)
        .ok_or_else(|| refused(format!("{dest}: {} is not a mount", source.display())))?;
    if has("empty-dir") {
        // The volume's directory on the node's disk, from the filesystem's root.
        let uid = pod.file_name().unwrap_or_default().to_string_lossy();
        let dir = format!("/{uid}/volumes/kubernetes.io~empty-dir/{volume}/");
        return part
            .root
            .to_str()
            .and_then(|r| r.split_once(&dir))
            .map(|(_, sub)| SubPath::EmptyDir(sub.into()))
            .ok_or_else(|| {
                refused(format!(
                    "{dest}: a subPath of the memory-backed emptyDir {volume} (one on disk works)"
                ))
            });
    }
    let of_the_pod = mounted(host.mounts)
        .any(|m| m.at.starts_with(&volumes) && m.device == part.device && part.root.starts_with(&m.root));
    if !of_the_pod {
        return Err(refused(format!(
            "{dest}: a subPath of volume {volume}, which is not a volume mounted for the pod (hostPath volumes are \
             not supported)"
        )));
    }
    Ok(SubPath::Shared { read_only: false })
}

/// The host's view of an `emptyDir`: kubelet mounts a tmpfs for `medium: Memory`, sized to
/// its `sizeLimit` (or the node's allocatable memory).
#[cfg(target_os = "linux")]
pub fn host_tmpfs(dir: &Path) -> Option<u64> {
    const TMPFS_MAGIC: i64 = 0x0102_1994;
    let st = rustix::fs::statfs(dir).ok()?;
    #[allow(clippy::unnecessary_cast)]
    let (kind, blocks, bsize) = (st.f_type as i64, st.f_blocks as u64, st.f_bsize as u64);
    (kind == TMPFS_MAGIC).then(|| blocks.saturating_mul(bsize))
}

#[cfg(not(target_os = "linux"))]
pub fn host_tmpfs(_dir: &Path) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    /// A files volume laid out as kubelet's atomic writer does.
    fn kubelet_volume(dir: &Path, generation: &str, files: &[(&str, &str)]) {
        let g = dir.join(generation);
        for (path, data) in files {
            let p = g.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, data).unwrap();
            let top = path.split('/').next().unwrap();
            let _ = symlink(Path::new(DATA).join(top), dir.join(top));
        }
        let tmp = dir.join("..data_tmp");
        symlink(generation, &tmp).unwrap();
        std::fs::rename(&tmp, dir.join(DATA)).unwrap();
    }

    #[test]
    fn reads_the_current_generation() {
        let d = tempfile::tempdir().unwrap();
        kubelet_volume(
            d.path(),
            "..2026_10_30_10_00_00.1",
            &[("app.conf", "v1"), ("tls/key", "k")],
        );
        std::fs::set_permissions(
            d.path().join("..2026_10_30_10_00_00.1/tls/key"),
            std::fs::Permissions::from_mode(0o400),
        )
        .unwrap();
        std::fs::set_permissions(
            d.path().join("..2026_10_30_10_00_00.1/app.conf"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let (g, files) = read_files(d.path()).unwrap();
        assert_eq!(g, "..2026_10_30_10_00_00.1");
        let names: Vec<_> = files
            .iter()
            .map(|f| (f.path.as_str(), f.data.as_slice(), f.mode))
            .collect();
        assert_eq!(names, [("app.conf", &b"v1"[..], 0o644), ("tls/key", &b"k"[..], 0o400)]);
        // kubelet's update: a new generation and a swap of ..data.
        kubelet_volume(d.path(), "..2026_10_30_10_01_00.2", &[("app.conf", "v2")]);
        assert_eq!(
            generation(d.path()).unwrap().as_deref(),
            Some("..2026_10_30_10_01_00.2")
        );
        let (_, files) = read_files(d.path()).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].data, b"v2");
    }

    #[test]
    fn a_plain_directory_is_read_as_is() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("namespace"), "default").unwrap();
        let (g, files) = read_files(d.path()).unwrap();
        assert_eq!((g.as_str(), files.len()), ("", 1));
    }

    #[test]
    fn links_fifos_and_bad_data_links_are_refused() {
        let d = tempfile::tempdir().unwrap();
        kubelet_volume(d.path(), "..g", &[("a", "1")]);
        symlink("/etc/shadow", d.path().join("..g/evil")).unwrap();
        assert!(read_files(d.path()).is_err(), "a link inside the generation");

        let d = tempfile::tempdir().unwrap();
        symlink("../../etc", d.path().join(DATA)).unwrap();
        assert!(read_files(d.path()).is_err(), "..data pointing out");

        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("big"), vec![0u8; (MAX_VOLUME_BYTES + 1) as usize]).unwrap();
        assert!(read_files(d.path()).is_err(), "too big");
    }

    fn at(path: &str, source: Source) -> Delivery {
        Delivery {
            path: path.into(),
            source,
            read_only: false,
        }
    }

    #[test]
    fn resolve_sorts_volumes_into_kinds() {
        let pods = tempfile::tempdir().unwrap();
        let pod = pods.path().join("uid");
        let cfg = pod.join("volumes/kubernetes.io~configmap/cfg");
        std::fs::create_dir_all(&cfg).unwrap();
        kubelet_volume(&cfg, "..g1", &[("nginx.conf", "server {}")]);
        let sub = pod.join("volume-subpaths/cfg/web/0");
        std::fs::create_dir_all(sub.parent().unwrap()).unwrap();
        std::fs::write(&sub, "server {}").unwrap();
        let empty_dir = |name: &str| {
            let dir = pod.join("volumes/kubernetes.io~empty-dir").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        };
        let mem = empty_dir("mem");
        let csi = pod.join("volumes/kubernetes.io~csi/pv/mount");
        std::fs::create_dir_all(&csi).unwrap();
        let log = pod.join("log");
        std::fs::write(&log, "").unwrap();
        let mut vols = vec![
            at("/etc/cfg", Source::Files(cfg.clone())),
            at(
                "/etc/nginx/nginx.conf",
                Source::SubPath {
                    pod: pod.clone(),
                    volume: "cfg".into(),
                    source: sub,
                },
            ),
            at(
                "/cache",
                Source::EmptyDir {
                    name: "cache".into(),
                    dir: empty_dir("cache"),
                },
            ),
            at(
                "/mem",
                Source::EmptyDir {
                    name: "mem".into(),
                    dir: mem.clone(),
                },
            ),
            at("/run", Source::Tmpfs { size: Some(1 << 20) }),
            at("/data", Source::Share(csi.clone())),
            at("/dev/termination-log", Source::Share(log.clone())),
        ];
        vols[5].read_only = true;
        let host = Host {
            tmpfs: &|p: &Path| (p == mem).then_some(64u64 << 20),
            mounts: "",
        };
        let r = resolve(&vols, &host).unwrap();
        let kinds: Vec<_> = r.volumes.iter().map(|v| v.kind.clone()).collect();
        assert_eq!(
            kinds,
            [
                VolumeKind::Files { file: false },
                VolumeKind::Files { file: true },
                VolumeKind::EmptyDir {
                    name: "cache".into(),
                    sub_path: None
                },
                VolumeKind::Tmpfs {
                    size_bytes: Some(64 << 20),
                    name: Some("mem".into())
                },
                VolumeKind::Tmpfs {
                    size_bytes: Some(1 << 20),
                    name: None
                },
                VolumeKind::Share {
                    share: UNSHARED,
                    file: false
                },
                VolumeKind::Share {
                    share: UNSHARED,
                    file: true
                },
            ]
        );
        assert_eq!(r.files.len(), 2);
        assert_eq!((r.files[0].index, r.files[0].dir.as_deref()), (0, Some(cfg.as_path())));
        assert_eq!(r.files[1].files[0].path, "nginx.conf");
        assert_eq!(r.files[1].dir, None);
        let shares: Vec<_> = r
            .shares
            .iter()
            .map(|s| (s.index, &s.path, s.file, s.read_only))
            .collect();
        assert_eq!(shares, [(5, &csi, false, true), (6, &log, true, false)]);
        assert!(r.volumes[5].read_only && !r.volumes[6].read_only);
        // Only directories and files: nothing of a volume's own device or socket.
        let fifo = at("/x", Source::Share("/dev/null".into()));
        assert!(resolve(&[fifo], &host).is_err());
    }

    #[test]
    fn subpaths_are_parts_of_the_pods_own_volumes() {
        let pods = tempfile::tempdir().unwrap();
        let pod = pods.path().join("uid");
        for v in ["empty-dir/e", "empty-dir/mem", "secret/s"] {
            std::fs::create_dir_all(pod.join(format!("volumes/kubernetes.io~{v}"))).unwrap();
        }
        let subs = pod.join("volume-subpaths/x");
        std::fs::create_dir_all(subs.join("dir")).unwrap();
        std::fs::write(subs.join("file"), "x").unwrap();
        let resolve = |volume: &str, name: &str, device: &str, root: &str| {
            let mounts = format!(
                "20 1 0:5 / / rw - ext4 /dev/a rw\n\
                 30 20 0:9 /vol/1 {p}/volumes/kubernetes.io~csi/pv/mount rw shared:1 - xfs /dev/b rw\n\
                 40 20 0:7 / {p}/volumes/kubernetes.io~empty-dir/mem rw - tmpfs tmpfs rw\n\
                 50 20 {device} {root} {p}/volume-subpaths/x/{name} rw - x x rw\n",
                p = pod.display()
            );
            let v = Source::SubPath {
                pod: pod.clone(),
                volume: volume.into(),
                source: subs.join(name),
            };
            super::resolve(
                &[at("/x", v)],
                &Host {
                    tmpfs: &|_| None,
                    mounts: &mounts,
                },
            )
        };
        // Of a CSI volume, by the volume's mount.
        for (name, file) in [("dir", false), ("file", true)] {
            let r = resolve("data", name, "0:9", "/vol/1/a\\040b").unwrap();
            assert_eq!((r.shares[0].file, r.shares[0].read_only), (file, false));
        }
        // Of the node's own filesystem (a hostPath), or another volume on the same device.
        assert!(resolve("data", "dir", "0:5", "/etc").is_err());
        assert!(resolve("data", "dir", "0:9", "/vol/10").is_err());
        // Of an emptyDir on disk, which lives in the guest: the same part of it there.
        let root = "/lib/kubelet/pods/uid/volumes/kubernetes.io~empty-dir/e/a\\040b/c";
        assert_eq!(
            resolve("e", "dir", "0:5", root).unwrap().volumes[0].kind,
            VolumeKind::EmptyDir {
                name: "e".into(),
                sub_path: Some("a b/c".into())
            }
        );
        assert!(resolve("e", "dir", "0:5", &root.replace("/uid/", "/other/")).is_err());
        assert!(resolve("mem", "dir", "0:7", "/sub").is_err());
        // Of a Secret: a file is copied, a directory served read-only.
        assert_eq!(
            resolve("s", "file", "0:5", "/x").unwrap().volumes[0].kind,
            VolumeKind::Files { file: true }
        );
        assert!(resolve("s", "dir", "0:5", "/x").unwrap().shares[0].read_only);
    }
}
