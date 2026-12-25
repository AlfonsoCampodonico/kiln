//! One connection of one share: a thread reads requests, a few answer them.

use std::io::{self, IoSlice, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{Receiver, sync_channel};
use std::sync::{Arc, Mutex};

use rustix::thread::{CapabilitiesSecureBits, set_capabilities_secure_bits};

use crate::abi::{self, Header, IN_HEADER, OUT_HEADER, Reply, init, op};
use crate::fs::Share;

/// Requests answered at once.
const WORKERS: usize = 4;
/// The largest request: a full WRITE.
const MAX_REQUEST: u32 = abi::MAX_IO + 4096;

type Request = (Header, Vec<u8>);

/// Serves `share` until the guest closes the connection or breaks the protocol.
pub fn serve(share: Arc<Share>, sock: UnixStream) -> io::Result<()> {
    let mut reader = sock.try_clone()?;
    handshake(&mut reader)?;
    let writer = Arc::new(Mutex::new(sock));
    let (tx, rx) = sync_channel::<Request>(2 * WORKERS);
    let rx = Arc::new(Mutex::new(rx));
    std::thread::scope(|s| {
        for _ in 0..WORKERS {
            let (share, rx, writer) = (&share, &rx, &writer);
            s.spawn(move || work(share, rx, writer));
        }
        let end = loop {
            match read_request(&mut reader) {
                Ok(Some(r)) => {
                    if tx.send(r).is_err() {
                        break Ok(());
                    }
                }
                Ok(None) => break Ok(()),
                Err(e) => break Err(e),
            }
        };
        // Lets a worker blocked on a write go.
        let _ = reader.shutdown(std::net::Shutdown::Both);
        drop(tx);
        end
    })
}

fn work(share: &Share, rx: &Mutex<Receiver<Request>>, writer: &Mutex<UnixStream>) {
    // Where the thread has the capability to change ids, it must keep the others then.
    let _ = set_capabilities_secure_bits(CapabilitiesSecureBits::NO_SETUID_FIXUP);
    loop {
        let Ok((h, body)) = rx.lock().unwrap().recv() else {
            return;
        };
        let (error, body) = match share.handle_request(&h, &body) {
            Ok(None) => continue,
            Ok(Some(b)) => (0, b),
            Err(e) => (-e.raw_os_error(), Vec::new()),
        };
        if reply(&mut writer.lock().unwrap(), h.unique, error, &body).is_err() {
            let _ = writer.lock().unwrap().shutdown(std::net::Shutdown::Both);
        }
    }
}

fn reply(w: &mut UnixStream, unique: u64, error: i32, body: &[u8]) -> io::Result<()> {
    let mut head = Reply::default();
    head.u32((OUT_HEADER + body.len()) as u32).u32(error as u32).u64(unique);
    let n = w.write_vectored(&[IoSlice::new(&head.0), IoSlice::new(body)])?;
    if n < OUT_HEADER {
        w.write_all(&head.0[n..])?;
        return w.write_all(body);
    }
    w.write_all(&body[n - OUT_HEADER..])
}

/// The next request, or `None` when the guest closed the connection between two.
fn read_request(r: &mut UnixStream) -> io::Result<Option<Request>> {
    let mut head = [0u8; IN_HEADER];
    let mut got = 0;
    while got < IN_HEADER {
        match r.read(&mut head[got..]) {
            Ok(0) if got == 0 => return Ok(None),
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if got == 0 && e.kind() == io::ErrorKind::ConnectionReset => return Ok(None),
            Err(e) => return Err(e),
        }
    }
    let h = Header::parse(&head);
    if h.len < IN_HEADER as u32 || h.len > MAX_REQUEST {
        return Err(io::Error::other(format!("a request of {} bytes", h.len)));
    }
    let mut body = vec![0u8; h.len as usize - IN_HEADER];
    r.read_exact(&mut body)?;
    Ok(Some((h, body)))
}

/// FUSE's first exchange: versions, features and sizes.
fn handshake(sock: &mut UnixStream) -> io::Result<()> {
    let (h, body) = read_request(sock)?.ok_or(io::ErrorKind::UnexpectedEof)?;
    let mut f = abi::Fields(&body);
    let (major, _minor, readahead, flags) = (f.u32(), f.u32(), f.u32(), f.u32());
    let (Some(abi::MAJOR), Some(readahead), Some(flags), op::INIT) = (major, readahead, flags, h.opcode) else {
        return Err(io::Error::other("the first request is not a FUSE 7 INIT"));
    };
    let wanted = init::ASYNC_READ
        | init::BIG_WRITES
        | init::DO_READDIRPLUS
        | init::READDIRPLUS_AUTO
        | init::ASYNC_DIO
        | init::PARALLEL_DIROPS
        | init::MAX_PAGES
        | init::HANDLE_KILLPRIV_V2;
    let mut out = Reply::default();
    out.u32(abi::MAJOR)
        .u32(abi::MINOR)
        .u32(readahead)
        .u32(flags & wanted)
        .u16(64)
        .u16(48)
        .u32(abi::MAX_IO)
        .u32(1)
        .u16((abi::MAX_IO / 4096) as u16)
        .u16(0)
        .bytes(&[0; 32]);
    reply(sock, h.unique, 0, &out.0)
}
