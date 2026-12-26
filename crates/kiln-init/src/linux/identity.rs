//! Stage 5: hostname, `/etc` files and the network (spec §9.6).

use std::io::Write;
use std::os::fd::OwnedFd;

use kiln_proto::{Config, Network};
use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;
use rustix::net::netlink::SocketAddrNetlink;
use rustix::net::{AddressFamily, RecvFlags, SendFlags, SocketFlags, SocketType};

use crate::error::{Context, Failure, Result};
use crate::{etc, netlink};

pub fn configure(config: &Config) -> Result<()> {
    let net = config.network.as_ref();
    write_etc("/etc/hostname", &etc::hostname(&config.hostname))?;
    write_etc("/etc/hosts", &etc::hosts(&config.hostname, net))?;
    write_etc("/etc/resolv.conf", &etc::resolv_conf(net))?;
    network(config)
}

/// The hostname, `lo` and `eth0`, without the `/etc` files (build mode mounts
/// them per step instead, so that they never reach a step's diff).
pub fn network(config: &Config) -> Result<()> {
    rustix::system::sethostname(config.hostname.as_bytes()).context("sethostname")?;
    let net = config.network.as_ref();
    let mut rtnl = Rtnl::open()?;
    let lo = rtnl.index("lo")?;
    rtnl.request("bring up lo", |seq| netlink::link_up(seq, lo))?;
    if let Some(net) = net {
        eth0(&mut rtnl, net)?;
    }
    Ok(())
}

/// Renames the guest, whose name was `config.hostname`: the kernel's hostname, and the
/// `/etc` files that are still as [`configure`] wrote them.
pub fn rename(config: &Config, name: &str) -> std::io::Result<()> {
    rustix::system::sethostname(name.as_bytes())?;
    let net = config.network.as_ref();
    let mut result = Ok(());
    for (path, old, new) in [
        ("/etc/hostname", etc::hostname(&config.hostname), etc::hostname(name)),
        ("/etc/hosts", etc::hosts(&config.hostname, net), etc::hosts(name, net)),
    ] {
        if holds(path, &old)
            && let Err(e) = write_etc(path, &new)
        {
            result = Err(std::io::Error::other(e.to_string()));
        }
    }
    result
}

/// Whether `path` is a regular file holding exactly `contents`. Never follows a symlink or
/// waits on a FIFO the guest put there.
fn holds(path: &str, contents: &str) -> bool {
    use std::io::Read;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let Ok(fd) = rustix::fs::open(path, flags, Mode::empty()) else {
        return false;
    };
    let f = std::fs::File::from(fd);
    let len = contents.len() as u64;
    if !f.metadata().is_ok_and(|m| m.is_file() && m.len() == len) {
        return false;
    }
    let mut found = Vec::new();
    f.take(len).read_to_end(&mut found).is_ok() && found == contents.as_bytes()
}

/// Writes a regular file, replacing a symlink (or file) at `path` instead of following it.
fn write_etc(path: &str, contents: &str) -> Result<()> {
    match rustix::fs::unlink(path) {
        Ok(()) | Err(Errno::NOENT) => {}
        Err(e) => return Err(e).context(format!("remove {path}")),
    }
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = rustix::fs::open(path, flags, Mode::from_raw_mode(0o644)).context(format!("create {path}"))?;
    std::fs::File::from(fd)
        .write_all(contents.as_bytes())
        .context(format!("write {path}"))
}

fn eth0(rtnl: &mut Rtnl, net: &Network) -> Result<()> {
    let eth0 = rtnl.index("eth0")?;
    rtnl.request("bring up eth0", |seq| netlink::link_up(seq, eth0))?;
    rtnl.request("add eth0's address", |seq| {
        netlink::add_address(seq, eth0, net.address, net.prefix_len)
    })?;
    rtnl.request("add the default route", |seq| {
        netlink::add_default_route(seq, eth0, net.gateway, !net.gateway_in_prefix())
    })?;
    if let Some(v6) = &net.ipv6 {
        rtnl.request("add eth0's IPv6 address", |seq| {
            netlink::add_address6(seq, eth0, v6.address, v6.prefix_len)
        })?;
        rtnl.request("add the IPv6 default route", |seq| {
            netlink::add_default_route6(seq, eth0, v6.gateway)
        })?;
    }
    Ok(())
}

/// A `NETLINK_ROUTE` socket.
struct Rtnl {
    fd: OwnedFd,
    seq: u32,
}

impl Rtnl {
    fn open() -> Result<Self> {
        let fd = rustix::net::socket_with(AddressFamily::NETLINK, SocketType::RAW, SocketFlags::CLOEXEC, None)
            .context("open a netlink socket")?;
        Ok(Self { fd, seq: 0 })
    }

    fn index(&self, name: &str) -> Result<u32> {
        rustix::net::netdevice::name_to_index(&self.fd, name).context(format!("find {name}"))
    }

    /// Sends one request and waits for its ACK.
    fn request(&mut self, what: &str, build: impl FnOnce(u32) -> Vec<u8>) -> Result<()> {
        self.seq += 1;
        let msg = build(self.seq);
        rustix::net::sendto(&self.fd, &msg, SendFlags::empty(), &SocketAddrNetlink::new(0, 0)).context(what)?;
        let mut buf = vec![0u8; 8192];
        loop {
            let (n, _) = rustix::net::recv(&self.fd, &mut buf[..], RecvFlags::empty()).context(what)?;
            match netlink::ack(&buf[..n], self.seq) {
                Some(Ok(())) => return Ok(()),
                Some(Err(errno)) => return Err(Failure::os(what, &std::io::Error::from_raw_os_error(errno))),
                None => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_the_guest_changed_is_not_taken_for_inits() {
        let dir = tempfile::tempdir().unwrap();
        let at = |n: &str| dir.path().join(n).to_str().unwrap().to_string();
        std::fs::write(at("same"), "box\n").unwrap();
        std::fs::write(at("other"), "tub\n").unwrap();
        std::fs::write(at("longer"), "box\nmore\n").unwrap();
        std::os::unix::fs::symlink(at("same"), at("link")).unwrap();
        rustix::fs::mknodat(
            rustix::fs::CWD,
            at("fifo"),
            rustix::fs::FileType::Fifo,
            Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();
        assert!(holds(&at("same"), "box\n"));
        for name in ["other", "longer", "link", "fifo", "missing"] {
            assert!(!holds(&at(name), "box\n"), "{name}");
        }
    }
}
