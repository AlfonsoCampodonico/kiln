//! `console.log` (spec §5.3, §9.7): the guest's serial console, kept to at most
//! 1 MiB, and its sanitised tail for failure reports (T8).
//!
//! The VMM writes the console to a FIFO; kiln copies it into the log through
//! [`Ring`], which drops the oldest half of the file when it would outgrow its
//! cap, so a guest that floods its console costs bounded disk.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use kiln_proto::sanitize::clean_line;

/// The most `console.log` holds.
pub const CAP: u64 = 1 << 20;
/// Lines of the console printed when a run fails.
pub const TAIL_LINES: usize = 20;

/// An append-only file of at most `cap` bytes.
pub struct Ring {
    path: PathBuf,
    file: File,
    len: u64,
    cap: u64,
}

impl Ring {
    /// Creates `path` (which must not exist).
    pub fn create(path: &Path, cap: u64) -> io::Result<Self> {
        let file = create_new(path)?;
        Ok(Self {
            path: path.to_path_buf(),
            file,
            len: 0,
            cap: cap.max(2),
        })
    }

    /// Appends `bytes`. A write of more than half the cap keeps only its own last
    /// half-cap bytes, dropping the old content; a smaller one that would not fit
    /// drops the oldest bytes down to half the cap. Either way the file stays within
    /// its cap.
    pub fn write(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        let half = self.cap / 2;
        if bytes.len() as u64 > half {
            let skip = bytes.len().saturating_sub(usize::try_from(half).unwrap_or(usize::MAX));
            bytes = bytes.get(skip..).unwrap_or_default();
            self.keep_tail(0)?;
        } else if self.len + bytes.len() as u64 > self.cap {
            self.keep_tail(half)?;
        }
        self.file.write_all(bytes)?;
        self.len += bytes.len() as u64;
        Ok(())
    }

    /// Rewrites the file with only its last `keep` bytes.
    fn keep_tail(&mut self, keep: u64) -> io::Result<()> {
        let keep = keep.min(self.len);
        let mut tail = vec![0u8; keep as usize];
        let mut f = File::open(&self.path)?;
        f.seek(SeekFrom::Start(self.len - keep))?;
        f.read_exact(&mut tail)?;
        let tmp = self.path.with_extension("log.tmp");
        let _ = std::fs::remove_file(&tmp);
        let mut new = create_new(&tmp)?;
        new.write_all(&tail)?;
        std::fs::rename(&tmp, &self.path)?;
        self.file = new;
        self.len = keep;
        Ok(())
    }
}

/// A [`Ring`] that several streams write into, in the order their writes arrive: a
/// detached run's `output.log`. It is made before the run directory is there, and holds
/// what is written until its file is opened. A failed write loses that output, never the
/// stream.
#[derive(Clone)]
pub struct SharedRing(std::sync::Arc<std::sync::Mutex<RingState>>);

enum RingState {
    Pending(Vec<u8>),
    Open(Ring),
}

impl Default for SharedRing {
    fn default() -> Self {
        Self(std::sync::Arc::new(std::sync::Mutex::new(RingState::Pending(
            Vec::new(),
        ))))
    }
}

impl SharedRing {
    /// Creates the file.
    pub fn open(&self, path: &Path, cap: u64) -> io::Result<()> {
        let mut ring = Ring::create(path, cap)?;
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let RingState::Pending(early) = &*state {
            ring.write(early)?;
        }
        *state = RingState::Open(ring);
        Ok(())
    }
}

impl Write for SharedRing {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &mut *self.0.lock().unwrap_or_else(|e| e.into_inner()) {
            RingState::Open(ring) => {
                let _ = ring.write(buf);
            }
            RingState::Pending(early) => {
                early.extend_from_slice(buf);
                let over = early.len().saturating_sub(CAP as usize);
                early.drain(..over);
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Follows a [`Ring`]'s file of cap `cap` as it is written and rewritten.
pub struct Tailer {
    path: PathBuf,
    file: File,
    cap: u64,
}

impl Tailer {
    pub fn open(path: &Path, cap: u64) -> io::Result<Self> {
        Ok(Self {
            path: path.to_path_buf(),
            file: File::open(path)?,
            cap,
        })
    }

    /// Copies what was written since the last call into `out`; the number of bytes. Output
    /// is lost only when the ring dropped it before it was read.
    pub fn copy_new(&mut self, out: &mut dyn Write) -> io::Result<u64> {
        let mut n = io::copy(&mut self.file, out)?;
        let Ok(mut new) = File::open(&self.path) else {
            return Ok(n);
        };
        if same_file(&new.metadata()?, &self.file.metadata()?) {
            return Ok(n);
        }
        // The ring was rewritten: the old file is complete, and the new one begins with
        // the old one's tail, unless one large write replaced everything.
        n += io::copy(&mut self.file, out)?;
        let keep = (self.cap / 2).min(self.file.metadata()?.len());
        self.file.seek(SeekFrom::End(-(keep as i64)))?;
        let (mut old, mut start) = (Vec::new(), Vec::new());
        (&mut self.file).take(keep).read_to_end(&mut old)?;
        (&mut new).take(keep).read_to_end(&mut start)?;
        if old != start {
            new.seek(SeekFrom::Start(0))?;
        }
        n += io::copy(&mut new, out)?;
        self.file = new;
        Ok(n)
    }
}

#[cfg(unix)]
fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

#[cfg(not(unix))]
fn same_file(_: &std::fs::Metadata, _: &std::fs::Metadata) -> bool {
    true
}

fn create_new(path: &Path) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.append(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600).custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    o.open(path)
}

/// The last `n` lines of the console, each sanitised (T8); empty lines dropped.
pub fn tail(path: &Path, n: usize) -> Vec<String> {
    let Ok(mut f) = File::open(path) else {
        return Vec::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    // Enough for `n` long lines; the ring is at most 1 MiB anyway.
    let start = len.saturating_sub(64 * 1024);
    let mut buf = Vec::new();
    if f.seek(SeekFrom::Start(start)).is_err() || f.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&buf);
    let lines: Vec<String> = text
        .lines()
        .skip(usize::from(start > 0))
        .map(clean_line)
        .filter(|l| !l.trim().is_empty())
        .collect();
    lines[lines.len().saturating_sub(n)..].to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tailer_follows_the_ring_across_rewrites() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("output.log");
        let mut ring = SharedRing::default();
        ring.write_all(b"early\n").unwrap();
        ring.open(&path, 100).unwrap();
        let mut tailer = Tailer::open(&path, 100).unwrap();
        let (mut all, mut seen) = (b"early\n".to_vec(), Vec::new());
        for i in 0..200u32 {
            let line = format!("line {i}\n");
            ring.write_all(line.as_bytes()).unwrap();
            all.extend(line.bytes());
            tailer.copy_new(&mut seen).unwrap();
        }
        assert_eq!(String::from_utf8(seen).unwrap(), String::from_utf8(all).unwrap());
        // One write over half the cap replaces the file.
        let mut seen = Vec::new();
        ring.write_all(&[b'x'; 80]).unwrap();
        tailer.copy_new(&mut seen).unwrap();
        assert_eq!(seen, [b'x'; 50]);
    }

    #[test]
    fn the_ring_keeps_the_newest_bytes_under_its_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("console.log");
        let mut r = Ring::create(&path, 100).unwrap();
        r.write(b"0123456789").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"0123456789");
        for i in 0..50u8 {
            r.write(&[b'a' + i % 26; 7]).unwrap();
            assert!(std::fs::metadata(&path).unwrap().len() <= 100);
        }
        let log = std::fs::read(&path).unwrap();
        assert!(log.ends_with(&[b'a' + 49 % 26; 7]), "{log:?}");
        // A write larger than the cap keeps its own end.
        let big: Vec<u8> = (0..1000u32).map(|i| (i % 256) as u8).collect();
        r.write(&big).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), &big[950..]);
        r.write(b"x").unwrap();
        assert_eq!(std::fs::read(&path).unwrap().len(), 51);
        // Writes between half the cap and the cap, onto a log near its cap.
        for n in [51usize, 75, 99, 100] {
            r.write(&[b'.'; 45]).unwrap();
            let w: Vec<u8> = (0..n).map(|i| b'A' + (i % 26) as u8).collect();
            r.write(&w).unwrap();
            let log = std::fs::read(&path).unwrap();
            assert!(log.len() <= 100, "{n}: {} bytes", log.len());
            assert_eq!(log, &w[n - 50..], "{n}");
        }
        assert!(Ring::create(&path, 100).is_err(), "an existing log is never reused");
    }

    #[test]
    fn the_tail_is_sanitised() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("console.log");
        let mut text = String::new();
        for i in 0..30 {
            text.push_str(&format!("line {i}\n"));
        }
        text.push_str("evil \x1b[2J\u{9b}31m end\r\n\n");
        std::fs::write(&path, text).unwrap();
        let t = tail(&path, 3);
        assert_eq!(t[..2], ["line 28", "line 29"]);
        assert!(!t[2].chars().any(char::is_control), "{:?}", t[2]);
        assert!(tail(&dir.path().join("missing"), 3).is_empty());
    }
}
