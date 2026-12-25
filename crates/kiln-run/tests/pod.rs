//! A pod's VM (protocol version 4) on real VMMs: containers that share it, one of them from
//! a share, with a host directory, stats, an OOM kill, and a VM that grows. See
//! `support/mod.rs` for what it needs.
#![cfg(target_os = "linux")]

mod support;

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kiln_proto::{
    CAP_SYS_ADMIN, Config, ContainerStart, ContainerUpdate, ExecContainer, ExecStart, Layers, Limits, Mode, Privileges,
    Process, Volume, VolumeKind, port,
};
use kiln_run::exec::{ExecEvent, ExecStreams};
use kiln_run::{Handle, Session, SessionOptions, Streams};
use kiln_share::{Options, Share};

use support::{BOOT, Case, END, fixtures};

/// What a process wrote.
#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);

impl Write for Buffer {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Buffer {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

struct Pod {
    handle: Handle,
    next: AtomicU32,
}

/// A process of the pod, started.
struct Running {
    id: u32,
    out: Buffer,
    events: Receiver<(u32, ExecEvent)>,
}

impl Running {
    fn next(&self) -> ExecEvent {
        self.events.recv_timeout(END).expect("the process's next event").1
    }

    /// Its exit code, whether it ran out of memory, and its output.
    fn wait(self) -> (i32, bool, String) {
        let mut oom = false;
        loop {
            match self.next() {
                ExecEvent::Oom => oom = true,
                ExecEvent::Exited(code) => return (code, oom, self.out.text()),
                other => panic!("{other:?}: {}", self.out.text()),
            }
        }
    }

    fn says(&self, what: &str) {
        let end = Instant::now() + END;
        while !self.out.text().contains(what) {
            assert!(Instant::now() < end, "no {what:?} in {:?}", self.out.text());
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn sh(script: &str) -> Process {
    Process {
        entrypoint: ["/bin/busybox", "sh", "-c", script].map(String::from).to_vec(),
        ..Process::default()
    }
}

impl Pod {
    fn started(
        &self,
        start: impl FnOnce(u32, ExecStreams, kiln_run::exec::ExecReport) -> Result<(), String>,
    ) -> Running {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (out, (tx, events)) = (Buffer::default(), channel());
        let streams = ExecStreams {
            stdin: None,
            stdout: Box::new(out.clone()),
            stderr: Some(Box::new(out.clone())),
        };
        start(id, streams, tx).unwrap();
        let r = Running { id, out, events };
        assert_eq!(r.next(), ExecEvent::Started);
        r
    }

    fn container(&self, script: &str, change: impl FnOnce(&mut ContainerStart)) -> Running {
        self.started(|id, streams, report| {
            let mut start = ContainerStart {
                id,
                process: sh(script),
                privileges: Privileges::default(),
                layers: Layers::Disks {},
                volumes: Vec::new(),
                first_volume: 0,
                limits: Limits::default(),
                cpus: 1,
                pod_pids: false,
                tty: None,
                stdin: false,
            };
            change(&mut start);
            self.handle.container(start, streams, report)
        })
    }

    /// Runs `script` in container `of`: its output.
    fn exec(&self, of: u32, script: &str) -> String {
        let r = self.started(|id, streams, report| {
            let start = ExecStart {
                id,
                process: sh(script),
                tty: None,
                stdin: false,
                container: Some(ExecContainer {
                    id: of,
                    privileges: Privileges::default(),
                }),
            };
            self.handle.exec(start, streams, report)
        });
        let (code, _, out) = r.wait();
        assert_eq!(code, 0, "{script}: {out}");
        out.trim().to_string()
    }
}

/// Answers the guest's connections with `shares`, by id from 1.
fn serve(listener: UnixListener, shares: Vec<Arc<Share>>) {
    listener.set_nonblocking(false).unwrap();
    std::thread::spawn(move || {
        for c in listener.incoming() {
            let Ok(mut c): Result<UnixStream, _> = c else { return };
            let mut id = [0u8; kiln_proto::SHARE_HEADER];
            c.read_exact(&mut id).unwrap();
            let share = shares[u32::from_le_bytes(id) as usize - 1].clone();
            std::thread::spawn(move || kiln_share::serve(share, c));
        }
    });
}

fn volume(path: &str, kind: VolumeKind) -> Volume {
    Volume {
        path: path.into(),
        kind,
        read_only: false,
    }
}

fn a_pod(backend: vmkit::Backend) {
    let Some(c) = Case::new(backend) else { return };
    let base = &fixtures().base;
    let host = tempfile::tempdir().unwrap();
    // The container's root has no capabilities, and the directory isn't its own.
    std::fs::set_permissions(host.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
    std::fs::write(host.path().join("from-host"), "of the host\n").unwrap();
    let layers = base.iter().map(|p| std::fs::File::open(p).unwrap().into()).collect();
    let immutable = Options {
        read_only: true,
        immutable: true,
    };
    let shares = vec![
        Arc::new(Share::files(layers, immutable).unwrap()),
        Arc::new(
            Share::directory(
                std::fs::File::open(host.path()).unwrap().into(),
                Options {
                    read_only: false,
                    immutable: false,
                },
            )
            .unwrap(),
        ),
    ];
    let config = Config {
        process: Process::default(),
        mode: Mode::Pod,
        ..c.config(base, &[])
    };
    config.validate().unwrap();
    let mut spec = c.spec(base, &config, None);
    spec.vcpus = 2;
    spec.hotplug_memory_mib = 256;
    spec.cmdline.extend(
        [
            "maxcpus=1",
            "memhp_default_state=online",
            "memory_hotplug.online_policy=auto-movable",
        ]
        .map(String::from),
    );
    let vm = c.vmm.create(&spec).expect("create the VM");
    serve(kiln_run::listen_on(vm.as_ref(), port::SHARE).unwrap(), shares);
    let sink = || Box::new(std::io::sink());
    let session = Session::start(
        vm,
        config,
        Streams {
            stdin: None,
            stdout: sink(),
            stderr: sink(),
        },
        SessionOptions {
            boot_timeout: BOOT,
            exec: true,
            ..SessionOptions::default()
        },
    )
    .unwrap();
    let pod = Pod {
        handle: session.handle(),
        next: AtomicU32::new(1),
    };
    let empty_dir = || {
        volume(
            "/work",
            VolumeKind::EmptyDir {
                name: "work".into(),
                sub_path: None,
            },
        )
    };

    // A sidecar that runs all along, on the VM's own layers.
    let sidecar = pod.container(
        "trap 'exit 7' TERM; echo from the sidecar > /work/a; echo ready; while true; do sleep 0.1; done",
        |s| s.volumes.push(empty_dir()),
    );
    sidecar.says("ready");
    // A container beside it whose image comes from the host as files, with a host directory.
    let app = pod.container(
        "cat /work/a /data/from-host; echo to the host > /data/from-guest; echo pid $$; exit 3",
        |s| {
            s.layers = Layers::Share {
                share: 1,
                count: base.len() as u32,
            };
            s.volumes = vec![
                empty_dir(),
                volume("/data", VolumeKind::Share { share: 2, file: false }),
            ];
            s.first_volume = 1;
        },
    );
    let (code, oom, out) = app.wait();
    assert_eq!(
        (code, oom, out.as_str()),
        (3, false, "from the sidecar\nof the host\npid 1\n"),
        "{}",
        c.tail()
    );
    assert_eq!(
        std::fs::read_to_string(host.path().join("from-guest")).unwrap(),
        "to the host\n"
    );

    // One that runs out of its memory limit ends alone, and says why.
    let hungry = pod.container("tail /dev/zero", |s| s.limits.memory_bytes = Some(16 << 20));
    let (code, oom, out) = hungry.wait();
    assert!(code != 0 && oom, "exit {code}, oom {oom}: {out}");

    // Usage, and limits changed while it runs.
    let usage = || {
        let rx = pod.handle.stats(sidecar.id).unwrap();
        rx.recv_timeout(END).unwrap().expect("the sidecar runs")
    };
    let u = usage();
    assert!(
        u.memory_bytes > 0 && u.cpu_usage_us > 0 && u.pids >= 1 && u.memory_limit_bytes == u64::MAX,
        "{u:?}"
    );
    let total = || -> u64 {
        pod.exec(sidecar.id, "awk '/MemTotal/ {print $2}' /proc/meminfo || true")
            .parse()
            .unwrap_or(0)
    };
    let total = || match total() {
        // Without awk in the image.
        0 => pod
            .exec(
                sidecar.id,
                "while read k v _; do [ $k = MemTotal: ] && echo $v; done < /proc/meminfo; true",
            )
            .parse()
            .unwrap(),
        n => n,
    };
    let before = total();
    let plugged = pod.handle.plug_memory(256).recv_timeout(END).unwrap();
    assert_eq!(plugged, Ok(()), "{}", c.tail());
    let grown = total() - before;
    assert!(grown > 200 << 10, "{grown} KiB more");
    assert_eq!(pod.exec(sidecar.id, "/bin/busybox nproc"), "1");
    let update = ContainerUpdate {
        id: sidecar.id,
        limits: Limits {
            memory_bytes: Some(400 << 20),
            ..Limits::default()
        },
        cpus: 2,
    };
    let updated = pod.handle.update_container(update).unwrap().recv_timeout(END).unwrap();
    assert_eq!(updated, Ok(()), "{}", c.tail());
    assert_eq!(usage().memory_limit_bytes, 400 << 20);
    assert_eq!(pod.exec(sidecar.id, "/bin/busybox nproc"), "2");
    // And back: the guest gives up what it does not use.
    assert_eq!(pod.handle.plug_memory(0).recv_timeout(END).unwrap(), Ok(()));
    let end = Instant::now() + END;
    while total() > before + (64 << 10) {
        assert!(Instant::now() < end, "the memory stays plugged in");
        std::thread::sleep(Duration::from_millis(200));
    }

    // Without CAP_SYS_ADMIN the guest's own knobs are read-only.
    assert_eq!(Privileges::default().capabilities & CAP_SYS_ADMIN, 0);
    pod.exec(sidecar.id, "! echo 1 > /proc/sys/vm/drop_caches");

    pod.handle.exec_signal(sidecar.id, 15);
    let (code, ..) = sidecar.wait();
    assert_eq!(code, 7);
    pod.handle.shutdown();
    let o = session.finish();
    assert!(o.violation.is_none(), "{:?}\n{}", o.violation, c.tail());
    assert_eq!(o.exited.map(|e| e.code), Some(0));
}

#[test]
fn a_pod_on_firecracker() {
    a_pod(vmkit::Backend::Firecracker);
}

#[test]
fn a_pod_on_cloud_hypervisor() {
    a_pod(vmkit::Backend::CloudHypervisor);
}
