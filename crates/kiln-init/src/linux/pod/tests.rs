//! Pod mode without a VM: this test binary again, as PID 1 of namespaces of its own, with
//! the host's side of the protocol played by a thread on Unix sockets. Needs root (it
//! says so and passes without); limits are tested in a VM, as this machine's cgroup
//! controllers are its own.

use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::channel;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use kiln_proto::{
    CpuQuota, ExecContainer, ExecSignal, ExecStream, ExitMethod, FileEntry, Layers, Mode, PROTOCOL_VERSION, Privileges,
    Scratch, Shutdown, StatsRequest, Volume, port, read_message, write_message,
};
use kiln_share::{Options, Share};

use super::*;

/// The directory of the test's sockets; set, it also makes the test the guest.
pub const HOST: &str = "KILN_INIT_TEST_HOST";
/// Docker's default capabilities.
const CAPS: u64 = 0xa80425fb;

fn config() -> Config {
    Config {
        process: kiln_proto::Process::default(),
        stop_signal: 15,
        tty: None,
        interactive: false,
        hostname: "web-0".into(),
        network: None,
        layers: 1,
        scratch: Scratch { size_bytes: 1 << 30 },
        exit_method: ExitMethod::Poweroff,
        shutdown_grace_secs: 1,
        volumes: Vec::new(),
        pod_disk: None,
        services: Vec::new(),
        ready_timeout_ms: None,
        mode: Mode::Pod,
        disks: Vec::new(),
        source_date_epoch: None,
    }
}

/// A root filesystem with a shell and a few tools, from this machine's.
fn rootfs(at: &Path) {
    let tools = [
        "bash", "cat", "ls", "id", "sleep", "stat", "mknod", "mkdir", "touch", "tty", "chown", "rm", "mv",
    ];
    for dir in ["bin", "etc", "proc", "data"] {
        std::fs::create_dir_all(at.join(dir)).unwrap();
    }
    let mut libs = std::collections::BTreeSet::new();
    for t in tools {
        let from = ["/usr/bin", "/bin"]
            .iter()
            .map(|d| Path::new(d).join(t))
            .find(|p| p.exists())
            .unwrap();
        std::fs::copy(&from, at.join("bin").join(t)).unwrap();
        let ldd = Command::new("ldd").arg(&from).output().unwrap().stdout;
        let ldd = String::from_utf8(ldd).unwrap();
        libs.extend(
            ldd.split_whitespace()
                .filter(|w| w.starts_with('/'))
                .map(str::to_string),
        );
    }
    for l in libs {
        let to = at.join(&l[1..]);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::copy(&l, to).unwrap();
    }
    std::fs::write(
        at.join("etc/passwd"),
        "root:x:0:0::/root:/bin/bash\napp:x:1000:1000::/home/app:/bin/bash\n",
    )
    .unwrap();
    std::fs::write(at.join("etc/group"), "root:x:0:\napp:x:1000:\nextra:x:50:app\n").unwrap();
}

fn erofs(tree: &Path, out: &Path) {
    let tar = Command::new("tar")
        .args(["--numeric-owner", "--owner=0", "--group=0", "-C"])
        .arg(tree)
        .args(["-c", "."])
        .output()
        .unwrap();
    assert!(tar.status.success());
    let file = std::fs::File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(out)
        .unwrap();
    let mut w = kiln_erofs::LayerWriter::new(file, out.parent().unwrap(), kiln_erofs::Limits::default()).unwrap();
    w.append_tar(&tar.stdout[..]).unwrap();
    w.finish(&BTreeMap::new()).unwrap();
}

/// By process and stream: what it wrote, and whether it is closed.
type Outputs = HashMap<(u32, u8), (Vec<u8>, bool)>;

#[derive(Default)]
struct Streams {
    out: Mutex<Outputs>,
    changed: Condvar,
}

/// The host's side.
struct Host {
    control: UnixStream,
    streams: Arc<Streams>,
    shares: Arc<Mutex<HashMap<u32, Share>>>,
    messages: Vec<GuestMessage>,
}

impl Host {
    fn listen(dir: &Path) -> impl FnOnce() -> Host + use<> {
        let bind = |p: u32| UnixListener::bind(dir.join(p.to_string())).unwrap();
        let (control, exec, share) = (bind(port::CONTROL), bind(port::EXEC), bind(port::SHARE));
        let streams = Arc::new(Streams::default());
        let shares: Arc<Mutex<HashMap<u32, Share>>> = Arc::default();
        let (s, all) = (streams.clone(), shares.clone());
        std::thread::spawn(move || {
            for sock in exec.incoming() {
                let (mut sock, s) = (sock.unwrap(), s.clone());
                std::thread::spawn(move || {
                    let mut head = [0; kiln_proto::EXEC_HEADER];
                    sock.read_exact(&mut head).unwrap();
                    let (id, stream) = ExecStream::parse(head).unwrap();
                    let key = (id, stream as u8);
                    let mut buf = [0u8; 4096];
                    loop {
                        let n = sock.read(&mut buf).unwrap_or(0);
                        let mut out = s.out.lock().unwrap();
                        let e = out.entry(key).or_default();
                        e.0.extend_from_slice(&buf[..n]);
                        e.1 = n == 0;
                        s.changed.notify_all();
                        if n == 0 {
                            return;
                        }
                    }
                });
            }
        });
        std::thread::spawn(move || {
            for sock in share.incoming() {
                let mut sock = sock.unwrap();
                let mut id = [0; 4];
                sock.read_exact(&mut id).unwrap();
                let share = all.lock().unwrap().remove(&u32::from_le_bytes(id)).unwrap();
                std::thread::spawn(move || kiln_share::serve(Arc::new(share), sock));
            }
        });
        move || Host {
            control: control.accept().unwrap().0,
            streams,
            shares,
            messages: Vec::new(),
        }
    }

    fn send(&mut self, m: HostMessage) {
        write_message(&mut self.control, &m).unwrap();
    }

    /// Reads messages until one fits `want`; the others stay for later.
    fn wait<T>(&mut self, want: impl Fn(&GuestMessage) -> Option<T>) -> T {
        loop {
            if let Some((n, t)) = self
                .messages
                .iter()
                .enumerate()
                .find_map(|(n, m)| want(m).map(|t| (n, t)))
            {
                self.messages.remove(n);
                return t;
            }
            let m = read_message::<_, GuestMessage>(&mut self.control)
                .unwrap()
                .expect("init closed the control channel");
            self.messages.push(m);
        }
    }

    fn started(&mut self, id: u32) {
        let r = self.wait(|m| match m {
            GuestMessage::ExecStarted(s) if s.id == id => Some(Ok(())),
            GuestMessage::ExecFailed(f) if f.id == id => Some(Err(f.clone())),
            _ => None,
        });
        r.unwrap_or_else(|f| panic!("{id} did not start: {f:?}"));
    }

    fn failed(&mut self, id: u32) -> ExecFailed {
        self.wait(|m| match m {
            GuestMessage::ExecFailed(f) if f.id == id => Some(f.clone()),
            GuestMessage::ExecStarted(s) if s.id == id => panic!("{id} started"),
            _ => None,
        })
    }

    fn exited(&mut self, id: u32) -> ExecExited {
        self.wait(|m| match m {
            GuestMessage::ExecExited(e) if e.id == id => Some(*e),
            _ => None,
        })
    }

    fn output(&self, id: u32, stream: ExecStream, until: impl Fn(&str, bool) -> bool) -> String {
        let out = self.streams.out.lock().unwrap();
        let done = |m: &mut Outputs| {
            let (b, closed) = m.get(&(id, stream as u8)).cloned().unwrap_or_default();
            !until(&String::from_utf8_lossy(&b), closed)
        };
        let (out, late) = self
            .streams
            .changed
            .wait_timeout_while(out, Duration::from_secs(10), done)
            .unwrap();
        let got = out
            .get(&(id, stream as u8))
            .map(|(b, _)| String::from_utf8_lossy(b).into_owned());
        assert!(!late.timed_out(), "output of {id} so far: {got:?}");
        got.unwrap_or_default()
    }

    /// Runs `script` in container `c` as an exec: its output and exit code.
    fn sh(&mut self, id: u32, c: u32, user: Option<&str>, script: &str) -> (String, i32) {
        let mut process = shell(script);
        process.user = user.map(str::to_string);
        self.send(HostMessage::ExecStart(ExecStart {
            id,
            process,
            tty: None,
            stdin: false,
            container: Some(ExecContainer {
                id: c,
                privileges: privileges(),
            }),
        }));
        self.started(id);
        let e = self.exited(id);
        let out = self.output(id, ExecStream::Stdout, |_, closed| closed);
        let err = self.output(id, ExecStream::Stderr, |_, closed| closed);
        (out + &err, e.code)
    }
}

fn shell(script: &str) -> kiln_proto::Process {
    kiln_proto::Process {
        entrypoint: vec!["/bin/bash".into(), "-c".into(), script.into()],
        env: vec!["PATH=/bin".into()],
        ..kiln_proto::Process::default()
    }
}

fn privileges() -> Privileges {
    Privileges {
        capabilities: CAPS,
        no_new_privileges: true,
        groups: vec![777],
    }
}

fn container(id: u32, script: &str) -> ContainerStart {
    ContainerStart {
        id,
        process: shell(script),
        privileges: privileges(),
        layers: Layers::Disks {},
        volumes: Vec::new(),
        first_volume: 0,
        limits: Limits::default(),
        cpus: 1,
        pod_pids: false,
        tty: None,
        stdin: false,
    }
}

fn volume(path: &str, kind: VolumeKind) -> Volume {
    Volume {
        path: path.into(),
        kind,
        read_only: false,
    }
}

#[test]
fn a_pods_containers_run_side_by_side() {
    if std::env::var_os(HOST).is_some() {
        return guest();
    }
    if !rustix::process::geteuid().is_root() || !Path::new("/dev/fuse").exists() {
        eprintln!("skipped: needs root and /dev/fuse");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    // Made here, as the namespaces the test runs in are gone when it ends.
    let made = std::fs::create_dir("/kiln").is_ok();
    // A cgroup of the test's own is the guest's root one. What runs is in one below it: a
    // cgroup with processes of its own, other than the real root, can't pass controllers on.
    let mounts = std::fs::read_to_string("/proc/mounts").unwrap();
    let cgroup2 = mounts
        .lines()
        .map(|l| l.split(' ').collect::<Vec<_>>())
        .find(|f| f[2] == "cgroup2")
        .expect("a cgroup2 mount");
    let cgroup = Path::new(cgroup2[1]).join(format!("kiln-init-test-{}", std::process::id()));
    std::fs::create_dir_all(cgroup.join("init")).unwrap();
    let status = Command::new("/bin/sh")
        .args([
            "-c",
            "echo 0 > \"$0/cgroup.procs\" && exec unshare --cgroup /bin/sh -c \
             'echo 0 > \"$0/init/cgroup.procs\" && exec unshare \"$@\"' \"$0\" \"$@\"",
        ])
        .arg(&cgroup)
        .args(["--mount", "--pid", "--fork", "--net", "--uts", "--ipc", "--mount-proc"])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", "linux::pod::tests::a_pods_containers_run_side_by_side"])
        .args(["--nocapture", "--test-threads=1"])
        .env(HOST, dir.path())
        .status()
        .unwrap();
    for c in std::fs::read_dir(&cgroup).unwrap().flatten().map(|e| e.path()) {
        let _ = std::fs::remove_dir(c);
    }
    let _ = std::fs::remove_dir(&cgroup);
    if made {
        let _ = std::fs::remove_dir("/kiln");
    }
    assert!(status.success(), "{status}");
}

fn guest() {
    let dir = PathBuf::from(std::env::var_os(HOST).unwrap());
    let accept = Host::listen(&dir);
    super::super::CONTROL
        .set(Mutex::new(
            sys::Vsock::connect(kiln_proto::HOST_CID, port::CONTROL).unwrap(),
        ))
        .unwrap();
    let mut host = accept();
    // What stage 3 mounts, on tmpfs and without disks.
    mount("tmpfs", "/kiln", "tmpfs", MountFlags::empty(), None).unwrap();
    for d in ["/kiln/layers/0", "/kiln/rw", crate::overlay::EMPTY_LOWER] {
        std::fs::create_dir_all(d).unwrap();
    }
    rootfs(Path::new("/kiln/layers/0"));
    let image = dir.join("layer.erofs");
    std::fs::write("/kiln/layers/0/etc/which", "shared").unwrap();
    erofs(Path::new("/kiln/layers/0"), &image);
    std::fs::write("/kiln/layers/0/etc/which", "disk").unwrap();

    // On a host with cgroup v2 alone the hierarchy is there already, and it can't be mounted
    // on itself.
    mount("tmpfs", super::super::cgroup::ROOT, "tmpfs", MountFlags::empty(), None).unwrap();

    let (events, rx) = channel();
    let reader = events.clone();
    let mut from_host = super::super::CONTROL
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .try_clone()
        .unwrap();
    std::thread::spawn(move || {
        while let Ok(Some(m)) = read_message::<_, HostMessage>(&mut from_host) {
            if reader.send(Event::Host(m)).is_err() {
                return;
            }
        }
    });
    let play = std::thread::spawn(move || {
        scenario(&mut host, &dir, &image);
        host.send(HostMessage::Shutdown(Shutdown { grace_secs: 1 }));
    });
    // The host's panics end the test, not init's wait for it.
    std::thread::spawn(move || {
        if play.join().is_err() {
            std::process::exit(1);
        }
    });
    assert_eq!(PROTOCOL_VERSION, 5);
    serve(&config(), events, &rx).unwrap();
    assert_eq!(std::fs::read_dir(FILES).unwrap().count(), 0);
}

fn scenario(h: &mut Host, dir: &Path, image: &Path) {
    // An init container that leaves something in a shared emptyDir, then two that run
    // together: one from the disks, one whose image comes over a share.
    let shared = || {
        volume(
            "/shared",
            VolumeKind::EmptyDir {
                name: "work".into(),
                sub_path: None,
            },
        )
    };
    let mut c = container(1, "echo from-init > /shared/f; cat /etc/which; exit 3");
    c.volumes = vec![shared()];
    h.send(HostMessage::ContainerStart(Box::new(c)));
    h.started(1);
    let e = h.exited(1);
    assert_eq!((e.signaled, e.code, e.oom), (false, 3, false));
    assert_eq!(h.output(1, ExecStream::Stdout, |_, closed| closed), "disk");

    let host_dir = dir.join("csi");
    std::fs::create_dir(&host_dir).unwrap();
    std::fs::write(host_dir.join("seen"), "csi").unwrap();
    std::fs::set_permissions(&host_dir, std::fs::Permissions::from_mode(0o777)).unwrap();
    let one = dir.join("one-file");
    std::fs::write(&one, "just one").unwrap();
    let open = |p: &Path| std::fs::File::open(p).unwrap().into();
    {
        let mut s = h.shares.lock().unwrap();
        let layers = Options {
            read_only: true,
            immutable: true,
        };
        s.insert(1, Share::files(vec![open(image)], layers).unwrap());
        s.insert(2, Share::directory(open(&host_dir), Options::default()).unwrap());
        s.insert(3, Share::files(vec![open(&one)], Options::default()).unwrap());
    }

    let term = "trap 'echo bye; exit 0' TERM; echo up; while :; do sleep 0.05; done";
    let mut main = container(2, term);
    main.volumes = vec![
        shared(),
        volume(
            "/dev/shm",
            VolumeKind::Tmpfs {
                size_bytes: Some(1 << 20),
                name: Some("mem".into()),
            },
        ),
    ];
    main.limits.cpu_quota = None;
    h.send(HostMessage::ContainerStart(Box::new(main)));

    let files = FileUpdate {
        volume: 9,
        files: vec![FileEntry {
            path: "key".into(),
            mode: 0o444,
            data: b"value".to_vec(),
            uid: 0,
            gid: 0,
            append: false,
        }],
        commit: true,
    };
    h.send(HostMessage::FileUpdate(files.clone()));
    let mut side = container(3, term);
    side.layers = Layers::Share { share: 1, count: 1 };
    side.first_volume = 7;
    side.process.working_dir = Some("/made/for/it".into());
    side.volumes = vec![
        shared(),
        volume("/csi", VolumeKind::Share { share: 2, file: false }),
        volume("/cfg", VolumeKind::Files { file: false }),
        volume("/etc/one", VolumeKind::Share { share: 3, file: true }),
        volume(
            "/sub",
            VolumeKind::EmptyDir {
                name: "work".into(),
                sub_path: Some("a/b".into()),
            },
        ),
        volume(
            "/mem",
            VolumeKind::Tmpfs {
                size_bytes: Some(1 << 20),
                name: Some("mem".into()),
            },
        ),
    ];
    side.volumes[3].read_only = true;
    h.send(HostMessage::ContainerStart(Box::new(side)));
    h.started(2);
    h.started(3);
    h.output(2, ExecStream::Stdout, |s, _| s == "up\n");
    h.output(3, ExecStream::Stdout, |s, _| s == "up\n");

    // Each has its own root and PID namespace; they share the hostname and volumes.
    assert_eq!(
        h.sh(10, 2, None, "cat /etc/which /etc/hostname"),
        ("diskweb-0\n".into(), 0)
    );
    assert_eq!(
        h.sh(
            11,
            3,
            None,
            "cat /etc/which /etc/hostname; ls -d /made/for/it; echo $$ > /shared/pid; [ $$ -lt 100 ]"
        ),
        ("sharedweb-0\n/made/for/it\n".into(), 0)
    );
    let (out, _) = h.sh(
        12,
        3,
        None,
        "read -r c < /proc/1/cmdline; echo ${c:0:9}; ls /proc | grep -c x",
    );
    assert!(out.starts_with("/bin/bash"), "{out}");
    assert_eq!(
        h.sh(13, 3, None, "cat /shared/f /csi/seen /cfg/key /etc/one").0,
        "from-init\ncsivaluejust one"
    );

    // Writes land where they should.
    assert_eq!(
        h.sh(14, 3, None, "echo x > /csi/made; echo y > /sub/deep; echo z > /mem/m")
            .1,
        0
    );
    assert_eq!(std::fs::read_to_string(host_dir.join("made")).unwrap(), "x\n");
    assert_eq!(
        h.sh(15, 2, None, "cat /shared/a/b/deep /dev/shm/m"),
        ("y\nz\n".into(), 0)
    );
    for (n, script) in [
        "echo > /cfg/key",
        "echo > /etc/one",
        "echo 1 > /proc/sys/kernel/panic",
        "mkdir /sys/fs/cgroup/x",
        "mknod /dev/disk b 8 0",
        "echo > /sys/kernel/uevent_helper",
    ]
    .into_iter()
    .enumerate()
    {
        assert_ne!(h.sh(20 + n as u32, 3, None, script).1, 0, "{script}");
    }

    // Users: from the image, with the image's and the pod's groups, and no way up.
    let (out, _) = h.sh(30, 3, Some("app"), "id; echo; cat /proc/self/status");
    assert!(
        out.starts_with("uid=1000(app) gid=1000(app) groups=1000(app),50(extra),777"),
        "{out}"
    );
    assert!(out.contains("NoNewPrivs:\t1"), "{out}");
    let bounding = format!("CapBnd:\t{:016x}", CAPS & !(1 << 27));
    assert!(out.contains(&bounding), "{out}");

    // An update reaches a running container.
    let mut newer = files;
    newer.files[0].data = b"newer".to_vec();
    h.send(HostMessage::FileUpdate(newer));
    assert_eq!(h.sh(31, 3, None, "cat /cfg/key").0, "newer");

    // A terminal is the container's own.
    h.send(HostMessage::ExecStart(ExecStart {
        id: 32,
        process: shell("tty; stat -c %U /dev/pts/0"),
        tty: Some(WindowSize { rows: 24, cols: 80 }),
        stdin: true,
        container: Some(ExecContainer {
            id: 2,
            privileges: privileges(),
        }),
    }));
    h.started(32);
    assert_eq!(h.exited(32).code, 0);
    assert_eq!(
        h.output(32, ExecStream::Tty, |_, closed| closed),
        "/dev/pts/0\r\nroot\r\n"
    );

    // Usage, for what runs.
    for (id, running) in [(3, true), (1, false)] {
        h.send(HostMessage::StatsRequest(StatsRequest { id }));
        let s = h.wait(|m| match m {
            GuestMessage::Stats(s) if s.id == id => Some(s.usage.clone()),
            _ => None,
        });
        assert_eq!(s.is_some_and(|u| u.cpu_usage_us > 0), running, "{id}");
    }

    // What cannot start says why, and leaves nothing.
    let mut bad = container(40, "true");
    bad.process.entrypoint = vec!["/no/such".into()];
    h.send(HostMessage::ContainerStart(Box::new(bad)));
    assert_eq!(h.failed(40).errno, Some(2));
    let mut bad = container(41, "true");
    bad.volumes = vec![volume("/v", VolumeKind::Files { file: false })];
    h.send(HostMessage::ContainerStart(Box::new(bad)));
    assert!(h.failed(41).message.contains("sent none of its files"));
    let mut bad = container(42, "true");
    bad.limits.cpu_quota = Some(CpuQuota {
        quota_us: 50_000,
        period_us: 100_000,
    });
    if !Path::new("/sys/fs/cgroup/cpu.max").exists() {
        h.send(HostMessage::ContainerStart(Box::new(bad)));
        h.wait(|m| match m {
            GuestMessage::ExecFailed(f) if f.id == 42 => Some(()),
            GuestMessage::ExecStarted(s) if s.id == 42 => Some(()),
            _ => None,
        });
    }

    // A container stops on its signal; one that left something behind takes it along,
    // execs included, and the other goes on.
    h.send(HostMessage::ExecStart(ExecStart {
        id: 50,
        process: shell("sleep 1000"),
        tty: None,
        stdin: false,
        container: Some(ExecContainer {
            id: 3,
            privileges: privileges(),
        }),
    }));
    h.started(50);
    h.send(HostMessage::ExecSignal(ExecSignal { id: 3, sig: 15 }));
    let e = h.exited(3);
    assert_eq!((e.signaled, e.code), (false, 0));
    assert_eq!(h.output(3, ExecStream::Stdout, |_, closed| closed), "up\nbye\n");
    assert!(h.exited(50).signaled);
    assert!(!Path::new("/kiln/c/3").exists() && !Path::new("/kiln/rw/c/3").exists());
    let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap();
    assert!(
        !mounts.contains("/kiln/c/3") && !mounts.lines().any(|l| l.starts_with("kiln ")),
        "{mounts}"
    );
    assert_eq!(h.sh(51, 2, None, "cat /shared/a/b/deep").0, "y\n");
    h.send(HostMessage::ExecStart(ExecStart {
        id: 52,
        process: shell("true"),
        tty: None,
        stdin: false,
        container: Some(ExecContainer {
            id: 3,
            privileges: privileges(),
        }),
    }));
    assert!(h.failed(52).message.contains("not running"));

    // SIGKILL.
    h.send(HostMessage::ExecSignal(ExecSignal { id: 2, sig: 9 }));
    let e = h.exited(2);
    assert_eq!((e.signaled, e.code), (true, 9));
}
