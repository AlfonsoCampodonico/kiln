//! A share: a passthrough filesystem over a host directory, or a flat read-only directory
//! of given files. Every node the guest knows holds an `O_PATH` descriptor, so an inode
//! number is not reused while the guest has it, and an operation reopens that descriptor
//! rather than walking a path again.

use std::collections::HashMap;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rustix::fs::{
    AtFlags, FallocateFlags, FileType, Mode, OFlags, RawDir, RenameFlags, SeekFrom, Stat, Timespec, Timestamps,
    XattrFlags,
};
use rustix::io::Errno;
use rustix::process::{Gid, Uid};
use rustix::thread::{CapabilitySet, capabilities, set_capabilities, set_thread_res_gid, set_thread_res_uid};

use crate::abi::{self, Fields, Header, Reply, fattr, op};

type Result<T> = std::result::Result<T, Errno>;

/// `UTIME_NOW` and `UTIME_OMIT`.
const UTIME_NOW: i64 = 0x3fff_ffff;
const UTIME_OMIT: i64 = 0x3fff_fffe;
/// Handles one share may have open at once.
const MAX_HANDLES: usize = 1 << 18;
/// How long the guest may trust a volume's names and attributes: others may change it.
const VOLUME_TTL: u64 = 1;
/// The same for files that never change (image layers).
const IMMUTABLE_TTL: u64 = 86_400;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Options {
    pub read_only: bool,
    /// The files never change: the guest may cache them.
    pub immutable: bool,
}

struct Node {
    /// `None` for the root of a share of files.
    fd: Option<OwnedFd>,
    kind: FileType,
    key: (u64, u64),
}

#[derive(Default)]
struct Nodes {
    by_id: HashMap<u64, (Arc<Node>, u64)>,
    by_key: HashMap<(u64, u64), u64>,
    next: u64,
}

enum Handle {
    File(OwnedFd),
    Dir(Mutex<OwnedFd>),
    /// The root of a share of files.
    Names,
}

pub struct Share {
    /// Prefix of a descriptor's path: `/proc/self/fd/`, or empty when that is the working
    /// directory (the server's sandbox has no `/proc`).
    proc: &'static str,
    options: Options,
    files: Vec<OwnedFd>,
    nodes: Mutex<Nodes>,
    handles: Mutex<HashMap<u64, Arc<Handle>>>,
    next_handle: AtomicU64,
    /// The server may change its threads' ids (it is root).
    root: bool,
}

fn error(e: io::Error) -> Errno {
    e.raw_os_error().map_or(Errno::IO, Errno::from_raw_os_error)
}

fn short<T>(v: Option<T>) -> Result<T> {
    v.ok_or(Errno::INVAL)
}

/// The calling thread acts as the request's user, so that what it creates belongs to them
/// and a network filesystem sees who asks. Capabilities stay (the server sets
/// `SECBIT_NO_SETUID_FIXUP`): the guest's kernel has checked permissions.
struct Identity;

impl Identity {
    fn take(share: &Share, h: &Header) -> Result<Option<Identity>> {
        if !share.root || (h.uid == 0 && h.gid == 0) {
            return Ok(None);
        }
        if h.uid == u32::MAX || h.gid == u32::MAX {
            return Err(Errno::INVAL);
        }
        set_thread_res_gid(None, Gid::from_raw(h.gid), None)?;
        let identity = Identity;
        set_thread_res_uid(None, Uid::from_raw(h.uid), None)?;
        Ok(Some(identity))
    }
}

impl Drop for Identity {
    fn drop(&mut self) {
        let back = set_thread_res_uid(None, Uid::ROOT, None).and_then(|()| set_thread_res_gid(None, Gid::ROOT, None));
        if back.is_err() {
            // Real and saved ids are root's: this cannot fail, and going on as someone
            // else would be worse than ending.
            std::process::abort();
        }
    }
}

/// Runs `f` without `CAP_FSETID`, so that the kernel drops set-user-ID bits as it does for
/// a user's own write.
fn killing_suid<T>(kill: bool, f: impl FnOnce() -> Result<T>) -> Result<T> {
    if !kill {
        return f();
    }
    let sets = capabilities(None)?;
    if !sets.effective.contains(CapabilitySet::FSETID) {
        return f();
    }
    let mut without = sets;
    without.effective.remove(CapabilitySet::FSETID);
    set_capabilities(None, without)?;
    let r = f();
    if set_capabilities(None, sets).is_err() {
        std::process::abort();
    }
    r
}

impl Share {
    /// A share of the directory `root` refers to (any descriptor of it).
    pub fn directory(root: OwnedFd, options: Options) -> io::Result<Share> {
        let st = rustix::fs::fstat(&root)?;
        let kind = FileType::from_raw_mode(st.st_mode);
        if kind != FileType::Directory {
            return Err(Errno::NOTDIR.into());
        }
        Ok(Self::new(Some(root), (st.st_dev, st.st_ino), Vec::new(), options))
    }

    /// A share whose root holds the regular files `0`, `1`, … in the order given.
    pub fn files(files: Vec<OwnedFd>, options: Options) -> io::Result<Share> {
        for f in &files {
            if FileType::from_raw_mode(rustix::fs::fstat(f)?.st_mode) != FileType::RegularFile {
                return Err(io::Error::other("a shared file is not a regular file"));
            }
        }
        Ok(Self::new(None, (u64::MAX, u64::MAX), files, options))
    }

    fn new(root: Option<OwnedFd>, key: (u64, u64), files: Vec<OwnedFd>, options: Options) -> Share {
        let node = Arc::new(Node {
            fd: root,
            kind: FileType::Directory,
            key,
        });
        let nodes = Nodes {
            by_id: HashMap::from([(abi::ROOT_ID, (node, 1))]),
            by_key: HashMap::from([(key, abi::ROOT_ID)]),
            next: abi::ROOT_ID + 1,
        };
        Share {
            proc: "/proc/self/fd/",
            options,
            files,
            nodes: Mutex::new(nodes),
            handles: Mutex::default(),
            next_handle: AtomicU64::new(1),
            root: rustix::process::geteuid().is_root(),
        }
    }

    pub(crate) fn proc_is_cwd(mut self) -> Share {
        self.proc = "";
        self
    }

    fn node(&self, id: u64) -> Result<Arc<Node>> {
        let nodes = self.nodes.lock().unwrap();
        nodes.by_id.get(&id).map(|(n, _)| n.clone()).ok_or(Errno::NOENT)
    }

    fn path(&self, fd: &OwnedFd) -> String {
        format!("{}{}", self.proc, fd.as_raw_fd())
    }

    fn forget(&self, id: u64, count: u64) {
        if id == abi::ROOT_ID {
            return;
        }
        let mut nodes = self.nodes.lock().unwrap();
        let Some((node, n)) = nodes.by_id.get_mut(&id) else {
            return;
        };
        *n = n.saturating_sub(count);
        if *n == 0 {
            let key = node.key;
            nodes.by_id.remove(&id);
            nodes.by_key.remove(&key);
        }
    }

    /// Records that the guest knows the file `fd` refers to, and returns its node.
    fn remember(&self, fd: OwnedFd) -> Result<(u64, Stat)> {
        let st = rustix::fs::fstat(&fd)?;
        let key = (st.st_dev, st.st_ino);
        let mut nodes = self.nodes.lock().unwrap();
        if let Some(&id) = nodes.by_key.get(&key) {
            if let Some((_, n)) = nodes.by_id.get_mut(&id) {
                *n += 1;
            }
            return Ok((id, st));
        }
        let id = nodes.next;
        nodes.next += 1;
        let node = Arc::new(Node {
            fd: Some(fd),
            kind: FileType::from_raw_mode(st.st_mode),
            key,
        });
        nodes.by_id.insert(id, (node, 1));
        nodes.by_key.insert(key, id);
        Ok((id, st))
    }

    fn lookup(&self, parent: &Node, name: &[u8]) -> Result<(u64, Stat)> {
        let fd = match &parent.fd {
            Some(dir) => rustix::fs::openat(
                dir,
                name,
                OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?,
            None => {
                let n = std::str::from_utf8(name).ok().and_then(|s| s.parse::<usize>().ok());
                let file = n
                    .filter(|n| n.to_string().as_bytes() == name)
                    .and_then(|n| self.files.get(n));
                rustix::io::fcntl_dupfd_cloexec(file.ok_or(Errno::NOENT)?, 0)?
            }
        };
        self.remember(fd)
    }

    fn ttl(&self) -> u64 {
        if self.options.immutable {
            IMMUTABLE_TTL
        } else {
            VOLUME_TTL
        }
    }

    fn entry(&self, out: &mut Reply, id: u64, st: &Stat) {
        out.u64(id).u64(0).u64(self.ttl()).u64(self.ttl()).u32(0).u32(0);
        attr(out, st);
    }

    fn entry_reply(&self, (id, st): (u64, Stat)) -> Vec<u8> {
        let mut out = Reply::default();
        self.entry(&mut out, id, &st);
        out.0
    }

    fn attr_reply(&self, st: &Stat) -> Vec<u8> {
        let mut out = Reply::default();
        out.u64(self.ttl()).u32(0).u32(0);
        attr(&mut out, st);
        out.0
    }

    fn stat(&self, node: &Node) -> Result<Stat> {
        match &node.fd {
            Some(fd) => rustix::fs::fstat(fd),
            None => {
                let mut st = rustix::fs::fstat(self.files.first().ok_or(Errno::NOENT)?)?;
                st.st_mode = 0o040555;
                st.st_ino = u64::MAX;
                st.st_size = 0;
                st.st_blocks = 0;
                st.st_nlink = 2;
                st.st_rdev = 0;
                (st.st_uid, st.st_gid) = (0, 0);
                Ok(st)
            }
        }
    }

    fn handle(&self, fh: u64) -> Result<Arc<Handle>> {
        self.handles.lock().unwrap().get(&fh).cloned().ok_or(Errno::BADF)
    }

    fn with_file<T>(&self, fh: u64, f: impl FnOnce(&OwnedFd) -> Result<T>) -> Result<T> {
        match &*self.handle(fh)? {
            Handle::File(fd) => f(fd),
            _ => Err(Errno::BADF),
        }
    }

    fn add_handle(&self, h: Handle) -> Result<u64> {
        let mut handles = self.handles.lock().unwrap();
        if handles.len() >= MAX_HANDLES {
            return Err(Errno::NFILE);
        }
        let fh = self.next_handle.fetch_add(1, Ordering::Relaxed);
        handles.insert(fh, Arc::new(h));
        Ok(fh)
    }

    fn open_reply(&self, out: &mut Reply, fh: u64) {
        let flags = if self.options.immutable { abi::KEEP_CACHE } else { 0 };
        out.u64(fh).u32(flags).u32(0);
    }

    /// Opens a regular file of the share, with the flags a guest may choose.
    fn open_file(&self, node: &Node, flags: u32, kill: bool) -> Result<OwnedFd> {
        // Never a device, a FIFO or a socket: those are the guest's own.
        if node.kind != FileType::RegularFile {
            return Err(if node.kind == FileType::Directory {
                Errno::ISDIR
            } else {
                Errno::NXIO
            });
        }
        let fd = node.fd.as_ref().ok_or(Errno::ISDIR)?;
        let flags = OFlags::from_bits_retain(flags);
        let access = flags & OFlags::ACCMODE;
        if self.options.read_only && (access != OFlags::RDONLY || flags.contains(OFlags::TRUNC)) {
            return Err(Errno::ROFS);
        }
        let kept = OFlags::APPEND | OFlags::SYNC | OFlags::from_bits_retain(0o10000) | OFlags::TRUNC;
        killing_suid(kill, || {
            rustix::fs::open(
                self.path(fd),
                access | (flags & kept) | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY,
                Mode::empty(),
            )
        })
    }

    fn writable(&self) -> Result<()> {
        if self.options.read_only {
            return Err(Errno::ROFS);
        }
        Ok(())
    }

    /// The directory an operation changes.
    fn parent(&self, id: u64) -> Result<Arc<Node>> {
        self.writable()?;
        let node = self.node(id)?;
        if node.fd.is_none() {
            return Err(Errno::ROFS);
        }
        Ok(node)
    }

    /// Answers one request; `Ok(None)` for those that have no reply.
    pub(crate) fn handle_request(&self, h: &Header, body: &[u8]) -> Result<Option<Vec<u8>>> {
        let mut f = Fields(body);
        match h.opcode {
            op::FORGET => {
                self.forget(h.node, f.u64().unwrap_or(0));
                return Ok(None);
            }
            op::BATCH_FORGET => {
                let count = f.u32().unwrap_or(0);
                f.u32();
                for _ in 0..count {
                    let (Some(id), Some(n)) = (f.u64(), f.u64()) else { break };
                    self.forget(id, n);
                }
                return Ok(None);
            }
            op::INTERRUPT => return Ok(None),
            op::RELEASE | op::RELEASEDIR => {
                self.handles.lock().unwrap().remove(&short(f.u64())?);
                return Ok(Some(Vec::new()));
            }
            op::READ => return self.read(&mut f).map(Some),
            op::WRITE => return self.write(&mut f).map(Some),
            _ => {}
        }
        let _identity = Identity::take(self, h)?;
        let reply = match h.opcode {
            op::LOOKUP => {
                let parent = self.node(h.node)?;
                self.entry_reply(self.lookup(&parent, short(f.name())?)?)
            }
            op::GETATTR => {
                let flags = short(f.u32())?;
                f.u32();
                let fh = short(f.u64())?;
                if flags & abi::GETATTR_FH != 0
                    && let Ok(st) = self.with_file(fh, |fd| rustix::fs::fstat(fd))
                {
                    self.attr_reply(&st)
                } else {
                    self.attr_reply(&self.stat(&*self.node(h.node)?)?)
                }
            }
            op::SETATTR => self.setattr(h.node, &mut f)?,
            op::READLINK => {
                let node = self.node(h.node)?;
                let fd = node.fd.as_ref().ok_or(Errno::INVAL)?;
                rustix::fs::readlinkat(fd, "", Vec::new())?.into_bytes()
            }
            op::SYMLINK => {
                let dir = self.parent(h.node)?;
                let name = short(f.name())?;
                let target = short(f.cstr())?;
                rustix::fs::symlinkat(target, dir.fd.as_ref().ok_or(Errno::ROFS)?, name)?;
                self.entry_reply(self.lookup(&dir, name)?)
            }
            op::MKNOD => {
                let dir = self.parent(h.node)?;
                let mode = short(f.u32())?;
                short(f.bytes(12))?;
                let name = short(f.name())?;
                let kind = FileType::from_raw_mode(mode);
                // A device on a host volume would be the host's.
                if matches!(kind, FileType::CharacterDevice | FileType::BlockDevice) {
                    return Err(Errno::PERM);
                }
                let fd = dir.fd.as_ref().ok_or(Errno::ROFS)?;
                rustix::fs::mknodat(fd, name, kind, Mode::from_raw_mode(mode & 0o7777), 0)?;
                self.entry_reply(self.lookup(&dir, name)?)
            }
            op::MKDIR => {
                let dir = self.parent(h.node)?;
                let mode = short(f.u32())?;
                f.u32();
                let name = short(f.name())?;
                let fd = dir.fd.as_ref().ok_or(Errno::ROFS)?;
                rustix::fs::mkdirat(fd, name, Mode::from_raw_mode(mode & 0o7777))?;
                self.entry_reply(self.lookup(&dir, name)?)
            }
            op::UNLINK | op::RMDIR => {
                let dir = self.parent(h.node)?;
                let flags = if h.opcode == op::RMDIR {
                    AtFlags::REMOVEDIR
                } else {
                    AtFlags::empty()
                };
                rustix::fs::unlinkat(dir.fd.as_ref().ok_or(Errno::ROFS)?, short(f.name())?, flags)?;
                Vec::new()
            }
            op::RENAME | op::RENAME2 => {
                let from = self.parent(h.node)?;
                let to = self.parent(short(f.u64())?)?;
                let flags = if h.opcode == op::RENAME2 {
                    let flags = short(f.u32())?;
                    f.u32();
                    RenameFlags::from_bits_retain(flags)
                } else {
                    RenameFlags::empty()
                };
                if !(RenameFlags::NOREPLACE | RenameFlags::EXCHANGE).contains(flags) {
                    return Err(Errno::INVAL);
                }
                let (old, new) = (short(f.name())?, short(f.name())?);
                let (from, to) = (from.fd.as_ref().ok_or(Errno::ROFS)?, to.fd.as_ref().ok_or(Errno::ROFS)?);
                rustix::fs::renameat_with(from, old, to, new, flags)?;
                Vec::new()
            }
            op::LINK => {
                let dir = self.parent(h.node)?;
                let node = self.node(short(f.u64())?)?;
                let name = short(f.name())?;
                rustix::fs::linkat(
                    rustix::fs::CWD,
                    self.path(node.fd.as_ref().ok_or(Errno::PERM)?),
                    dir.fd.as_ref().ok_or(Errno::ROFS)?,
                    name,
                    AtFlags::SYMLINK_FOLLOW,
                )?;
                self.entry_reply(self.lookup(&dir, name)?)
            }
            op::OPEN => {
                let node = self.node(h.node)?;
                let (flags, fuse) = (short(f.u32())?, short(f.u32())?);
                let fd = self.open_file(&node, flags, fuse & abi::OPEN_KILL_SUIDGID != 0)?;
                let mut out = Reply::default();
                self.open_reply(&mut out, self.add_handle(Handle::File(fd))?);
                out.0
            }
            op::CREATE => self.create(h.node, &mut f)?,
            op::STATFS => {
                let node = self.node(h.node)?;
                let fd = node.fd.as_ref().or(self.files.first()).ok_or(Errno::NOENT)?;
                let st = rustix::fs::fstatvfs(fd)?;
                let mut out = Reply::default();
                out.u64(st.f_blocks)
                    .u64(st.f_bfree)
                    .u64(st.f_bavail)
                    .u64(st.f_files)
                    .u64(st.f_ffree)
                    .u32(st.f_bsize as u32)
                    .u32(st.f_namemax as u32)
                    .u32(st.f_frsize as u32)
                    .bytes(&[0; 28]);
                out.0
            }
            // Closing a duplicate runs the filesystem's own flush: on NFS, close-to-open
            // consistency depends on it.
            op::FLUSH => {
                self.with_file(short(f.u64())?, |fd| {
                    drop(rustix::io::fcntl_dupfd_cloexec(fd, 0)?);
                    Ok(())
                })?;
                Vec::new()
            }
            op::FSYNC | op::FSYNCDIR => {
                let fh = short(f.u64())?;
                let data = short(f.u32())? & abi::FSYNC_DATA != 0;
                let sync = |fd: &OwnedFd| {
                    if data {
                        rustix::fs::fdatasync(fd)
                    } else {
                        rustix::fs::fsync(fd)
                    }
                };
                match &*self.handle(fh)? {
                    Handle::File(fd) => sync(fd)?,
                    Handle::Dir(fd) => sync(&fd.lock().unwrap())?,
                    Handle::Names => {}
                }
                Vec::new()
            }
            op::SETXATTR | op::GETXATTR | op::LISTXATTR | op::REMOVEXATTR => self.xattr(h, &mut f)?,
            op::OPENDIR => {
                let node = self.node(h.node)?;
                let handle = match &node.fd {
                    None => Handle::Names,
                    Some(_) if node.kind != FileType::Directory => return Err(Errno::NOTDIR),
                    Some(fd) => Handle::Dir(Mutex::new(rustix::fs::openat(
                        fd,
                        ".",
                        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                        Mode::empty(),
                    )?)),
                };
                let mut out = Reply::default();
                self.open_reply(&mut out, self.add_handle(handle)?);
                out.0
            }
            op::READDIR | op::READDIRPLUS => self.readdir(h, &mut f)?,
            op::FALLOCATE => {
                self.writable()?;
                let (fh, offset, len) = (short(f.u64())?, short(f.u64())?, short(f.u64())?);
                let mode = FallocateFlags::from_bits_retain(short(f.u32())?);
                self.with_file(fh, |fd| rustix::fs::fallocate(fd, mode, offset, len))?;
                Vec::new()
            }
            op::LSEEK => {
                let (fh, offset, whence) = (short(f.u64())?, short(f.u64())?, short(f.u32())?);
                let to = match whence {
                    3 => SeekFrom::Data(offset),
                    4 => SeekFrom::Hole(offset),
                    _ => return Err(Errno::INVAL),
                };
                let at = self.with_file(fh, |fd| rustix::fs::seek(fd, to))?;
                at.to_le_bytes().to_vec()
            }
            op::DESTROY => Vec::new(),
            _ => return Err(Errno::NOSYS),
        };
        Ok(Some(reply))
    }

    fn read(&self, f: &mut Fields<'_>) -> Result<Vec<u8>> {
        let (fh, offset, size) = (short(f.u64())?, short(f.u64())?, short(f.u32())?);
        if size > abi::MAX_IO {
            return Err(Errno::INVAL);
        }
        self.with_file(fh, |fd| {
            let mut data = vec![0u8; size as usize];
            let mut done = 0;
            while done < data.len() {
                match rustix::io::pread(fd, &mut data[done..], offset + done as u64) {
                    Ok(0) => break,
                    Ok(n) => done += n,
                    Err(Errno::INTR) => {}
                    Err(e) if done == 0 => return Err(e),
                    Err(_) => break,
                }
            }
            data.truncate(done);
            Ok(data)
        })
    }

    fn write(&self, f: &mut Fields<'_>) -> Result<Vec<u8>> {
        self.writable()?;
        let (fh, offset, size) = (short(f.u64())?, short(f.u64())?, short(f.u32())?);
        let fuse = short(f.u32())?;
        short(f.bytes(16))?;
        let data = short(f.bytes(size as usize))?;
        let n = self.with_file(fh, |fd| {
            killing_suid(fuse & abi::WRITE_KILL_SUIDGID != 0, || {
                let mut done = 0;
                while done < data.len() {
                    match rustix::io::pwrite(fd, &data[done..], offset + done as u64) {
                        Ok(0) => break,
                        Ok(n) => done += n,
                        Err(Errno::INTR) => {}
                        Err(e) if done == 0 => return Err(e),
                        Err(_) => break,
                    }
                }
                Ok(done)
            })
        })?;
        let mut out = Reply::default();
        out.u32(n as u32).u32(0);
        Ok(out.0)
    }

    fn create(&self, parent: u64, f: &mut Fields<'_>) -> Result<Vec<u8>> {
        let dir = self.parent(parent)?;
        let (flags, mode, _umask, fuse) = (short(f.u32())?, short(f.u32())?, short(f.u32())?, short(f.u32())?);
        let name = short(f.name())?;
        let open = OFlags::from_bits_retain(flags);
        let kept = open & (OFlags::ACCMODE | OFlags::APPEND | OFlags::SYNC);
        // Only a file this makes is opened by its name; one that exists goes through the
        // checks of an open.
        let made = rustix::fs::openat(
            dir.fd.as_ref().ok_or(Errno::ROFS)?,
            name,
            kept | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(mode & 0o7777),
        );
        let (entry, fd) = match made {
            Ok(fd) => (self.lookup(&dir, name)?, fd),
            Err(Errno::EXIST) if !open.contains(OFlags::EXCL) => {
                let entry = self.lookup(&dir, name)?;
                let opened = self
                    .node(entry.0)
                    .and_then(|n| self.open_file(&n, flags, fuse & abi::OPEN_KILL_SUIDGID != 0));
                match opened {
                    Ok(fd) => (entry, fd),
                    Err(e) => {
                        self.forget(entry.0, 1);
                        return Err(e);
                    }
                }
            }
            Err(e) => return Err(e),
        };
        let fh = self
            .add_handle(Handle::File(fd))
            .inspect_err(|_| self.forget(entry.0, 1))?;
        let mut out = Reply::default();
        self.entry(&mut out, entry.0, &entry.1);
        self.open_reply(&mut out, fh);
        Ok(out.0)
    }

    fn setattr(&self, id: u64, f: &mut Fields<'_>) -> Result<Vec<u8>> {
        self.writable()?;
        let node = self.node(id)?;
        let fd = node.fd.as_ref().ok_or(Errno::ROFS)?;
        let valid = short(f.u32())?;
        f.u32();
        let (fh, size, _owner) = (short(f.u64())?, short(f.u64())?, short(f.u64())?);
        let (atime, mtime, _ctime) = (short(f.u64())?, short(f.u64())?, short(f.u64())?);
        let (atime_ns, mtime_ns, _ctime_ns) = (short(f.u32())?, short(f.u32())?, short(f.u32())?);
        let mode = short(f.u32())?;
        f.u32();
        let (uid, gid) = (short(f.u32())?, short(f.u32())?);
        if valid & (fattr::UID | fattr::GID) != 0 {
            let id = |bit, v: u32| match valid & bit != 0 {
                true if v == u32::MAX => Err(Errno::INVAL),
                set => Ok(set.then_some(v)),
            };
            rustix::fs::chownat(
                fd,
                "",
                id(fattr::UID, uid)?.map(Uid::from_raw),
                id(fattr::GID, gid)?.map(Gid::from_raw),
                AtFlags::EMPTY_PATH,
            )?;
        }
        if valid & fattr::SIZE != 0 {
            let kill = valid & fattr::KILL_SUIDGID != 0;
            let truncate = |fd: &OwnedFd| killing_suid(kill, || rustix::fs::ftruncate(fd, size));
            if valid & fattr::FH != 0 {
                self.with_file(fh, truncate)?;
            } else {
                truncate(&self.open_file(&node, OFlags::WRONLY.bits(), kill)?)?;
            }
        }
        if valid & fattr::MODE != 0 {
            if node.kind == FileType::Symlink {
                return Err(Errno::OPNOTSUPP);
            }
            rustix::fs::chmod(self.path(fd), Mode::from_raw_mode(mode & 0o7777))?;
        }
        if valid & (fattr::ATIME | fattr::MTIME) != 0 {
            let time = |set, now, sec: u64, ns: u32| {
                let nsec = match (valid & set != 0, valid & now != 0) {
                    (false, _) => UTIME_OMIT,
                    (true, true) => UTIME_NOW,
                    (true, false) => i64::from(ns.min(999_999_999)),
                };
                Timespec {
                    tv_sec: sec as i64,
                    tv_nsec: nsec,
                }
            };
            let times = Timestamps {
                last_access: time(fattr::ATIME, fattr::ATIME_NOW, atime, atime_ns),
                last_modification: time(fattr::MTIME, fattr::MTIME_NOW, mtime, mtime_ns),
            };
            rustix::fs::utimensat(rustix::fs::CWD, self.path(fd), &times, AtFlags::empty())?;
        }
        Ok(self.attr_reply(&rustix::fs::fstat(fd)?))
    }

    fn xattr(&self, h: &Header, f: &mut Fields<'_>) -> Result<Vec<u8>> {
        let node = self.node(h.node)?;
        let fd = node.fd.as_ref().ok_or(Errno::OPNOTSUPP)?;
        let path = self.path(fd);
        // The host's labels and trusted attributes are not the guest's.
        let allowed = |name: &[u8]| {
            if name.starts_with(b"user.") || name == b"security.capability" {
                Ok(())
            } else {
                Err(Errno::OPNOTSUPP)
            }
        };
        if h.opcode == op::REMOVEXATTR {
            self.writable()?;
            let name = short(f.cstr())?;
            allowed(name)?;
            rustix::fs::removexattr(path, name)?;
            return Ok(Vec::new());
        }
        let size = short(f.u32())? as usize;
        let flags = short(f.u32())?;
        if size > 64 << 10 {
            return Err(Errno::TOOBIG);
        }
        if h.opcode == op::SETXATTR {
            self.writable()?;
            let name = short(f.cstr())?;
            allowed(name)?;
            rustix::fs::setxattr(path, name, short(f.bytes(size))?, XattrFlags::from_bits_retain(flags))?;
            return Ok(Vec::new());
        }
        let mut value = vec![0u8; size];
        let n = if h.opcode == op::GETXATTR {
            let name = short(f.cstr())?;
            allowed(name)?;
            rustix::fs::getxattr(path, name, &mut value[..])?
        } else {
            rustix::fs::listxattr(path, &mut value[..])?
        };
        if size == 0 {
            let mut out = Reply::default();
            out.u32(n as u32).u32(0);
            return Ok(out.0);
        }
        value.truncate(n);
        Ok(value)
    }

    fn readdir(&self, h: &Header, f: &mut Fields<'_>) -> Result<Vec<u8>> {
        let (fh, offset, size) = (short(f.u64())?, short(f.u64())?, short(f.u32())?);
        let size = size.min(abi::MAX_IO) as usize;
        let plus = h.opcode == op::READDIRPLUS;
        let node = self.node(h.node)?;
        let mut out = Reply::default();
        // Whether the entry fitted.
        let mut push = |name: &[u8], ino: u64, next: u64, kind: FileType| {
            let fixed = abi::DIRENT + if plus { abi::ENTRY_OUT } else { 0 };
            let len = abi::padded(fixed + name.len());
            if out.0.len() + len > size {
                return false;
            }
            let end = out.0.len() + len;
            if plus {
                let entry = match name {
                    b"." | b".." => None,
                    _ => self.lookup(&node, name).ok(),
                };
                match entry {
                    Some((id, st)) => self.entry(&mut out, id, &st),
                    // Node 0: the guest looks the name up itself.
                    None => drop(out.bytes(&[0; abi::ENTRY_OUT])),
                }
            }
            out.u64(ino)
                .u64(next)
                .u32(name.len() as u32)
                .u32(kind.as_raw_mode() >> 12)
                .bytes(name);
            out.0.resize(end, 0);
            true
        };
        match &*self.handle(fh)? {
            Handle::File(_) => return Err(Errno::NOTDIR),
            Handle::Names => {
                for n in offset..self.files.len() as u64 {
                    if !push(n.to_string().as_bytes(), n + 2, n + 1, FileType::RegularFile) {
                        break;
                    }
                }
            }
            Handle::Dir(fd) => {
                let fd = fd.lock().unwrap();
                rustix::fs::seek(&*fd, SeekFrom::Start(offset))?;
                let mut buf = vec![MaybeUninit::uninit(); size.clamp(4 << 10, 64 << 10)];
                let mut dir = RawDir::new(fd.as_fd(), &mut buf);
                while let Some(e) = dir.next() {
                    let e = e?;
                    if !push(e.file_name().to_bytes(), e.ino(), e.next_entry_cookie(), e.file_type()) {
                        break;
                    }
                }
            }
        }
        Ok(out.0)
    }
}

/// `struct fuse_attr`.
fn attr(out: &mut Reply, st: &Stat) {
    out.u64(st.st_ino)
        .u64(st.st_size as u64)
        .u64(st.st_blocks as u64)
        .u64(st.st_atime as u64)
        .u64(st.st_mtime as u64)
        .u64(st.st_ctime as u64)
        .u32(st.st_atime_nsec as u32)
        .u32(st.st_mtime_nsec as u32)
        .u32(st.st_ctime_nsec as u32)
        .u32(st.st_mode)
        .u32(st.st_nlink as u32)
        .u32(st.st_uid)
        .u32(st.st_gid)
        // The kernel's own encoding of a device number, which is what stat has for the
        // small numbers that matter here.
        .u32(st.st_rdev as u32)
        .u32(st.st_blksize as u32)
        .u32(0);
}

pub(crate) fn io_error(e: io::Error) -> Errno {
    error(e)
}
