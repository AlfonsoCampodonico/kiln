//! Assembling a root in init's own mount namespace, for a build step ([`super::build`])
//! or a pod's container ([`super::pod`]): detached filesystems, and [`Mounts`], which
//! attaches them at paths resolved inside the root (`RESOLVE_IN_ROOT`), so that an
//! image's symlinks cannot lead a mount out of it.

use std::ffi::CString;
use std::os::fd::{AsRawFd, OwnedFd};

use rustix::fs::{AtFlags, FileType, Mode, OFlags, ResolveFlags};
use rustix::io::Errno;
use rustix::mount::{
    FsMountFlags, FsOpenFlags, FsPickFlags, MountAttrFlags, MountFlags, MoveMountFlags, OpenTreeFlags, UnmountFlags,
};

use crate::error::{Context, Failure, Result};

/// `/proc` paths a step may read but not write (runc's `readonlyPaths`).
pub const PROC_READONLY: [&str; 5] = ["/proc/sys", "/proc/sysrq-trigger", "/proc/irq", "/proc/bus", "/proc/fs"];

/// `/proc` paths a step sees empty (runc's `maskedPaths`, those procfs has).
pub const PROC_MASKED: [&str; 8] = [
    "/proc/kcore",
    "/proc/keys",
    "/proc/timer_list",
    "/proc/sched_debug",
    "/proc/acpi",
    "/proc/scsi",
    "/proc/latency_stats",
    "/proc/timer_stats",
];

/// A detached copy of init's mount at `path`.
pub fn clone_tree(path: &str) -> Result<OwnedFd> {
    rustix::mount::open_tree(
        rustix::fs::CWD,
        path,
        OpenTreeFlags::OPEN_TREE_CLONE | OpenTreeFlags::OPEN_TREE_CLOEXEC,
    )
    .context(format!("clone the mount of {path}"))
}

/// A new detached filesystem.
pub fn new_fs(fstype: &str, source: Option<&str>, opts: &[(&str, &str)], flags: &[&str], ro: bool) -> Result<OwnedFd> {
    let what = format!("mount {fstype}{}", source.map(|s| format!(" {s}")).unwrap_or_default());
    let fs = rustix::mount::fsopen(fstype, FsOpenFlags::FSOPEN_CLOEXEC).context(&what)?;
    if let Some(s) = source {
        rustix::mount::fsconfig_set_string(&fs, "source", s).context(&what)?;
    }
    for (k, v) in opts {
        rustix::mount::fsconfig_set_string(&fs, *k, *v).context(format!("{what}: {k}={v}"))?;
    }
    for f in flags.iter().copied().chain(ro.then_some("ro")) {
        rustix::mount::fsconfig_set_flag(&fs, f).context(format!("{what}: {f}"))?;
    }
    rustix::mount::fsconfig_create(&fs).context(&what)?;
    let mut attrs = MountAttrFlags::MOUNT_ATTR_NOSUID | MountAttrFlags::MOUNT_ATTR_NODEV;
    if ro {
        attrs |= MountAttrFlags::MOUNT_ATTR_RDONLY;
    }
    if fstype == "devpts" {
        attrs = MountAttrFlags::MOUNT_ATTR_NOSUID | MountAttrFlags::MOUNT_ATTR_NOEXEC;
    }
    rustix::mount::fsmount(&fs, FsMountFlags::FSMOUNT_CLOEXEC, attrs).context(&what)
}

/// The character devices a step's `/dev` holds (ruling 1): no block devices,
/// so not the output disk or a layer disk, whatever the step's uid.
const DEVICES: [(&str, u32, u32); 6] = [
    ("null", 1, 3),
    ("zero", 1, 5),
    ("full", 1, 7),
    ("random", 1, 8),
    ("urandom", 1, 9),
    ("tty", 5, 0),
];

/// A step's `/dev`: a small tmpfs with [`DEVICES`], `pts` and `shm` (mounted
/// over next), `ptmx` and the `fd`, `stdin`, `stdout` and `stderr` links. A build
/// step's is read-only; a pod's container may add files (not devices) to its own.
pub fn minimal_dev(read_only: bool) -> Result<OwnedFd> {
    let what = "mount /dev";
    let fs = rustix::mount::fsopen("tmpfs", FsOpenFlags::FSOPEN_CLOEXEC).context(what)?;
    for (k, v) in [("mode", "0755"), ("size", "64k"), ("nr_inodes", "64")] {
        rustix::mount::fsconfig_set_string(&fs, k, v).context(format!("{what}: {k}={v}"))?;
    }
    rustix::mount::fsconfig_create(&fs).context(what)?;
    let dev = rustix::mount::fsmount(
        &fs,
        FsMountFlags::FSMOUNT_CLOEXEC,
        MountAttrFlags::MOUNT_ATTR_NOSUID | MountAttrFlags::MOUNT_ATTR_NOEXEC,
    )
    .context(what)?;
    for (name, major, minor) in DEVICES {
        rustix::fs::mknodat(
            &dev,
            name,
            FileType::CharacterDevice,
            Mode::from_raw_mode(0o666),
            rustix::fs::makedev(major, minor),
        )
        .context(format!("mknod /dev/{name}"))?;
        // mknod applies init's umask.
        rustix::fs::chmodat(&dev, name, Mode::from_raw_mode(0o666), AtFlags::empty())
            .context(format!("chmod /dev/{name}"))?;
    }
    for dir in ["pts", "shm"] {
        rustix::fs::mkdirat(&dev, dir, Mode::from_raw_mode(0o755)).context(format!("mkdir /dev/{dir}"))?;
    }
    for (name, target) in [
        ("ptmx", "pts/ptmx"),
        ("fd", "/proc/self/fd"),
        ("stdin", "/proc/self/fd/0"),
        ("stdout", "/proc/self/fd/1"),
        ("stderr", "/proc/self/fd/2"),
    ] {
        rustix::fs::symlinkat(target, &dev, name).context(format!("symlink /dev/{name}"))?;
    }
    if !read_only {
        return Ok(dev);
    }
    // Populated: read-only from now on (the superblock, private to this step;
    // rustix has no mount_setattr), so no step can add a node to it. `pts` and
    // `shm` are mounts of their own over it.
    let fs = rustix::mount::fspick(&dev, "", FsPickFlags::FSPICK_EMPTY_PATH | FsPickFlags::FSPICK_CLOEXEC)
        .context("reopen /dev")?;
    rustix::mount::fsconfig_set_flag(&fs, "ro").context("make /dev read-only")?;
    rustix::mount::fsconfig_reconfigure(&fs).context("make /dev read-only")?;
    Ok(dev)
}

/// The step's mounts and the mount points created for them.
pub struct Mounts {
    root: OwnedFd,
    /// Created mount points: parent, name, whether a directory.
    stubs: Vec<(OwnedFd, CString, bool)>,
    /// Attached mounts, each fd on its mount's root.
    attached: Vec<OwnedFd>,
}

impl Mounts {
    /// Mounts under `root`, a directory of init's.
    pub fn new(root: &str) -> Result<Self> {
        let root = rustix::fs::open(root, OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())
            .context(format!("open {root}"))?;
        Ok(Self {
            root,
            stubs: Vec::new(),
            attached: Vec::new(),
        })
    }

    pub fn resolve(&self, rel: &str, extra: ResolveFlags) -> rustix::io::Result<OwnedFd> {
        let rel = if rel.is_empty() { "." } else { rel };
        rustix::fs::openat2(
            &self.root,
            rel,
            OFlags::PATH | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::IN_ROOT | ResolveFlags::NO_MAGICLINKS | extra,
        )
    }

    /// The contents of the file `path` in the root, or nothing if there is none.
    pub fn read(&self, path: &str) -> Result<String> {
        let opened = rustix::fs::openat2(
            &self.root,
            path.trim_start_matches('/'),
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
            ResolveFlags::IN_ROOT | ResolveFlags::NO_MAGICLINKS,
        );
        let mut bytes = Vec::new();
        match opened {
            Ok(fd) => {
                std::io::Read::read_to_end(&mut std::fs::File::from(fd), &mut bytes).context(format!("read {path}"))?;
            }
            Err(Errno::NOENT) => {}
            Err(e) => return Err(e).context(format!("open {path}")),
        }
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Whether `path` in the root is a regular file or absent, with no symlink on the way.
    pub fn plain(&self, path: &str) -> Result<bool> {
        match self.resolve(path.trim_start_matches('/'), ResolveFlags::NO_SYMLINKS) {
            Ok(fd) => {
                Ok(rustix::fs::fstat(&fd).is_ok_and(|st| FileType::from_raw_mode(st.st_mode) == FileType::RegularFile))
            }
            Err(Errno::NOENT) => Ok(true),
            Err(Errno::LOOP | Errno::NOTDIR) => Ok(false),
            Err(e) => Err(e).context(format!("look up {path}")),
        }
    }

    /// An `O_PATH` descriptor of `path` in the root, a directory or a regular
    /// file, created (and recorded as a stub) when missing.
    pub fn target(&mut self, path: &str, dir: bool) -> Result<OwnedFd> {
        let comps: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
        let mut parent = self.resolve("", ResolveFlags::empty()).context("open the root")?;
        for (i, c) in comps.iter().enumerate() {
            let last = i + 1 == comps.len();
            let prefix = comps[..=i].join("/");
            match self.resolve(&prefix, ResolveFlags::empty()) {
                Ok(fd) => parent = fd,
                Err(Errno::NOENT) => {
                    let as_dir = !last || dir;
                    if as_dir {
                        rustix::fs::mkdirat(&parent, *c, Mode::from_raw_mode(0o755))
                    } else {
                        rustix::fs::openat(
                            &parent,
                            *c,
                            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                            Mode::from_raw_mode(0o644),
                        )
                        .map(drop)
                    }
                    .context(format!("create the mount point {path}"))?;
                    let name = CString::new(*c).expect("no NUL in targets");
                    let fd = rustix::fs::openat(
                        &parent,
                        *c,
                        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                        Mode::empty(),
                    )
                    .context(format!("open the mount point {path}"))?;
                    self.stubs.push((parent, name, as_dir));
                    parent = fd;
                }
                Err(e) => return Err(e).context(format!("look up {path}")),
            }
        }
        let ty = rustix::fs::fstat(&parent)
            .map(|st| FileType::from_raw_mode(st.st_mode))
            .context(format!("stat {path}"))?;
        let want = if dir {
            FileType::Directory
        } else {
            FileType::RegularFile
        };
        if ty != want {
            return Err(Failure::msg(format!(
                "the mount point {path} is not a {}",
                if dir { "directory" } else { "regular file" }
            )));
        }
        Ok(parent)
    }

    pub fn attach(&mut self, mnt: OwnedFd, path: &str, dir: bool) -> Result<()> {
        let target = self.target(path, dir)?;
        self.attach_at(mnt, &target, path)
    }

    /// Moves `mnt` onto `target` (what [`Self::target`] returned for `path`).
    pub fn attach_at(&mut self, mnt: OwnedFd, target: &OwnedFd, path: &str) -> Result<()> {
        rustix::mount::move_mount(
            &mnt,
            "",
            target,
            "",
            MoveMountFlags::MOVE_MOUNT_F_EMPTY_PATH | MoveMountFlags::MOVE_MOUNT_T_EMPTY_PATH,
        )
        .context(format!("mount on {path}"))?;
        self.attached.push(mnt);
        Ok(())
    }

    /// Hardens the step's `/proc` as runc does: `PROC_READONLY` paths are bound
    /// onto themselves read-only, as non-recursive clones so a submount cannot
    /// come through writable (a uid-0 step without `CAP_SYS_ADMIN` could
    /// otherwise write `kernel.core_pattern` or `kernel.modprobe`, which the
    /// kernel runs as root in init's mount namespace, where the output disk is
    /// visible), and `PROC_MASKED` paths are covered by `/dev/null` (files) or an
    /// empty read-only tmpfs (directories). Paths the kernel lacks are skipped;
    /// any other failure fails the step's setup. Every mount is torn down with
    /// the step's others. This runs in init before the fork, so the pre-exec
    /// hook stays allocation-free.
    pub fn protect_proc(&mut self) -> Result<()> {
        let flags = MountFlags::BIND | MountFlags::RDONLY | MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC;
        for path in PROC_READONLY {
            let Some(is_dir) = self.proc_kind(path)? else { continue };
            let tree = rustix::mount::open_tree(
                rustix::fs::CWD,
                path,
                OpenTreeFlags::OPEN_TREE_CLONE | OpenTreeFlags::OPEN_TREE_CLOEXEC,
            )
            .context(format!("bind {path}"))?;
            self.attach(tree, path, is_dir)?;
            let mnt = self
                .attached
                .last()
                .map(|m| m.as_raw_fd())
                .ok_or_else(|| Failure::msg("no mount"))?;
            rustix::mount::mount_remount(format!("/proc/self/fd/{mnt}").as_str(), flags, "")
                .context(format!("make {path} read-only"))?;
        }
        for path in PROC_MASKED {
            let Some(is_dir) = self.proc_kind(path)? else { continue };
            let cover = if is_dir {
                new_fs("tmpfs", None, &[("mode", "0555"), ("size", "4k")], &[], true)?
            } else {
                clone_tree("/dev/null")?
            };
            self.attach(cover, path, is_dir)?;
        }
        Ok(())
    }

    /// Whether `path` exists in the root, and if so whether it is a directory.
    fn proc_kind(&self, path: &str) -> Result<Option<bool>> {
        match self.resolve(path.trim_start_matches('/'), ResolveFlags::NO_SYMLINKS) {
            Ok(fd) => {
                let ty = rustix::fs::fstat(&fd)
                    .map(|st| FileType::from_raw_mode(st.st_mode))
                    .context(format!("stat {path}"))?;
                Ok(Some(ty == FileType::Directory))
            }
            Err(Errno::NOENT) => Ok(None),
            Err(e) => Err(e).context(format!("look up {path}")),
        }
    }

    /// Detaches the mounts (last first), then removes the stubs (last first);
    /// a stub the step put something in stays, as its own change.
    pub fn teardown(mut self) {
        for m in self.attached.drain(..).rev() {
            let path = format!("/proc/self/fd/{}", m.as_raw_fd());
            if let Err(e) = rustix::mount::unmount(path.as_str(), UnmountFlags::DETACH) {
                eprintln!("kiln-init: detach a mount: {e}");
            }
        }
        for (parent, name, dir) in self.stubs.drain(..).rev() {
            let flags = if dir { AtFlags::REMOVEDIR } else { AtFlags::empty() };
            let _ = rustix::fs::unlinkat(&parent, name.as_c_str(), flags);
        }
    }
}
