//! Pods over a worker played by the test: `cat` stands for its process, and ends when the
//! test closes the worker's side.

use std::io::Read;
use std::process::{Command, Stdio as ChildStdio};
use std::sync::mpsc::{Receiver, channel};

use super::*;
use crate::service::PodInfo;

/// The worker's side of the channels.
struct Fake {
    lines: Lines<UnixStream>,
    tx: UnixStream,
    fds: OwnedFd,
    _alive: std::process::ChildStdin,
}

impl Fake {
    fn read(&mut self) -> ToWorker {
        self.lines.read().unwrap().expect("the shim's command")
    }

    fn say(&mut self, m: &FromWorker) {
        send(&mut self.tx, m).unwrap();
    }

    fn reply(&mut self, req: u64, error: Option<&str>) {
        self.say(&FromWorker::Reply {
            req,
            error: error.map(String::from),
            usage: None,
        });
    }

    /// Reads a container's start and its stdio, and answers it.
    fn started(&mut self) -> (ContainerStart, fdpass::ExecFds) {
        let ToWorker::Container { start, .. } = self.read() else {
            panic!("not a container");
        };
        let (id, fds) = fdpass::recv(&self.fds).unwrap();
        assert_eq!(id, start.id);
        self.say(&FromWorker::ExecStarted { id });
        (*start, fds)
    }

    fn exited(&mut self, id: u32, code: i32) {
        self.say(&FromWorker::ExecExited { id, code, oom: false });
    }

    /// Its VMM runs. The tests share nothing, so any descriptor does as the listener.
    fn running(&mut self) {
        let f = File::open("/dev/null").unwrap();
        fdpass::send(&self.fds, 0, [Some(f.as_fd()), None, None]).unwrap();
        self.say(&FromWorker::Started {});
    }
}

/// A pod whose boots each send their [`Fake`] and shape.
fn pod() -> (Arc<Pod>, Receiver<(Fake, Shape)>) {
    let (tx, boots) = channel();
    let tx = Mutex::new(tx);
    let boot: Boot = Box::new(move |v, shape| {
        let mut child = Command::new("cat")
            .stdin(ChildStdio::piped())
            .stdout(ChildStdio::null())
            .spawn()
            .unwrap();
        let (ours, theirs) = UnixStream::pair().unwrap();
        let (fds, their_fds) = fdpass::pair().unwrap();
        let mut fake = Fake {
            lines: Lines::new(theirs.try_clone().unwrap()),
            tx: theirs,
            fds: their_fds,
            _alive: child.stdin.take().unwrap(),
        };
        fake.say(&FromWorker::Ready {});
        lock(&tx).send((fake, shape)).unwrap();
        let pid = rustix::process::Pid::from_child(&child);
        let worker = Worker {
            pidfd: rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()).unwrap(),
            child,
            tx: ours,
            fds,
            vm_dir: "/nonexistent/vm".into(),
        };
        let shares = || Err(Error::Internal("no shares here".into()));
        Vm::new(worker, v.layers.clone(), shape, Box::new(shares))
    });
    (Arc::new(Pod::new(boot)), boots)
}

fn launch(mib: u64) -> VmLaunch {
    VmLaunch {
        settings: Settings {
            default_cpus: 1,
            max_cpus: 2,
            default_memory_mib: 128,
            max_memory_mib: Some(1024),
            ..Settings::default()
        },
        process: kiln_proto::Process {
            entrypoint: vec!["sh".into()],
            ..Default::default()
        },
        layers: vec!["/layer".into()],
        limits: Limits {
            memory_bytes: Some(mib << 20),
            ..Limits::default()
        },
        pod: PodInfo::default(),
        ..VmLaunch::default()
    }
}

/// Starts `c` against `fake`.
fn start(c: &Arc<dyn Process>, fake: &mut Fake) -> (ContainerStart, fdpass::ExecFds) {
    let c = c.clone();
    let started = std::thread::spawn(move || c.start());
    let got = fake.started();
    started.join().unwrap().unwrap();
    got
}

#[test]
fn containers_share_a_vm_that_grows_and_shrinks() {
    let (pod, boots) = pod();
    let app = pod.container(&launch(256), &Stdio::default(), false).unwrap();
    let (mut fake, shape) = boots.recv().unwrap();
    assert_eq!((shape.memory_mib, shape.hotplug_mib), (320, 640));
    fake.running();
    let (first, _) = start(&app, &mut fake);
    assert_eq!((first.layers, first.first_volume), (Layers::Disks {}, 0));

    let sidecar = pod.container(&launch(100), &Stdio::default(), false).unwrap();
    assert!(boots.try_recv().is_err(), "the same VM");
    let c = sidecar.clone();
    let started = std::thread::spawn(move || c.start());
    // Room for it first.
    let ToWorker::Plug { req, mib: 128 } = fake.read() else {
        panic!("no memory for the second container");
    };
    fake.reply(req, None);
    let (second, _) = fake.started();
    started.join().unwrap().unwrap();
    assert_ne!(first.id, second.id);

    // A resize up plugs, then changes the limit.
    let resize = |mib: u64| {
        let c = app.clone();
        std::thread::spawn(move || {
            c.update(&|l| Limits {
                memory_bytes: Some(mib << 20),
                ..l
            })
        })
    };
    let r = resize(500);
    let ToWorker::Plug { req, mib: 384 } = fake.read() else {
        panic!("no memory for the resize");
    };
    fake.reply(req, None);
    let ToWorker::Update { req, update } = fake.read() else {
        panic!("no update");
    };
    assert_eq!((update.id, update.limits.memory_bytes), (first.id, Some(500 << 20)));
    fake.reply(req, None);
    r.join().unwrap().unwrap();
    // Down, the other way around; one the guest refuses changes nothing.
    let r = resize(64);
    let ToWorker::Update { req, .. } = fake.read() else {
        panic!("no update first");
    };
    fake.reply(req, Some("in use"));
    assert!(r.join().unwrap().unwrap_err().to_string().contains("in use"));
    let r = resize(256);
    let ToWorker::Update { req, .. } = fake.read() else {
        panic!("no update first");
    };
    fake.reply(req, None);
    let ToWorker::Plug { req, mib: 128 } = fake.read() else {
        panic!("the memory is not given back");
    };
    fake.reply(req, None);
    r.join().unwrap().unwrap();
    // More than the VM can hold.
    let e = resize(2048).join().unwrap().unwrap_err().to_string();
    assert!(e.contains("max_memory_mib"), "{e}");

    // The sidecar's end gives back what it had.
    fake.exited(second.id, 3);
    let c = sidecar.clone();
    let waited = std::thread::spawn(move || c.wait());
    let ToWorker::Plug { req, mib: 0 } = fake.read() else {
        panic!("the memory is not given back");
    };
    fake.reply(req, None);
    assert_eq!(waited.join().unwrap(), 3);
    assert!(matches!(sidecar.update(&|_| Limits::default()), Ok(())), "nothing runs");
}

#[test]
fn a_vm_that_ends_takes_its_containers_and_is_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("err");
    rustix::fs::mknodat(
        rustix::fs::CWD,
        &fifo,
        rustix::fs::FileType::Fifo,
        Mode::from_raw_mode(0o600),
        0,
    )
    .unwrap();
    let mut log = OpenOptions::new().read(true).write(true).open(&fifo).unwrap();
    let stdio = Stdio {
        stderr: fifo.display().to_string(),
        ..Stdio::default()
    };
    let (pod, boots) = pod();
    let c = pod.container(&launch(64), &stdio, false).unwrap();
    let (mut fake, _) = boots.recv().unwrap();
    fake.running();
    let (_, fds) = start(&c, &mut fake);
    assert!(fds.stdin.is_none() && fds.stdout.is_none() && fds.stderr.is_some());
    fake.say(&FromWorker::Ended {
        why: vec!["the pod's VM ended".into()],
    });
    drop(fake);
    assert_eq!(c.wait(), EXIT_LOST);
    let mut line = [0u8; 25];
    log.read_exact(&mut line).unwrap();
    assert_eq!(&line, b"kiln: the pod's VM ended\n");
    assert!(matches!(c.stats(), Err(Error::NotFound(_))));

    // The next container boots another.
    let c = pod.container(&launch(64), &stdio, false).unwrap();
    let (mut fake, _) = boots.recv().unwrap();
    fake.running();
    start(&c, &mut fake);
    // The pod's end kills it, after which nothing starts.
    let p = pod.clone();
    let stopped = std::thread::spawn(move || p.stop());
    assert_eq!(fake.read(), ToWorker::Kill {});
    drop(fake);
    stopped.join().unwrap();
    assert_eq!(c.wait(), KILLED);
    assert!(pod.container(&launch(64), &stdio, false).is_err());
}

#[test]
fn signals_before_and_after_the_start() {
    let (pod, boots) = pod();
    let c = pod.container(&launch(64), &Stdio::default(), false).unwrap();
    let (mut fake, _) = boots.recv().unwrap();
    fake.running();
    c.signal(15).unwrap();
    assert_eq!(c.wait(), 143);
    assert!(c.start().is_err(), "it was killed");

    let c = pod.container(&launch(64), &Stdio::default(), false).unwrap();
    let (s, _) = start(&c, &mut fake);
    c.signal(SIGKILL).unwrap();
    assert_eq!(fake.read(), ToWorker::ExecSignal { id: s.id, signal: 9 });
    fake.exited(s.id, 137);
    assert_eq!(c.wait(), 137);

    // A start that the guest refuses ends the container.
    let c = pod.container(&launch(64), &Stdio::default(), false).unwrap();
    let r = c.clone();
    let started = std::thread::spawn(move || r.start());
    let ToWorker::Container { start, .. } = fake.read() else {
        panic!("no container");
    };
    fake.say(&FromWorker::ExecFailed {
        id: start.id,
        message: "sh: not found".into(),
    });
    let e = started.join().unwrap().unwrap_err().to_string();
    assert!(e.contains("not found"), "{e}");
    assert_eq!(c.wait(), EXIT_LOST);
}
