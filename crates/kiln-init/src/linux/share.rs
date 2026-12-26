//! A host share mounted in the guest (pod mode): the kernel's FUSE driver on
//! `/dev/fuse`, relayed to the host's file server over a vsock connection. The kernel
//! speaks FUSE on both ends of the relay, so init copies messages and reads only their
//! lengths.

use std::io::{Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};

use kiln_proto::port;
use rustix::event::{PollFd, PollFlags, poll};
use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;
use rustix::mount::{MountFlags, mount};

use super::process::connect;
use super::sys::Vsock;
use crate::error::{Context, Result};

/// The largest message either way: the host's 256 KiB of data and its headers.
const BUFFER: usize = (256 << 10) + 4096;

/// Mounts share `id` at the directory `at`.
pub fn attach(id: u32, at: &str) -> Result<()> {
    let mut host = connect(port::SHARE)?;
    host.write_all(&id.to_le_bytes()).context("name the share")?;
    let fuse = rustix::fs::open(
        "/dev/fuse",
        OFlags::RDWR | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .context("open /dev/fuse")?;
    // `default_permissions`: this kernel checks modes and owners, as for a disk.
    let data = format!(
        "fd={},rootmode=40000,user_id=0,group_id=0,default_permissions,allow_other",
        fuse.as_raw_fd()
    );
    let data = std::ffi::CString::new(data).expect("no NUL");
    mount(
        "kiln",
        at,
        "fuse",
        MountFlags::NOSUID | MountFlags::NODEV,
        data.as_c_str(),
    )
    .context(format!("mount share {id}"))?;
    let (fuse_in, host_in) = (
        rustix::io::fcntl_dupfd_cloexec(&fuse, 0).context("dup /dev/fuse")?,
        host.try_clone().context("dup the share's socket")?,
    );
    let spawn = |name: &str, f: Box<dyn FnOnce() + Send>| {
        std::thread::Builder::new()
            .name(name.into())
            .stack_size(128 << 10)
            .spawn(f)
            .context("spawn a share's relay")
    };
    spawn("share-out", Box::new(move || requests(&fuse, host)))?;
    spawn("share-in", Box::new(move || replies(host_in, &fuse_in)))?;
    Ok(())
}

/// The kernel's requests, to the host, until the mount is gone or the host has closed.
/// Then the connection closes, and with both descriptors of `/dev/fuse` every request
/// still open fails, so nothing in the guest waits for a host that left.
fn requests(fuse: &OwnedFd, mut host: Vsock) {
    let mut buf = vec![0u8; BUFFER];
    loop {
        match rustix::io::read(fuse, &mut buf[..]) {
            Ok(0) => break,
            Ok(n) => {
                if host.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
            Err(Errno::AGAIN) => {
                let mut fds = [PollFd::new(fuse, PollFlags::IN), PollFd::new(&host, PollFlags::RDHUP)];
                match poll(&mut fds, None) {
                    Err(Errno::INTR) => continue,
                    Err(_) => break,
                    Ok(_) => {}
                }
                // An unmounted share polls as an error, and its next read says so.
                if !fds[1].revents().is_empty() {
                    break;
                }
            }
            // A request aborted before it was read; or a signal.
            Err(Errno::INTR | Errno::NOENT) => {}
            // ENODEV: unmounted.
            Err(_) => break,
        }
    }
    host.shutdown();
}

/// The host's replies, to the kernel, one write each.
fn replies(mut host: Vsock, fuse: &OwnedFd) {
    let mut buf = vec![0u8; BUFFER];
    while host.read_exact(&mut buf[..4]).is_ok() {
        let len = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
        if !(16..=BUFFER).contains(&len) || host.read_exact(&mut buf[4..len]).is_err() {
            break;
        }
        // Refused when the request was interrupted meanwhile: nobody waits for it.
        let _ = rustix::io::write(fuse, &buf[..len]);
    }
    host.shutdown();
}
