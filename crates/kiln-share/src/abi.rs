//! The FUSE wire format (`include/uapi/linux/fuse.h`, protocol 7.33): what the server
//! reads and writes, as little-endian fields.

/// The protocol version this server speaks.
pub const MAJOR: u32 = 7;
pub const MINOR: u32 = 33;
pub const ROOT_ID: u64 = 1;
/// The most data in one READ or WRITE: 64 pages.
pub const MAX_IO: u32 = 256 << 10;
pub const IN_HEADER: usize = 40;
pub const OUT_HEADER: usize = 16;

pub mod op {
    pub const LOOKUP: u32 = 1;
    pub const FORGET: u32 = 2;
    pub const GETATTR: u32 = 3;
    pub const SETATTR: u32 = 4;
    pub const READLINK: u32 = 5;
    pub const SYMLINK: u32 = 6;
    pub const MKNOD: u32 = 8;
    pub const MKDIR: u32 = 9;
    pub const UNLINK: u32 = 10;
    pub const RMDIR: u32 = 11;
    pub const RENAME: u32 = 12;
    pub const LINK: u32 = 13;
    pub const OPEN: u32 = 14;
    pub const READ: u32 = 15;
    pub const WRITE: u32 = 16;
    pub const STATFS: u32 = 17;
    pub const RELEASE: u32 = 18;
    pub const FSYNC: u32 = 20;
    pub const SETXATTR: u32 = 21;
    pub const GETXATTR: u32 = 22;
    pub const LISTXATTR: u32 = 23;
    pub const REMOVEXATTR: u32 = 24;
    pub const FLUSH: u32 = 25;
    pub const INIT: u32 = 26;
    pub const OPENDIR: u32 = 27;
    pub const READDIR: u32 = 28;
    pub const RELEASEDIR: u32 = 29;
    pub const FSYNCDIR: u32 = 30;
    pub const CREATE: u32 = 35;
    pub const INTERRUPT: u32 = 36;
    pub const DESTROY: u32 = 38;
    pub const BATCH_FORGET: u32 = 42;
    pub const FALLOCATE: u32 = 43;
    pub const READDIRPLUS: u32 = 44;
    pub const RENAME2: u32 = 45;
    pub const LSEEK: u32 = 46;
}

pub mod init {
    pub const ASYNC_READ: u32 = 1 << 0;
    pub const BIG_WRITES: u32 = 1 << 5;
    pub const DO_READDIRPLUS: u32 = 1 << 13;
    pub const READDIRPLUS_AUTO: u32 = 1 << 14;
    pub const ASYNC_DIO: u32 = 1 << 15;
    pub const PARALLEL_DIROPS: u32 = 1 << 18;
    pub const MAX_PAGES: u32 = 1 << 22;
    pub const HANDLE_KILLPRIV_V2: u32 = 1 << 28;
}

pub mod fattr {
    pub const MODE: u32 = 1;
    pub const UID: u32 = 1 << 1;
    pub const GID: u32 = 1 << 2;
    pub const SIZE: u32 = 1 << 3;
    pub const ATIME: u32 = 1 << 4;
    pub const MTIME: u32 = 1 << 5;
    pub const FH: u32 = 1 << 6;
    pub const ATIME_NOW: u32 = 1 << 7;
    pub const MTIME_NOW: u32 = 1 << 8;
    pub const KILL_SUIDGID: u32 = 1 << 11;
}

/// `FOPEN_KEEP_CACHE`.
pub const KEEP_CACHE: u32 = 1 << 1;
/// `FUSE_OPEN_KILL_SUIDGID`, in `fuse_flags` of OPEN and CREATE.
pub const OPEN_KILL_SUIDGID: u32 = 1;
/// `FUSE_WRITE_KILL_SUIDGID`.
pub const WRITE_KILL_SUIDGID: u32 = 1 << 2;
/// `FUSE_GETATTR_FH`.
pub const GETATTR_FH: u32 = 1;
/// `FUSE_FSYNC_FDATASYNC`.
pub const FSYNC_DATA: u32 = 1;

#[derive(Debug, Clone, Copy)]
pub struct Header {
    pub len: u32,
    pub opcode: u32,
    pub unique: u64,
    pub node: u64,
    pub uid: u32,
    pub gid: u32,
}

/// Reads a request's fields in order; `None` when it is short.
pub struct Fields<'a>(pub &'a [u8]);

impl<'a> Fields<'a> {
    pub fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let (a, b) = self.0.split_at_checked(n)?;
        self.0 = b;
        Some(a)
    }

    pub fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.bytes(4)?.try_into().ok()?))
    }

    pub fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.bytes(8)?.try_into().ok()?))
    }

    /// A NUL-terminated string.
    pub fn cstr(&mut self) -> Option<&'a [u8]> {
        let n = self.0.iter().position(|b| *b == 0)?;
        let s = self.bytes(n)?;
        self.bytes(1)?;
        Some(s)
    }

    /// A name in a directory: one component, so that nothing it opens is outside it.
    pub fn name(&mut self) -> Option<&'a [u8]> {
        self.cstr()
            .filter(|n| !n.is_empty() && *n != b"." && *n != b".." && !n.contains(&b'/'))
    }
}

impl Header {
    pub fn parse(b: &[u8; IN_HEADER]) -> Header {
        let mut f = Fields(b);
        let mut parse = || {
            Some(Header {
                len: f.u32()?,
                opcode: f.u32()?,
                unique: f.u64()?,
                node: f.u64()?,
                uid: f.u32()?,
                gid: f.u32()?,
            })
        };
        parse().expect("the header is long enough")
    }
}

/// A reply's body under construction.
#[derive(Debug, Default)]
pub struct Reply(pub Vec<u8>);

impl Reply {
    pub fn u16(&mut self, v: u16) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }

    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }

    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }

    pub fn bytes(&mut self, b: &[u8]) -> &mut Self {
        self.0.extend_from_slice(b);
        self
    }
}

/// `struct fuse_dirent`'s fixed part, and the size of an entry with a name.
pub const DIRENT: usize = 24;
/// `struct fuse_entry_out`.
pub const ENTRY_OUT: usize = 128;

pub fn padded(n: usize) -> usize {
    n.next_multiple_of(8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_one_component() {
        for (bytes, ok) in [
            (&b"a\0"[..], true),
            (b"..a\0", true),
            (b"\0", false),
            (b".\0", false),
            (b"..\0", false),
            (b"a/b\0", false),
            (b"/\0", false),
            (b"unterminated", false),
        ] {
            assert_eq!(Fields(bytes).name().is_some(), ok, "{bytes:?}");
        }
    }
}
