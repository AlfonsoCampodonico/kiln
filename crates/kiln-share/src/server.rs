//! The share server's process: one per pod, started by the shim as root. It gets the
//! pod's listening socket and then its shares over a control socket, and from then on
//! touches nothing but them: it runs in a mount namespace of its own whose root is an
//! empty directory, without a network, and with only the capabilities that file
//! operations on behalf of other users take.
//!
//! The control socket is a `SOCK_SEQPACKET` pair; each datagram is a command with its
//! descriptors, and each is answered with one byte (0 for success). When the shim closes
//! its end the server exits.

use std::collections::HashMap;
use std::io::{self, IoSlice, IoSliceMut, Read};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use rustix::mount::{MountFlags, MountPropagationFlags, UnmountFlags};
use rustix::net::{
    AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, SocketFlags, SocketType, recvmsg, sendmsg, socketpair,
};
use rustix::process::{Resource, Rlimit};
use rustix::thread::{CapabilitySet, CapabilitySets, UnshareFlags};

use crate::fs::{Options, Share, io_error};

/// The descriptors one share may have (`SCM_MAX_FD` is 253).
pub const MAX_FDS: usize = 128;
/// How long a new connection may take to name its share.
const NAMING: Duration = Duration::from_secs(10);
/// What the server keeps: ownership, permissions and ids, for files only.
const CAPABILITIES: [CapabilitySet; 7] = [
    CapabilitySet::CHOWN,
    CapabilitySet::DAC_OVERRIDE,
    CapabilitySet::FOWNER,
    CapabilitySet::FSETID,
    CapabilitySet::SETUID,
    CapabilitySet::SETGID,
    CapabilitySet::SETFCAP,
];

const LISTEN: u8 = 0;
const DIRECTORY: u8 = 1;
const FILES: u8 = 2;
const REMOVE: u8 = 3;
/// `kind`, `id`, `read_only`, `immutable`.
const COMMAND: usize = 7;

/// The shim's end of the control socket.
#[derive(Debug)]
pub struct Control(OwnedFd);

/// The shim's end and the server's.
pub fn pair() -> io::Result<(Control, OwnedFd)> {
    let (a, b) = socketpair(AddressFamily::UNIX, SocketType::SEQPACKET, SocketFlags::CLOEXEC, None)?;
    Ok((Control(a), b))
}

impl Control {
    fn command(&self, kind: u8, id: u32, options: Options, fds: &[BorrowedFd<'_>]) -> io::Result<()> {
        if fds.len() > MAX_FDS {
            return Err(io::Error::other(format!("{} files in a share", fds.len())));
        }
        let mut bytes = [0u8; COMMAND];
        bytes[0] = kind;
        bytes[1..5].copy_from_slice(&id.to_le_bytes());
        bytes[5] = options.read_only.into();
        bytes[6] = options.immutable.into();
        let mut space = vec![MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
        let mut cmsg = SendAncillaryBuffer::new(&mut space);
        if !fds.is_empty() && !cmsg.push(SendAncillaryMessage::ScmRights(fds)) {
            return Err(io::Error::other("the descriptors do not fit"));
        }
        sendmsg(&self.0, &[IoSlice::new(&bytes)], &mut cmsg, SendFlags::NOSIGNAL)?;
        let mut answer = [0u8; 4];
        match rustix::io::read(&self.0, &mut answer)? {
            4 => match i32::from_le_bytes(answer) {
                0 => Ok(()),
                e => Err(io::Error::from_raw_os_error(e)),
            },
            _ => Err(io::Error::other("the share server ended")),
        }
    }

    /// Hands over the socket the guest's connections arrive on.
    pub fn listen(&self, listener: impl AsFd) -> io::Result<()> {
        self.command(LISTEN, 0, Options::default(), &[listener.as_fd()])
    }

    pub fn directory(&self, id: u32, root: impl AsFd, options: Options) -> io::Result<()> {
        self.command(DIRECTORY, id, options, &[root.as_fd()])
    }

    pub fn files(&self, id: u32, files: &[BorrowedFd<'_>], options: Options) -> io::Result<()> {
        self.command(FILES, id, options, files)
    }

    /// Ends a share, and returns once nothing of it is open: its volume can be unmounted.
    pub fn remove(&self, id: u32) -> io::Result<()> {
        self.command(REMOVE, id, Options::default(), &[])
    }
}

enum State {
    /// Registered; no connection has named it yet.
    Waiting(Box<Share>),
    /// Connected: the connection, to end it with.
    Serving(UnixStream),
}

#[derive(Default)]
struct Shares {
    map: Mutex<HashMap<u32, State>>,
    ended: Condvar,
}

/// `share`: the server's main, with the control socket as `control`. Never returns.
pub fn main(control: OwnedFd) -> ! {
    let code = match sandbox().and_then(|()| run(&control)) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("kiln-share: {e}");
            1
        }
    };
    std::process::exit(code)
}

/// Leaves everything but the descriptors behind. Runs before any other thread exists, so
/// that all of them inherit it.
fn sandbox() -> io::Result<()> {
    let top = Rlimit {
        current: Some(1 << 20),
        maximum: Some(1 << 20),
    };
    if rustix::process::setrlimit(Resource::Nofile, top).is_err() {
        let max = rustix::process::getrlimit(Resource::Nofile).maximum;
        let _ = rustix::process::setrlimit(
            Resource::Nofile,
            Rlimit {
                current: max,
                maximum: max,
            },
        );
    }
    rustix::process::umask(rustix::fs::Mode::empty());
    rustix::thread::set_no_new_privs(true)?;
    unshare(UnshareFlags::NEWNS | UnshareFlags::NEWNET | UnshareFlags::NEWIPC)?;
    rustix::mount::mount_change("/", MountPropagationFlags::PRIVATE | MountPropagationFlags::REC)?;
    // The descriptors' paths stay reachable as the working directory, outside the root.
    let fds = rustix::fs::open(
        "/proc/self/fd",
        rustix::fs::OFlags::PATH | rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )?;
    rustix::mount::mount(
        "tmpfs",
        "/tmp",
        "tmpfs",
        MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
        c"size=4k,nr_inodes=2,mode=0555",
    )?;
    rustix::process::chdir("/tmp")?;
    rustix::process::pivot_root(".", ".")?;
    // The old root is stacked on the new one: this leaves every host mount.
    rustix::mount::unmount(".", UnmountFlags::DETACH)?;
    rustix::mount::mount_remount("/", MountFlags::RDONLY | MountFlags::NOSUID | MountFlags::NODEV, c"")?;
    rustix::process::fchdir(fds)?;
    let keep = CAPABILITIES.iter().fold(CapabilitySet::empty(), |a, b| a | *b);
    for bit in 0..64 {
        let cap = CapabilitySet::from_bits_retain(1 << bit);
        if !keep.contains(cap) && rustix::thread::remove_capability_from_bounding_set(cap).is_err() {
            // The first number this kernel does not know.
            break;
        }
    }
    // Set now, while SETPCAP is there, for every thread to inherit: an id change keeps
    // the capabilities.
    rustix::thread::set_capabilities_secure_bits(
        rustix::thread::CapabilitiesSecureBits::NO_SETUID_FIXUP
            | rustix::thread::CapabilitiesSecureBits::NO_SETUID_FIXUP_LOCKED,
    )?;
    rustix::thread::set_capabilities(
        None,
        CapabilitySets {
            effective: keep,
            permitted: keep,
            inheritable: CapabilitySet::empty(),
        },
    )?;
    Ok(())
}

fn unshare(flags: UnshareFlags) -> io::Result<()> {
    #[allow(deprecated)]
    Ok(rustix::thread::unshare(flags)?)
}

fn run(control: &OwnedFd) -> io::Result<()> {
    let shares = Arc::new(Shares::default());
    loop {
        let mut bytes = [0u8; COMMAND];
        let mut space = vec![MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
        let mut cmsg = RecvAncillaryBuffer::new(&mut space);
        let r = match recvmsg(
            control,
            &mut [IoSliceMut::new(&mut bytes)],
            &mut cmsg,
            RecvFlags::CMSG_CLOEXEC,
        ) {
            Err(rustix::io::Errno::INTR) => continue,
            r => r?,
        };
        if r.bytes == 0 {
            return Ok(());
        }
        let mut fds: Vec<OwnedFd> = Vec::new();
        for m in cmsg.drain() {
            if let RecvAncillaryMessage::ScmRights(received) = m {
                fds.extend(received);
            }
        }
        let done = if r.bytes != COMMAND || r.flags.contains(ReturnFlags::CTRUNC) {
            Err(io::Error::from(rustix::io::Errno::BADMSG))
        } else {
            command(&shares, &bytes, fds)
        };
        let code = done.err().map_or(0, |e| io_error(e).raw_os_error());
        rustix::io::write(control, &code.to_le_bytes())?;
    }
}

fn command(shares: &Arc<Shares>, bytes: &[u8; COMMAND], mut fds: Vec<OwnedFd>) -> io::Result<()> {
    let id = u32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
    let options = Options {
        read_only: bytes[5] != 0,
        immutable: bytes[6] != 0,
    };
    let share = match bytes[0] {
        LISTEN if fds.len() == 1 => {
            let listener = UnixListener::from(fds.remove(0));
            listener.set_nonblocking(false)?;
            let shares = shares.clone();
            std::thread::Builder::new()
                .name("accept".into())
                .spawn(move || accept(&listener, &shares))?;
            return Ok(());
        }
        DIRECTORY if fds.len() == 1 => Share::directory(fds.remove(0), options)?,
        FILES if !fds.is_empty() => Share::files(fds, options)?,
        REMOVE => {
            let mut map = shares.map.lock().unwrap();
            match map.get(&id) {
                None => return Ok(()),
                Some(State::Waiting(_)) => {
                    map.remove(&id);
                    return Ok(());
                }
                Some(State::Serving(sock)) => {
                    let _ = sock.shutdown(std::net::Shutdown::Both);
                }
            }
            drop(shares.ended.wait_while(map, |m| m.contains_key(&id)).unwrap());
            return Ok(());
        }
        _ => return Err(rustix::io::Errno::INVAL.into()),
    };
    shares
        .map
        .lock()
        .unwrap()
        .insert(id, State::Waiting(Box::new(share.proc_is_cwd())));
    Ok(())
}

fn accept(listener: &UnixListener, shares: &Arc<Shares>) {
    loop {
        match listener.accept() {
            Ok((sock, _)) => {
                let shares = shares.clone();
                // A thread that cannot start drops the connection: the guest's mount fails.
                let _ = std::thread::Builder::new().spawn(move || connection(sock, &shares));
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            // Out of descriptors: wait for some to be closed.
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

/// A guest's connection: it names a share, once, and is served it.
fn connection(mut sock: UnixStream, shares: &Shares) {
    let mut id = [0u8; 4];
    if sock.set_read_timeout(Some(NAMING)).is_err()
        || sock.read_exact(&mut id).is_err()
        || sock.set_read_timeout(None).is_err()
    {
        return;
    }
    let id = u32::from_le_bytes(id);
    let share = {
        let mut map = shares.map.lock().unwrap();
        let Ok(end) = sock.try_clone() else { return };
        match map.remove(&id) {
            Some(State::Waiting(share)) => {
                map.insert(id, State::Serving(end));
                share
            }
            Some(serving) => {
                map.insert(id, serving);
                return;
            }
            None => return,
        }
    };
    if let Err(e) = crate::serve(Arc::from(share), sock) {
        eprintln!("kiln-share: share {id}: {e}");
    }
    shares.map.lock().unwrap().remove(&id);
    shares.ended.notify_all();
}
