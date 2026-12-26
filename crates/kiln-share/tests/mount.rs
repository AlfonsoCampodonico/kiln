//! A share mounted with this machine's own FUSE driver, through a relay like the guest's.
//! Needs root and `/dev/fuse`; without them the tests say so and pass.
#![cfg(target_os = "linux")]

use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

use kiln_share::{Options, server};
use rustix::fs::{Mode, OFlags};
use rustix::mount::{MountFlags, UnmountFlags};

const SERVER: &str = "KILN_SHARE_TEST_SERVER";

struct Mounted {
    at: PathBuf,
    control: server::Control,
    server: std::process::Child,
    _dir: tempfile::TempDir,
}

impl Drop for Mounted {
    fn drop(&mut self) {
        let _ = rustix::mount::unmount(&self.at, UnmountFlags::DETACH);
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

/// This test binary again, as the sandboxed server.
#[test]
fn server_process() {
    if std::env::var_os(SERVER).is_some() {
        let control = rustix::io::fcntl_dupfd_cloexec(std::io::stdin(), 3).unwrap();
        server::main(control);
    }
}

fn root() -> bool {
    let ok = rustix::process::geteuid().is_root() && Path::new("/dev/fuse").exists();
    if !ok {
        eprintln!("skipped: needs root and /dev/fuse");
    }
    ok
}

fn relay(fuse: OwnedFd, sock: UnixStream) {
    let (fuse2, mut sock2) = (fuse.try_clone().unwrap(), sock.try_clone().unwrap());
    std::thread::spawn(move || {
        let mut buf = vec![0u8; (256 << 10) + 4096];
        while let Ok(n) = rustix::io::read(&fuse, &mut buf[..]) {
            if (&sock).write_all(&buf[..n]).is_err() {
                break;
            }
        }
    });
    std::thread::spawn(move || {
        let mut buf = vec![0u8; (256 << 10) + 4096];
        while sock2.read_exact(&mut buf[..4]).is_ok() {
            let n = u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize;
            sock2.read_exact(&mut buf[4..n]).unwrap();
            // An answer to a request the kernel gave up on is refused; that is all right.
            let _ = rustix::io::write(&fuse2, &buf[..n]);
        }
    });
}

fn mount(register: impl FnOnce(&server::Control)) -> Mounted {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sock");
    let listener = UnixListener::bind(&path).unwrap();
    let (control, theirs) = server::pair().unwrap();
    let server = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "server_process", "--nocapture"])
        .env(SERVER, "1")
        .stdin(theirs)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    control.listen(&listener).unwrap();
    register(&control);
    let mut sock = UnixStream::connect(&path).unwrap();
    sock.write_all(&7u32.to_le_bytes()).unwrap();
    let fuse = rustix::fs::open("/dev/fuse", OFlags::RDWR | OFlags::CLOEXEC, Mode::empty()).unwrap();
    let at = dir.path().join("mnt");
    fs::create_dir(&at).unwrap();
    let data = format!(
        "fd={},rootmode=40000,user_id=0,group_id=0,default_permissions,allow_other",
        fuse.as_raw_fd()
    );
    let data = std::ffi::CString::new(data).unwrap();
    rustix::mount::mount("kiln", &at, "fuse", MountFlags::NOSUID | MountFlags::NODEV, &*data).unwrap();
    relay(fuse, sock);
    Mounted {
        at,
        control,
        server,
        _dir: dir,
    }
}

fn mount_dir(host: &Path, options: Options) -> Mounted {
    let fd = rustix::fs::open(host, OFlags::PATH | OFlags::CLOEXEC, Mode::empty()).unwrap();
    mount(|c| c.directory(7, &fd, options).unwrap())
}

fn errno<T: std::fmt::Debug>(r: std::io::Result<T>) -> i32 {
    r.unwrap_err().raw_os_error().unwrap()
}

#[test]
fn a_directory_is_read_and_changed_through_the_mount() {
    if !root() {
        return;
    }
    let host = tempfile::tempdir().unwrap();
    let h = host.path();
    fs::write(h.join("hello"), "hi").unwrap();
    symlink("/etc/passwd", h.join("abs")).unwrap();
    for n in 0..3000 {
        fs::create_dir_all(h.join("many")).unwrap();
        fs::write(h.join(format!("many/file-with-a-longer-name-{n}")), "").unwrap();
    }
    let m = mount_dir(h, Options::default());
    let g = &m.at;

    assert_eq!(fs::read_to_string(g.join("hello")).unwrap(), "hi");
    assert_eq!(fs::read_link(g.join("abs")).unwrap(), Path::new("/etc/passwd"));
    assert_eq!(fs::read_dir(g.join("many")).unwrap().count(), 3000);

    // Large data, both ways, and at offsets.
    let data: Vec<u8> = (0..5_000_000u32).map(|n| (n * 7 / 3) as u8).collect();
    fs::write(g.join("big"), &data).unwrap();
    assert!(fs::read(h.join("big")).unwrap() == data);
    assert!(fs::read(g.join("big")).unwrap() == data);
    let f = fs::OpenOptions::new().write(true).open(g.join("big")).unwrap();
    f.write_all_at(b"xyz", 1_234_567).unwrap();
    f.set_len(2_000_000).unwrap();
    f.sync_all().unwrap();
    let back = fs::read(h.join("big")).unwrap();
    assert_eq!((back.len(), &back[1_234_567..1_234_570]), (2_000_000, &b"xyz"[..]));
    let mut f = fs::OpenOptions::new().append(true).open(g.join("hello")).unwrap();
    f.write_all(b" there").unwrap();
    assert_eq!(fs::read_to_string(h.join("hello")).unwrap(), "hi there");

    // Names.
    fs::create_dir(g.join("d")).unwrap();
    fs::rename(g.join("hello"), g.join("d/moved")).unwrap();
    fs::hard_link(g.join("d/moved"), g.join("link")).unwrap();
    assert_eq!(fs::metadata(g.join("link")).unwrap().nlink(), 2);
    assert_eq!(
        fs::metadata(g.join("link")).unwrap().ino(),
        fs::metadata(g.join("d/moved")).unwrap().ino()
    );
    assert_eq!(errno(fs::remove_dir(g.join("d"))), 39);
    fs::remove_file(g.join("d/moved")).unwrap();
    fs::remove_dir(g.join("d")).unwrap();
    assert!(!h.join("d").exists());
    symlink("x", g.join("s")).unwrap();
    assert_eq!(fs::read_link(h.join("s")).unwrap(), Path::new("x"));
    assert_eq!(errno(fs::File::create_new(g.join("s"))), 17);

    // An open file outlives its name.
    let mut f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(g.join("gone"))
        .unwrap();
    fs::remove_file(g.join("gone")).unwrap();
    f.write_all(b"still").unwrap();
    let mut b = [0; 5];
    f.read_exact_at(&mut b, 0).unwrap();
    assert_eq!(&b, b"still");

    // A change on the host shows once the guest's second is over.
    fs::write(h.join("link"), "changed on the host").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert_eq!(fs::read_to_string(g.join("link")).unwrap(), "changed on the host");
}

#[test]
fn owners_modes_and_attributes_are_the_hosts() {
    if !root() {
        return;
    }
    let host = tempfile::tempdir().unwrap();
    let h = host.path();
    fs::set_permissions(h, fs::Permissions::from_mode(0o777)).unwrap();
    let m = mount_dir(h, Options::default());
    let g = m.at.clone();
    fs::set_permissions(g.parent().unwrap(), fs::Permissions::from_mode(0o755)).unwrap();

    // As another user, in a thread of its own.
    let as_user = |uid: u32, f: Box<dyn FnOnce() + Send>| {
        std::thread::spawn(move || {
            rustix::thread::set_thread_groups(&[]).unwrap();
            let gid = rustix::process::Gid::from_raw(uid);
            let id = rustix::process::Uid::from_raw(uid);
            rustix::thread::set_thread_res_gid(gid, gid, gid).unwrap();
            rustix::thread::set_thread_res_uid(id, id, id).unwrap();
            f();
        })
        .join()
        .unwrap();
    };
    let at = g.clone();
    as_user(
        1234,
        Box::new(move || {
            fs::write(at.join("mine"), "x").unwrap();
            fs::create_dir(at.join("dir")).unwrap();
            fs::set_permissions(at.join("mine"), fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(
                errno(rustix::fs::chown(at.join("mine"), Some(rustix::process::Uid::ROOT), None).map_err(Into::into)),
                1
            );
        }),
    );
    for name in ["mine", "dir"] {
        let md = fs::metadata(h.join(name)).unwrap();
        assert_eq!((md.uid(), md.gid()), (1234, 1234), "{name}");
    }
    assert_eq!(fs::metadata(h.join("mine")).unwrap().mode() & 0o7777, 0o600);
    let at = g.clone();
    as_user(1235, Box::new(move || assert_eq!(errno(fs::read(at.join("mine"))), 13)));
    std::os::unix::fs::chown(g.join("mine"), Some(1235), Some(7)).unwrap();
    let md = fs::metadata(h.join("mine")).unwrap();
    assert_eq!((md.uid(), md.gid()), (1235, 7));

    // A user's write takes set-user-ID away, as on the host.
    fs::write(h.join("suid"), "x").unwrap();
    fs::set_permissions(h.join("suid"), fs::Permissions::from_mode(0o6777)).unwrap();
    let at = g.clone();
    as_user(1235, Box::new(move || fs::write(at.join("suid"), "yy").unwrap()));
    assert_eq!(fs::metadata(h.join("suid")).unwrap().mode() & 0o7777, 0o777);

    // Times and extended attributes.
    let t = std::time::UNIX_EPOCH + std::time::Duration::new(1_000_000, 5_000);
    let f = fs::OpenOptions::new().write(true).open(g.join("mine")).unwrap();
    f.set_modified(t).unwrap();
    assert_eq!(fs::metadata(h.join("mine")).unwrap().modified().unwrap(), t);
    rustix::fs::setxattr(g.join("mine"), "user.k", b"v", rustix::fs::XattrFlags::empty()).unwrap();
    let mut b = [0u8; 8];
    assert_eq!(rustix::fs::getxattr(h.join("mine"), "user.k", &mut b[..]).unwrap(), 1);
    assert_eq!(
        rustix::fs::setxattr(g.join("mine"), "trusted.k", b"v", rustix::fs::XattrFlags::empty()),
        Err(rustix::io::Errno::OPNOTSUPP)
    );

    // Devices cannot be made, and a FIFO is the guest's own.
    let dir = fs::File::open(&g).unwrap();
    let null = rustix::fs::makedev(1, 3);
    let made = rustix::fs::mknodat(&dir, "null", rustix::fs::FileType::CharacterDevice, Mode::RUSR, null);
    assert_eq!(made, Err(rustix::io::Errno::PERM));
    rustix::fs::mknodat(&dir, "fifo", rustix::fs::FileType::Fifo, Mode::RUSR | Mode::WUSR, 0).unwrap();
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(0o4000)
        .open(g.join("fifo"))
        .unwrap();
}

#[test]
fn a_read_only_share_refuses_changes() {
    if !root() {
        return;
    }
    let host = tempfile::tempdir().unwrap();
    fs::write(host.path().join("f"), "x").unwrap();
    let m = mount_dir(
        host.path(),
        Options {
            read_only: true,
            immutable: false,
        },
    );
    assert_eq!(fs::read_to_string(m.at.join("f")).unwrap(), "x");
    assert_eq!(errno(fs::write(m.at.join("f"), "y")), 30);
    assert_eq!(errno(fs::write(m.at.join("new"), "y")), 30);
    assert_eq!(errno(fs::remove_file(m.at.join("f"))), 30);
    assert_eq!(
        errno(fs::set_permissions(m.at.join("f"), fs::Permissions::from_mode(0o777))),
        30
    );
}

#[test]
fn files_are_named_by_their_position_and_removal_frees_them() {
    if !root() {
        return;
    }
    let host = tempfile::tempdir().unwrap();
    let files: Vec<fs::File> = (0..3)
        .map(|n| {
            let p = host.path().join(format!("layer-{n}"));
            fs::write(&p, format!("data {n}")).unwrap();
            fs::File::open(&p).unwrap()
        })
        .collect();
    let m = mount(|c| {
        let fds: Vec<_> = files.iter().map(|f| f.as_fd()).collect();
        let options = Options {
            read_only: true,
            immutable: true,
        };
        c.files(7, &fds, options).unwrap();
    });
    let mut names: Vec<_> = fs::read_dir(&m.at).unwrap().map(|e| e.unwrap().file_name()).collect();
    names.sort();
    assert_eq!(names, ["0", "1", "2"]);
    assert_eq!(fs::read_to_string(m.at.join("2")).unwrap(), "data 2");
    assert!(fs::metadata(m.at.join("3")).is_err());
    assert!(fs::metadata(m.at.join("01")).is_err());

    let held = fs::File::open(m.at.join("0")).unwrap();
    m.control.remove(7).unwrap();
    m.control.remove(8).unwrap();
    let open = fs::read_dir(format!("/proc/{}/fd", m.server.id()))
        .unwrap()
        .filter_map(|e| fs::read_link(e.unwrap().path()).ok())
        .filter(|p| p.starts_with(host.path()))
        .count();
    assert_eq!(open, 0, "nothing of the share is open");
    assert!(held.read_exact_at(&mut [0; 1], 0).is_err() || fs::metadata(m.at.join("1")).is_err());
}

#[test]
fn the_server_sees_none_of_the_host() {
    if !root() {
        return;
    }
    let host = tempfile::tempdir().unwrap();
    let m = mount_dir(host.path(), Options::default());
    // The test harness runs the server in a thread; its own main thread is not sandboxed.
    let pid = m.server.id();
    let thread = fs::read_dir(format!("/proc/{pid}/task"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| !p.ends_with(pid.to_string()))
        .unwrap();
    let mounts = fs::read_to_string(thread.join("mountinfo")).unwrap();
    assert_eq!(mounts.lines().count(), 1, "{mounts}");
    let status = fs::read_to_string(thread.join("status")).unwrap();
    let field = |name: &str| {
        let line = status.lines().find(|l| l.starts_with(name)).unwrap();
        line.split_whitespace().nth(1).unwrap().to_string()
    };
    // CHOWN, DAC_OVERRIDE, FOWNER, FSETID, SETGID, SETUID, SETFCAP.
    assert_eq!(field("CapEff:"), "00000000800000db");
    assert_eq!(field("CapBnd:"), "00000000800000db");
    assert_eq!(field("NoNewPrivs:"), "1");
}
