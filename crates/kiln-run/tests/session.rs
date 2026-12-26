//! The host's side of T9 without KVM (spec §9.5, §11.5): the production session
//! against a fake VM whose "guest" is a thread on the host's vsock ports. Covers
//! the M3a carry-over D-1 to D-6.
#![cfg(target_os = "linux")]

use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use kiln_proto::{
    Config, EXIT_INFRA, ExecExited, ExecFailed, ExecStarted, ExecStream, ExitMethod, Exited, GuestMessage, Hello,
    HostMessage, InitFailed, Process, Ready, Reconnect, Resume, Scratch, Service, Shutdown, Stage, WindowSize, port,
    read_message, write_message,
};
use kiln_run::control::{Client, ExecRequest, Server};
use kiln_run::record::{self, Record};
use kiln_run::{EXIT_KILLED, RunHandle, Session, SessionOptions, SignalTarget, Streams};
use kiln_store::{Digest, Store};
use vmkit::{Capabilities, EndReason, SnapshotBundle, Vm, VmEnd};

fn config() -> Config {
    Config {
        process: Process {
            cmd: vec!["/bin/true".into()],
            ..Process::default()
        },
        stop_signal: 15,
        tty: None,
        interactive: false,
        hostname: "h".into(),
        network: None,
        layers: 1,
        scratch: Scratch { size_bytes: 1 << 30 },
        exit_method: ExitMethod::Reboot,
        shutdown_grace_secs: 10,
        volumes: Vec::new(),
        pod_disk: None,
        services: Vec::new(),
        ready_timeout_ms: None,
        mode: kiln_proto::Mode::Run,
        disks: Vec::new(),
        source_date_epoch: None,
    }
}

/// A sink the test can read while the session writes it.
#[derive(Clone, Default)]
struct Shared(Arc<Mutex<Vec<u8>>>);

impl Write for Shared {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Shared {
    fn bytes(&self) -> Vec<u8> {
        self.0.lock().unwrap().clone()
    }
}

struct Io {
    out: Shared,
    err: Shared,
}

fn streams(stdin: Option<&'static [u8]>) -> (Streams, Io) {
    let (out, err) = (Shared::default(), Shared::default());
    let s = Streams {
        stdin: stdin.map(|b| Box::new(b) as Box<dyn Read + Send>),
        stdout: Box::new(out.clone()),
        stderr: Box::new(err.clone()),
    };
    (s, Io { out, err })
}

fn opts() -> SessionOptions {
    SessionOptions {
        boot_timeout: Duration::from_secs(10),
        end_timeout: Duration::from_secs(5),
        drain_timeout: Duration::from_secs(2),
        ..SessionOptions::default()
    }
}

/// A VM without KVM: `start` runs the guest on a thread that reaches the host's
/// ports as a real guest's vsock does (`<socket>_<port>`). The VM ends when the
/// guest returns, or when it is killed.
struct FakeVm {
    _dir: tempfile::TempDir,
    socket: PathBuf,
    guest: Option<Guest>,
    thread: Option<JoinHandle<()>>,
    killed: Arc<AtomicBool>,
    /// A VMM that survives its kill (stuck in the kernel, say).
    unkillable: bool,
}

type Guest = Box<dyn FnOnce(PathBuf, Arc<AtomicBool>) + Send>;

fn fake(guest: impl FnOnce(PathBuf, Arc<AtomicBool>) + Send + 'static) -> Box<dyn Vm> {
    fake_vm(guest, false)
}

fn fake_vm(guest: impl FnOnce(PathBuf, Arc<AtomicBool>) + Send + 'static, unkillable: bool) -> Box<dyn Vm> {
    let dir = tempfile::tempdir().unwrap();
    Box::new(FakeVm {
        socket: dir.path().join("vsock.sock"),
        _dir: dir,
        guest: Some(Box::new(guest)),
        thread: None,
        killed: Arc::new(AtomicBool::new(false)),
        unkillable,
    })
}

impl Vm for FakeVm {
    fn start(&mut self) -> vmkit::Result<()> {
        let (guest, socket, killed) = (self.guest.take().unwrap(), self.socket.clone(), self.killed.clone());
        self.thread = Some(std::thread::spawn(move || guest(socket, killed)));
        Ok(())
    }

    fn pause(&mut self) -> vmkit::Result<()> {
        Ok(())
    }

    fn resume(&mut self) -> vmkit::Result<()> {
        Ok(())
    }

    fn kill(&mut self) -> vmkit::Result<()> {
        if !self.unkillable {
            self.killed.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    fn wait(&mut self) -> vmkit::Result<VmEnd> {
        loop {
            if let Some(end) = self.wait_timeout(Duration::from_secs(1))? {
                return Ok(end);
            }
        }
    }

    fn wait_timeout(&mut self, timeout: Duration) -> vmkit::Result<Option<VmEnd>> {
        let deadline = Instant::now() + timeout;
        loop {
            if self.killed.load(Ordering::SeqCst) {
                return Ok(Some(VmEnd {
                    reason: EndReason::Killed,
                    code: None,
                    signal: Some(9),
                }));
            }
            if self.thread.as_ref().is_some_and(|t| t.is_finished()) {
                return Ok(Some(VmEnd {
                    reason: EndReason::Exited,
                    code: Some(0),
                    signal: None,
                }));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Fails, leaving a partial file, when `dest` is called `broken`.
    fn snapshot(&mut self, dest: &Path) -> vmkit::Result<SnapshotBundle> {
        std::fs::create_dir_all(dest)?;
        std::fs::write(dest.join("memory"), b"m")?;
        if dest.ends_with("broken") {
            return Err(vmkit::Error::Unsupported("a broken snapshot"));
        }
        Ok(SnapshotBundle { dir: dest.into() })
    }

    fn capabilities(&self) -> Capabilities {
        unreachable!("the session does not ask")
    }

    fn vsock_socket(&self) -> Option<&Path> {
        Some(&self.socket)
    }
}

fn connect(socket: &Path, p: u32) -> UnixStream {
    let path = format!("{}_{p}", socket.display());
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match UnixStream::connect(&path) {
            Ok(s) => return s,
            Err(e) => {
                assert!(Instant::now() < deadline, "connect {path}: {e}");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

fn send(s: &mut UnixStream, m: GuestMessage) {
    let _ = write_message(s, &m);
}

/// Hello, then Config back.
fn handshake(c: &mut UnixStream) {
    send(c, GuestMessage::Hello(Hello { protocol: 1 }));
    let reply = read_message::<_, HostMessage>(c).unwrap();
    assert!(matches!(reply, Some(HostMessage::Config(_))), "{reply:?}");
}

/// Stages 3 to 6, Running, Stage 7.
fn boot(c: &mut UnixStream) {
    for n in 3..=6 {
        send(c, GuestMessage::Stage(Stage { n }));
    }
    send(c, GuestMessage::Running);
    send(c, GuestMessage::Stage(Stage { n: 7 }));
}

fn exited(c: &mut UnixStream, code: i32) {
    send(c, GuestMessage::Exited(Exited::main(false, code)));
}

fn wait_killed(killed: &AtomicBool) {
    while !killed.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(5));
    }
}

const LIMIT: Option<Duration> = Some(Duration::from_secs(30));

#[test]
fn a_normal_run_streams_output_and_reports_the_exit_code() {
    let big: Vec<u8> = (0..8u32 << 20)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    let want = big.clone();
    let vm = fake(move |sock, _| {
        let mut c = connect(&sock, port::CONTROL);
        handshake(&mut c);
        boot(&mut c);
        let (mut out, mut err) = (connect(&sock, port::STDOUT), connect(&sock, port::STDERR));
        out.write_all(&big).unwrap();
        err.write_all(b"done\n").unwrap();
        drop((out, err));
        exited(&mut c, 3);
    });
    let (st, io) = streams(None);
    let o = Session::start(vm, config(), st, opts()).unwrap().finish_within(LIMIT);
    assert_eq!(o.violation, None, "{o:?}");
    assert_eq!((o.exit_code, o.stages.as_slice()), (3, &[3, 4, 5, 6, 7][..]));
    assert!(o.running && o.hello && o.running_after.is_some());
    assert!(
        io.out.bytes() == want,
        "stdout differs ({} bytes)",
        io.out.bytes().len()
    );
    assert_eq!(io.err.bytes(), b"done\n");
}

fn with_service() -> Config {
    Config {
        services: vec![Service {
            name: "php-fpm".into(),
            process: Process {
                cmd: vec!["php-fpm".into()],
                ..Process::default()
            },
            ready: Ready::Unix("/run/php-fpm.sock".into()),
            stop_signal: 3,
        }],
        ready_timeout_ms: Some(10_000),
        ..config()
    }
}

/// Spec §9.8 rule 3: a version 1 guest never gets a `Config` with services; the
/// run ends with 125 naming the version it needs.
#[test]
fn a_version_1_guest_is_refused_a_config_with_services() {
    let got = Arc::new(Mutex::new(None));
    let seen = got.clone();
    let vm = fake(move |sock, killed| {
        let mut c = connect(&sock, port::CONTROL);
        send(&mut c, GuestMessage::Hello(Hello { protocol: 1 }));
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        *seen.lock().unwrap() = Some(read_message::<_, HostMessage>(&mut c).map_err(|e| e.to_string()));
        wait_killed(&killed);
    });
    let (st, _) = streams(None);
    let o = Session::start(vm, with_service(), st, opts())
        .unwrap()
        .finish_within(LIMIT);
    assert_eq!(o.exit_code, EXIT_INFRA, "{o:?}");
    let why = o.violation.unwrap();
    assert!(
        why.contains("need guest protocol version 2") && why.contains("speaks version 1"),
        "{why}"
    );
    // The guest read EOF or an error, never a Config.
    let got = got.lock().unwrap().take().unwrap();
    assert!(!matches!(got, Ok(Some(HostMessage::Config(_)))), "{got:?}");
}

/// A version 2 guest gets the services and a readiness deadline within the boot
/// timeout; a service that ends the run is reported with its status.
#[test]
fn a_version_2_guest_gets_services_and_reports_a_service_exit() {
    let got = Arc::new(Mutex::new(None));
    let seen = got.clone();
    let vm = fake(move |sock, _| {
        let mut c = connect(&sock, port::CONTROL);
        send(&mut c, GuestMessage::Hello(Hello { protocol: 2 }));
        let Ok(Some(HostMessage::Config(cfg))) = read_message::<_, HostMessage>(&mut c) else {
            return;
        };
        *seen.lock().unwrap() = Some(*cfg);
        boot(&mut c);
        drop((connect(&sock, port::STDOUT), connect(&sock, port::STDERR)));
        send(
            &mut c,
            GuestMessage::Exited(Exited {
                service: Some("php-fpm".into()),
                ..Exited::main(false, 70)
            }),
        );
    });
    let (st, _) = streams(None);
    let o = Session::start(vm, with_service(), st, opts())
        .unwrap()
        .finish_within(LIMIT);
    assert_eq!((o.violation.as_deref(), o.exit_code), (None, 70), "{o:?}");
    assert_eq!(o.exited.unwrap().service.as_deref(), Some("php-fpm"));
    let cfg = got.lock().unwrap().take().unwrap();
    assert_eq!(cfg.services, with_service().services);
    // The boot timeout is 10 s, less the 2 s margin, less what the boot took.
    let ms = cfg.ready_timeout_ms.unwrap();
    assert!((6_000..=8_000).contains(&ms), "{ms}");
}

/// A version 1 guest without services: the `Config` it gets is a version 1
/// `Config` (no `services`, no `readyTimeoutMs`), byte for byte as before.
#[test]
fn a_version_1_guest_without_services_runs_as_before() {
    let vm = fake(move |sock, _| {
        let mut c = connect(&sock, port::CONTROL);
        handshake(&mut c);
        boot(&mut c);
        drop((connect(&sock, port::STDOUT), connect(&sock, port::STDERR)));
        exited(&mut c, 0);
    });
    let (st, _) = streams(None);
    let o = Session::start(vm, config(), st, opts()).unwrap().finish_within(LIMIT);
    assert_eq!((o.violation.as_deref(), o.exit_code), (None, 0), "{o:?}");
}

/// `kiln run img | head -1`: a sink that fails is dropped, but the guest's output
/// is still read to EOF, so the guest never blocks and its exit code is kept.
#[test]
fn a_failing_sink_does_not_block_the_guest() {
    struct Closed;
    impl Write for Closed {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let vm = fake(|sock, _| {
        let mut c = connect(&sock, port::CONTROL);
        handshake(&mut c);
        boot(&mut c);
        let (mut out, err) = (connect(&sock, port::STDOUT), connect(&sock, port::STDERR));
        out.write_all(&vec![b'x'; 8 << 20]).unwrap();
        drop((out, err));
        exited(&mut c, 3);
    });
    let (mut st, _) = streams(None);
    st.stdout = Box::new(Closed);
    let o = Session::start(vm, config(), st, opts()).unwrap().finish_within(LIMIT);
    assert_eq!((o.exit_code, o.violation.as_deref()), (3, None), "{o:?}");
}

#[test]
fn stdin_is_relayed_with_eof() {
    let (tx, rx) = std::sync::mpsc::channel();
    let vm = fake(move |sock, _| {
        let mut c = connect(&sock, port::CONTROL);
        handshake(&mut c);
        boot(&mut c);
        let mut input = Vec::new();
        connect(&sock, port::STDIN).read_to_end(&mut input).unwrap();
        tx.send(input).unwrap();
        drop((connect(&sock, port::STDOUT), connect(&sock, port::STDERR)));
        exited(&mut c, 0);
    });
    let mut cfg = config();
    cfg.interactive = true;
    let (st, _io) = streams(Some(b"hi\n\x00binary"));
    let o = Session::start(vm, cfg, st, opts()).unwrap().finish_within(LIMIT);
    assert_eq!(o.exit_code, 0, "{o:?}");
    assert_eq!(rx.recv().unwrap(), b"hi\n\x00binary");
}

/// D-1: a guest cannot flood the host with valid messages.
#[test]
fn a_stage_flood_and_messages_after_the_end_are_violations() {
    let vm = fake(|sock, killed| {
        let mut c = connect(&sock, port::CONTROL);
        handshake(&mut c);
        for _ in 0..100_000 {
            if killed.load(Ordering::SeqCst) {
                return;
            }
            send(&mut c, GuestMessage::Stage(Stage { n: 3 }));
        }
        wait_killed(&killed);
    });
    let (st, _) = streams(None);
    let o = Session::start(vm, config(), st, opts()).unwrap().finish_within(LIMIT);
    assert_eq!(o.violation.as_deref(), Some("Stage 3 after stage 3"), "{o:?}");
    assert_eq!((o.exit_code, o.end.reason), (EXIT_INFRA, EndReason::Killed));

    let vm = fake(|sock, killed| {
        let mut c = connect(&sock, port::CONTROL);
        handshake(&mut c);
        boot(&mut c);
        exited(&mut c, 0);
        exited(&mut c, 1);
        wait_killed(&killed);
    });
    let (st, _) = streams(None);
    let o = Session::start(vm, config(), st, opts()).unwrap().finish_within(LIMIT);
    assert_eq!(o.violation.as_deref(), Some("Exited after the guest's final message"));
    assert_eq!(o.exit_code, EXIT_INFRA);
}

/// D-5: a second connection on any served port.
#[test]
fn a_second_connection_on_any_port_is_a_violation() {
    for p in [port::CONTROL, port::STDOUT] {
        let vm = fake(move |sock, killed| {
            let mut c = connect(&sock, port::CONTROL);
            handshake(&mut c);
            let _first = connect(&sock, p);
            let _second = connect(&sock, p);
            wait_killed(&killed);
            drop(c);
        });
        let (st, _) = streams(None);
        let o = Session::start(vm, config(), st, opts()).unwrap().finish_within(LIMIT);
        assert_eq!(
            o.violation.as_deref(),
            Some(format!("a second connection on vsock port {p}").as_str()),
            "{o:?}"
        );
    }
}

/// D-2: a guest that stops reading cannot block the host, and the kill still works.
#[test]
fn a_guest_that_does_not_read_its_control_channel_is_killed() {
    let vm = fake(|sock, killed| {
        let mut c = connect(&sock, port::CONTROL);
        handshake(&mut c);
        boot(&mut c);
        wait_killed(&killed);
        drop(c);
    });
    let (st, _) = streams(None);
    let mut s = Session::start(vm, config(), st, opts()).unwrap();
    assert!(s.wait_running());
    let h = s.handle();
    let started = Instant::now();
    for _ in 0..200_000 {
        h.signal(1);
    }
    assert!(started.elapsed() < Duration::from_secs(5), "sending blocked");
    let o = s.finish_within(LIMIT);
    assert_eq!(
        o.violation.as_deref(),
        Some("the guest is not reading its control channel"),
        "{o:?}"
    );
    assert_eq!((o.exit_code, o.end.reason), (EXIT_INFRA, EndReason::Killed));
}

/// D-3: the VM must end soon after the guest's final message, or the control closing.
#[test]
fn a_vm_that_lingers_after_its_final_message_is_killed() {
    let vm = fake(|sock, killed| {
        let mut c = connect(&sock, port::CONTROL);
        handshake(&mut c);
        boot(&mut c);
        drop((connect(&sock, port::STDOUT), connect(&sock, port::STDERR)));
        exited(&mut c, 4);
        wait_killed(&killed);
    });
    let (st, _) = streams(None);
    let mut o = opts();
    o.end_timeout = Duration::from_millis(300);
    let started = Instant::now();
    let out = Session::start(vm, config(), st, o).unwrap().finish_within(LIMIT);
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!((out.exit_code, out.violation.as_deref()), (4, None), "{out:?}");
    assert_eq!(out.end.reason, EndReason::Killed);
    assert!(out.warnings[0].contains("did not end"), "{:?}", out.warnings);

    // The control connection closing without a final message: 125, bounded by the
    // end timeout, not the boot timeout (10 s here), and not a violation.
    let vm = fake(|sock, killed| {
        let mut c = connect(&sock, port::CONTROL);
        handshake(&mut c);
        drop(c);
        wait_killed(&killed);
    });
    let (st, _) = streams(None);
    let mut o = opts();
    o.end_timeout = Duration::from_millis(300);
    let started = Instant::now();
    let out = Session::start(vm, config(), st, o).unwrap().finish_within(LIMIT);
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    assert_eq!((out.exit_code, out.violation.as_deref()), (EXIT_INFRA, None), "{out:?}");
    assert_eq!(out.end.reason, EndReason::Killed);
    assert_eq!(
        out.warnings,
        ["the control connection closed, and the VM did not end within 0.3s; it was killed"]
    );
}

/// D-3: `Exited` itself never kills the VM: a guest that powers off within the
/// end bound ends on its own.
#[test]
fn a_guest_ending_its_vm_within_the_bound_is_not_killed() {
    let vm = fake(|sock, _| {
        let mut c = connect(&sock, port::CONTROL);
        handshake(&mut c);
        boot(&mut c);
        drop((connect(&sock, port::STDOUT), connect(&sock, port::STDERR)));
        exited(&mut c, 5);
        // Ending the VM (the scratch disk was synced before `Exited`).
        std::thread::sleep(Duration::from_millis(500));
    });
    let (st, _) = streams(None);
    let out = Session::start(vm, config(), st, opts()).unwrap().finish_within(LIMIT);
    assert_eq!((out.exit_code, out.violation.as_deref()), (5, None), "{out:?}");
    assert_eq!(out.end.reason, EndReason::Exited, "{out:?}");
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
}

/// A stop request ends with the guest's final message: init's grace kill makes
/// the app exit, the guest syncs the scratch disk and reports it, and then does
/// not end the VM. After `Exited` the stop's bound no longer applies (no "did not
/// stop" warning); only the end bound does.
#[test]
fn a_stop_request_ends_at_the_guests_final_message() {
    let vm = fake(|sock, killed| {
        let mut c = connect(&sock, port::CONTROL);
        handshake(&mut c);
        boot(&mut c);
        drop((connect(&sock, port::STDOUT), connect(&sock, port::STDERR)));
        let shutdown = read_message::<_, HostMessage>(&mut c).unwrap();
        assert!(matches!(shutdown, Some(HostMessage::Shutdown(_))), "{shutdown:?}");
        // The app ignores its stop signal; init kills it when the grace ends.
        std::thread::sleep(Duration::from_secs(1));
        send(&mut c, GuestMessage::Exited(Exited::main(true, 9)));
        wait_killed(&killed);
    });
    let (st, _) = streams(None);
    let mut o = opts();
    o.stop_timeout = 1;
    o.end_timeout = Duration::from_secs(3);
    let mut s = Session::start(vm, config(), st, o).unwrap();
    assert!(s.wait_running());
    s.handle().terminate();
    let started = Instant::now();
    let out = s.finish_within(LIMIT);
    assert!(started.elapsed() >= Duration::from_secs(3), "{:?}", started.elapsed());
    assert_eq!((out.exit_code, out.violation.as_deref()), (137, None), "{out:?}");
    assert_eq!(out.end.reason, EndReason::Killed);
    assert_eq!(
        out.warnings,
        ["the VM did not end within 3.0s of the guest's final message; it was killed"]
    );
}

/// A stop requested before `Running` is acted on once stage 6 is over (services
/// ready), which can take until the boot deadline: the host's stop bound counts
/// from the boot deadline, so a guest that reaches `Running` later than grace plus
/// the end bound after the request is not killed, and its exit stands.
#[test]
fn a_stop_before_running_waits_for_the_boot_deadline() {
    let (tx, rx) = std::sync::mpsc::channel();
    let vm = fake(move |sock, _| {
        let mut c = connect(&sock, port::CONTROL);
        handshake(&mut c);
        for n in 3..=6 {
            send(&mut c, GuestMessage::Stage(Stage { n }));
        }
        tx.send(()).unwrap();
        let shutdown = read_message::<_, HostMessage>(&mut c).unwrap();
        assert!(matches!(shutdown, Some(HostMessage::Shutdown(_))), "{shutdown:?}");
        // A slow service: stage 6 outlasts the grace and the end bound.
        std::thread::sleep(Duration::from_millis(2500));
        send(&mut c, GuestMessage::Running);
        send(&mut c, GuestMessage::Stage(Stage { n: 7 }));
        drop((connect(&sock, port::STDOUT), connect(&sock, port::STDERR)));
        exited(&mut c, 0);
    });
    let (st, _) = streams(None);
    let mut o = opts();
    o.boot_timeout = Duration::from_secs(6);
    (o.stop_timeout, o.end_timeout) = (1, Duration::from_millis(500));
    let s = Session::start(vm, config(), st, o).unwrap();
    rx.recv().unwrap();
    s.handle().terminate();
    let out = s.finish_within(LIMIT);
    assert_eq!((out.exit_code, out.violation.as_deref()), (0, None), "{out:?}");
    assert!(!out.killed && out.warnings.is_empty(), "{out:?}");
    assert_eq!(out.end.reason, EndReason::Exited, "{out:?}");
}

#[test]
fn a_guest_not_running_within_the_boot_timeout_is_killed() {
    let vm = fake(|sock, killed| {
        let mut c = connect(&sock, port::CONTROL);
        handshake(&mut c);
        wait_killed(&killed);
    });
    let (st, _) = streams(None);
    let mut o = opts();
    o.boot_timeout = Duration::from_millis(400);
    let mut s = Session::start(vm, config(), st, o).unwrap();
    assert!(!s.wait_running());
    let out = s.finish_within(LIMIT);
    assert!(out.violation.as_deref().unwrap().starts_with("boot timeout"), "{out:?}");
    assert_eq!(out.exit_code, EXIT_INFRA);
}

/// First interrupt: `Shutdown` with the stop timeout; second: the VM is killed (137).
#[test]
fn interrupts_ask_then_kill() {
    let (tx, rx) = std::sync::mpsc::channel();
    let vm = fake(move |sock, killed| {
        let mut c = connect(&sock, port::CONTROL);
        handshake(&mut c);
        boot(&mut c);
        tx.send(read_message::<_, HostMessage>(&mut c).unwrap()).unwrap();
        wait_killed(&killed);
    });
    let (st, _) = streams(None);
    let mut o = opts();
    o.stop_timeout = 7;
    let mut s = Session::start(vm, config(), st, o).unwrap();
    assert!(s.wait_running());
    s.handle().interrupt();
    let until = Instant::now() + Duration::from_secs(10);
    let got = loop {
        s.pump(Duration::from_millis(50), |_| false);
        if let Ok(m) = rx.try_recv() {
            break m;
        }
        assert!(Instant::now() < until, "no Shutdown reached the guest");
    };
    assert_eq!(got, Some(HostMessage::Shutdown(Shutdown { grace_secs: 7 })));
    s.handle().interrupt();
    let out = s.finish_within(LIMIT);
    assert_eq!(
        (out.exit_code, out.killed, out.violation.as_deref()),
        (EXIT_KILLED, true, None)
    );
}

/// `Ctrl-]` `k` is the user's kill: 137, as `docker kill`, not 125.
#[test]
fn the_kill_key_kills_the_vm_with_137() {
    let vm = fake(|sock, killed| {
        let mut c = connect(&sock, port::CONTROL);
        handshake(&mut c);
        boot(&mut c);
        let tty = connect(&sock, port::TTY);
        wait_killed(&killed);
        drop((tty, c));
    });
    let mut cfg = config();
    cfg.tty = Some(WindowSize { rows: 24, cols: 80 });
    cfg.interactive = true;
    let (st, _) = streams(Some(b"\x1dk"));
    let mut o = opts();
    o.escape_keys = true;
    let out = Session::start(vm, cfg, st, o).unwrap().finish_within(LIMIT);
    assert_eq!(
        (out.exit_code, out.killed, out.violation.as_deref()),
        (EXIT_KILLED, true, None),
        "{out:?}"
    );
}

/// A guest that ignores `Shutdown` is killed after the grace period and the end bound.
#[test]
fn a_guest_that_ignores_shutdown_is_killed_after_the_grace() {
    let vm = fake(|sock, killed| {
        let mut c = connect(&sock, port::CONTROL);
        handshake(&mut c);
        boot(&mut c);
        wait_killed(&killed);
        drop(c);
    });
    let (st, _) = streams(None);
    let mut o = opts();
    (o.stop_timeout, o.end_timeout) = (0, Duration::from_millis(300));
    let mut s = Session::start(vm, config(), st, o).unwrap();
    assert!(s.wait_running());
    s.handle().terminate();
    let out = s.finish_within(LIMIT);
    assert_eq!(out.exit_code, EXIT_INFRA, "{out:?}");
    assert!(out.warnings[0].contains("did not stop"), "{:?}", out.warnings);
}

/// The stop's kill comes at the grace plus the end bound, not a fixed margin: a
/// guest whose sync before `Exited` takes more than 5 s past the grace (a large
/// `--persist` disk) is not killed in the middle of it, and its exit code stands.
#[test]
fn the_stop_bound_leaves_the_guest_its_sync_before_exited() {
    let vm = fake(|sock, _| {
        let mut c = connect(&sock, port::CONTROL);
        handshake(&mut c);
        boot(&mut c);
        drop((connect(&sock, port::STDOUT), connect(&sock, port::STDERR)));
        let shutdown = read_message::<_, HostMessage>(&mut c).unwrap();
        assert!(matches!(shutdown, Some(HostMessage::Shutdown(_))), "{shutdown:?}");
        // The grace (0 s) ends: init kills the app, then syncs for 6 s.
        std::thread::sleep(Duration::from_secs(6));
        send(&mut c, GuestMessage::Exited(Exited::main(true, 9)));
    });
    let (st, _) = streams(None);
    let mut o = opts();
    (o.stop_timeout, o.end_timeout) = (0, Duration::from_secs(10));
    let mut s = Session::start(vm, config(), st, o).unwrap();
    assert!(s.wait_running());
    s.handle().terminate();
    let out = s.finish_within(LIMIT);
    assert_eq!((out.exit_code, out.violation.as_deref()), (137, None), "{out:?}");
    assert_eq!(out.end.reason, EndReason::Exited, "{out:?}");
    assert!(!out.killed && out.warnings.is_empty(), "{out:?}");
}

/// Before `Hello` nothing can stop gracefully: an interrupt kills.
#[test]
fn an_interrupt_before_hello_kills() {
    let vm = fake(|_, killed| wait_killed(&killed));
    let (st, _) = streams(None);
    let s = Session::start(vm, config(), st, opts()).unwrap();
    s.handle().interrupt();
    let out = s.finish_within(LIMIT);
    assert_eq!((out.exit_code, out.killed), (EXIT_KILLED, true));
}

/// Host messages queued before `Config` go out after it, in order.
#[test]
fn messages_queued_before_config_follow_it() {
    let (tx, rx) = std::sync::mpsc::channel();
    let (go, wait_go) = std::sync::mpsc::channel::<()>();
    let vm = fake(move |sock, _| {
        let mut c = connect(&sock, port::CONTROL);
        wait_go.recv().unwrap();
        handshake(&mut c);
        tx.send(read_message::<_, HostMessage>(&mut c).unwrap()).unwrap();
        boot(&mut c);
        drop((connect(&sock, port::STDOUT), connect(&sock, port::STDERR)));
        exited(&mut c, 0);
    });
    let (st, _) = streams(None);
    let s = Session::start(vm, config(), st, opts()).unwrap();
    s.handle().window_size(WindowSize { rows: 1, cols: 2 });
    go.send(()).unwrap();
    let out = s.finish_within(LIMIT);
    assert_eq!(out.exit_code, 0);
    assert_eq!(
        rx.recv().unwrap(),
        Some(HostMessage::WindowSize(WindowSize { rows: 1, cols: 2 }))
    );
}

/// `-t`: the terminal's input goes to port 1028, `Ctrl-]` `q` becomes `Shutdown`.
#[test]
fn the_tty_relays_input_and_escape_keys() {
    let (tx, rx) = std::sync::mpsc::channel();
    let vm = fake(move |sock, _| {
        let mut c = connect(&sock, port::CONTROL);
        handshake(&mut c);
        boot(&mut c);
        let mut tty = connect(&sock, port::TTY);
        let mut got = [0u8; 2];
        tty.read_exact(&mut got).unwrap();
        let msg = read_message::<_, HostMessage>(&mut c).unwrap();
        tty.write_all(b"bye\r\n").unwrap();
        drop(tty);
        tx.send((got, msg)).unwrap();
        exited(&mut c, 0);
    });
    let mut cfg = config();
    cfg.tty = Some(WindowSize { rows: 24, cols: 80 });
    cfg.interactive = true;
    let (st, io) = streams(Some(b"ab\x1dq"));
    let mut o = opts();
    o.escape_keys = true;
    let out = Session::start(vm, cfg, st, o).unwrap().finish_within(LIMIT);
    assert_eq!(out.exit_code, 0, "{out:?}");
    let (got, msg) = rx.recv().unwrap();
    assert_eq!(&got, b"ab");
    assert!(matches!(msg, Some(HostMessage::Shutdown(_))), "{msg:?}");
    assert_eq!(io.out.bytes(), b"bye\r\n");
}

/// The guest's last messages may arrive just as its VM ends: they still count.
#[test]
fn messages_read_as_the_vm_ends_are_kept() {
    let vm = fake(|sock, _| {
        let mut c = connect(&sock, port::CONTROL);
        handshake(&mut c);
        boot(&mut c);
        exited(&mut c, 3);
    });
    let (st, _) = streams(None);
    let o = Session::start(vm, config(), st, opts()).unwrap().finish_within(LIMIT);
    assert_eq!((o.exit_code, o.violation.as_deref()), (3, None), "{o:?}");
}

/// Guest protocol errors: framing, payloads and versions.
#[test]
fn bad_frames_are_violations() {
    const OVERSIZE: [u8; 4] = 70_000u32.to_le_bytes();
    let cases: [(&[u8], &str); 3] = [
        (&OVERSIZE, "exceeds"),
        (&[5, 0, 0, 0, 5, b'{', b'x', b':', b'}'], "invalid"),
        (&[3, 0, 0, 0, 2, b'{', b'}'], "not valid in this direction"),
    ];
    for (raw, needle) in cases {
        let vm = fake(move |sock, killed| {
            let mut c = connect(&sock, port::CONTROL);
            if needle != "exceeds" {
                handshake(&mut c);
            }
            c.write_all(raw).unwrap();
            wait_killed(&killed);
        });
        let (st, _) = streams(None);
        let o = Session::start(vm, config(), st, opts()).unwrap().finish_within(LIMIT);
        assert!(
            o.violation.as_deref().unwrap_or_default().contains(needle),
            "{needle}: {o:?}"
        );
    }
    let vm = fake(|sock, killed| {
        let mut c = connect(&sock, port::CONTROL);
        send(&mut c, GuestMessage::Hello(Hello { protocol: 6 }));
        wait_killed(&killed);
    });
    let (st, _) = streams(None);
    let o = Session::start(vm, config(), st, opts()).unwrap().finish_within(LIMIT);
    assert_eq!(
        o.violation.as_deref(),
        Some("unsupported guest protocol 6 (this kiln speaks 1 to 5)")
    );
}

/// D-6: output still flowing when the VM ends reaches a slow sink in full: the
/// drain bound restarts whenever bytes move.
#[test]
fn a_slow_sink_gets_all_of_the_output() {
    /// Takes 64 KiB a second.
    #[derive(Clone, Default)]
    struct Slow(Shared);
    impl Write for Slow {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            let n = b.len().min(4096);
            std::thread::sleep(Duration::from_millis(62));
            self.0.write(&b[..n])
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let data: Vec<u8> = (0..512u32 << 10).map(|i| (i % 251) as u8).collect();
    let want = data.clone();
    let sink = Slow::default();
    let arrived = sink.0.clone();
    let vm = fake(move |sock, _| {
        let mut c = connect(&sock, port::CONTROL);
        handshake(&mut c);
        let (mut out, err) = (connect(&sock, port::STDOUT), connect(&sock, port::STDERR));
        boot(&mut c);
        // The output is still in flight when the VM ends.
        std::thread::spawn(move || {
            let _ = out.write_all(&data);
        });
        drop(err);
        // Once the host is streaming it (as kiln-init's stdout is, long before its exit).
        let until = Instant::now() + Duration::from_secs(10);
        while arrived.bytes().is_empty() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        exited(&mut c, 0);
    });
    let (mut st, _) = streams(None);
    st.stdout = Box::new(sink.clone());
    let mut o = opts();
    o.drain_timeout = Duration::from_secs(1);
    let out = Session::start(vm, config(), st, o).unwrap().finish_within(LIMIT);
    assert_eq!((out.exit_code, out.violation.as_deref()), (0, None), "{out:?}");
    let got = sink.0.bytes();
    assert!(got == want, "{} of {} bytes arrived", got.len(), want.len());
}

/// `Ctrl-]` `k` works while the guest is not reading its terminal: the keys act
/// before the bytes are written, and a stalled write gives up after the send
/// timeout instead of holding up the input.
#[test]
fn escape_keys_work_while_the_guest_does_not_read_its_terminal() {
    let vm = fake(|sock, killed| {
        let mut c = connect(&sock, port::CONTROL);
        handshake(&mut c);
        boot(&mut c);
        let tty = connect(&sock, port::TTY);
        wait_killed(&killed);
        drop((tty, c));
    });
    let mut cfg = config();
    cfg.tty = Some(WindowSize { rows: 24, cols: 80 });
    cfg.interactive = true;
    let mut input = vec![b'a'; 4 << 20];
    input.extend_from_slice(b"\x1dk");
    let input: &'static [u8] = input.leak();
    let (st, _) = streams(Some(input));
    let mut o = opts();
    o.escape_keys = true;
    let out = Session::start(vm, cfg, st, o).unwrap().finish_within(LIMIT);
    assert_eq!(
        (out.exit_code, out.killed, out.violation.as_deref()),
        (EXIT_KILLED, true, None),
        "{out:?}"
    );
}

/// D-6: a VMM that survives its kill does not hold kiln forever: after the kill
/// bound the run ends, with a warning.
#[test]
fn a_kill_that_does_not_take_is_bounded() {
    let vm = fake_vm(
        |sock, _| {
            let mut c = connect(&sock, port::CONTROL);
            handshake(&mut c);
            boot(&mut c);
            std::thread::sleep(Duration::from_secs(20));
        },
        true,
    );
    let (st, _) = streams(None);
    let mut o = opts();
    o.kill_wait = Duration::from_millis(300);
    let mut s = Session::start(vm, config(), st, o).unwrap();
    assert!(s.wait_running());
    s.handle().kill();
    let started = Instant::now();
    let out = s.finish_within(LIMIT);
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
    assert_eq!(
        (out.exit_code, out.killed, out.violation.as_deref()),
        (EXIT_KILLED, true, None)
    );
    assert_eq!(out.end.reason, EndReason::Killed);
    assert!(
        out.warnings
            .iter()
            .any(|w| w.contains("did not exit within 0.3s of being killed")),
        "{:?}",
        out.warnings
    );
}

/// D-2: resizes are dropped, never a violation, when the queue is full.
#[test]
fn window_sizes_are_dropped_when_the_queue_is_full() {
    let (go, wait_go) = std::sync::mpsc::channel::<()>();
    let (tx, rx) = std::sync::mpsc::channel();
    let vm = fake(move |sock, _| {
        let mut c = connect(&sock, port::CONTROL);
        wait_go.recv().unwrap();
        handshake(&mut c);
        // What was queued, read until the host has nothing more to send.
        c.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let mut sizes = 0;
        while let Ok(Some(HostMessage::WindowSize(_))) = read_message::<_, HostMessage>(&mut c) {
            sizes += 1;
        }
        tx.send(sizes).unwrap();
        boot(&mut c);
        drop((connect(&sock, port::STDOUT), connect(&sock, port::STDERR)));
        exited(&mut c, 0);
    });
    let (st, _) = streams(None);
    let s = Session::start(vm, config(), st, opts()).unwrap();
    // Before Config nothing is sent: the queue fills.
    for i in 0..10_000u16 {
        s.handle().window_size(WindowSize { rows: i, cols: 80 });
    }
    go.send(()).unwrap();
    let out = s.finish_within(LIMIT);
    assert_eq!((out.exit_code, out.violation.as_deref()), (0, None), "{out:?}");
    let sizes = rx.recv().unwrap();
    assert!((1..=64).contains(&sizes), "{sizes} resizes arrived");
}

/// A user's kill after the app exited keeps the app's exit code (spec §9.5).
#[test]
fn a_user_kill_after_exited_keeps_the_apps_code() {
    let (told, exited_sent) = std::sync::mpsc::channel::<()>();
    let vm = fake(move |sock, killed| {
        let mut c = connect(&sock, port::CONTROL);
        handshake(&mut c);
        boot(&mut c);
        drop((connect(&sock, port::STDOUT), connect(&sock, port::STDERR)));
        exited(&mut c, 3);
        told.send(()).unwrap();
        wait_killed(&killed);
    });
    let (st, _) = streams(None);
    let mut s = Session::start(vm, config(), st, opts()).unwrap();
    exited_sent.recv_timeout(Duration::from_secs(10)).unwrap();
    s.pump(Duration::from_millis(300), |_| false);
    s.handle().kill();
    let out = s.finish_within(LIMIT);
    assert_eq!(
        (out.exit_code, out.killed, out.violation.as_deref()),
        (3, true, None),
        "{out:?}"
    );
    assert_eq!(out.end.reason, EndReason::Killed);
}

/// An exec failure at stage 6 (ENOENT) is 127, and the end bound follows it.
#[test]
fn an_entrypoint_not_found_is_127_and_bounded() {
    let vm = fake(|sock, killed| {
        let mut c = connect(&sock, port::CONTROL);
        handshake(&mut c);
        for n in 3..=6 {
            send(&mut c, GuestMessage::Stage(Stage { n }));
        }
        send(
            &mut c,
            GuestMessage::InitFailed(InitFailed::new(6, Some(2), "exec /nope: No such file or directory")),
        );
        wait_killed(&killed);
    });
    let (st, _) = streams(None);
    let mut o = opts();
    o.end_timeout = Duration::from_millis(300);
    let out = Session::start(vm, config(), st, o).unwrap().finish_within(LIMIT);
    assert_eq!((out.exit_code, out.violation.as_deref()), (127, None), "{out:?}");
    assert!(!out.running);
    assert_eq!(out.end.reason, EndReason::Killed);
    assert!(
        out.warnings.iter().any(|w| w.contains("did not end within")),
        "{:?}",
        out.warnings
    );
}

/// A session dropped before its end (a failure in kiln after the start) kills its VM.
#[test]
fn dropping_an_unfinished_session_kills_its_vm() {
    let (tx, rx) = std::sync::mpsc::channel();
    let vm = fake(move |sock, killed| {
        let mut c = connect(&sock, port::CONTROL);
        handshake(&mut c);
        boot(&mut c);
        let until = Instant::now() + Duration::from_secs(20);
        while !killed.load(Ordering::SeqCst) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = tx.send(killed.load(Ordering::SeqCst));
    });
    let (st, _) = streams(None);
    let mut s = Session::start(vm, config(), st, opts()).unwrap();
    assert!(s.wait_running());
    drop(s);
    assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok(true));
}

/// The main loop knows of `Hello` before the guest gets `Config`: a `Ctrl-]` `q`
/// typed the moment the guest's terminal connects is a stop request, never a kill
/// "before Hello". (Racy before the fix; repeated to make a loss likely.)
#[test]
fn an_escape_key_right_after_config_is_a_stop_request() {
    for _ in 0..50 {
        let vm = fake(|sock, _| {
            let mut c = connect(&sock, port::CONTROL);
            handshake(&mut c);
            let tty = connect(&sock, port::TTY);
            c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let msg = read_message::<_, HostMessage>(&mut c).unwrap();
            assert!(matches!(msg, Some(HostMessage::Shutdown(_))), "{msg:?}");
            boot(&mut c);
            drop(tty);
            send(&mut c, GuestMessage::Exited(Exited::main(true, 15)));
        });
        let mut cfg = config();
        cfg.tty = Some(WindowSize { rows: 24, cols: 80 });
        cfg.interactive = true;
        let (st, _) = streams(Some(b"\x1dq"));
        let mut o = opts();
        o.escape_keys = true;
        let out = Session::start(vm, cfg, st, o).unwrap().finish_within(LIMIT);
        assert_eq!(
            (out.exit_code, out.killed, out.violation.as_deref()),
            (143, false, None),
            "{out:?}"
        );
    }
}

/// After a real end the output is drained to EOF however long kiln's own sink
/// stops taking it (`kiln run … | less`, a user reading the first page): only
/// reading is bounded, never the sink's writes.
#[test]
fn a_paused_sink_gets_all_of_the_output() {
    /// Blocks on its first write, longer than the drain bound.
    #[derive(Clone, Default)]
    struct Paused(Shared, Arc<AtomicBool>);
    impl Write for Paused {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            if !self.1.swap(true, Ordering::SeqCst) {
                std::thread::sleep(Duration::from_secs(3));
            }
            self.0.write(b)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let data: Vec<u8> = (0..100u32 << 10).map(|i| (i % 253) as u8).collect();
    let want = data.clone();
    let sink = Paused::default();
    let vm = fake(move |sock, _| {
        let mut c = connect(&sock, port::CONTROL);
        handshake(&mut c);
        let (mut out, err) = (connect(&sock, port::STDOUT), connect(&sock, port::STDERR));
        boot(&mut c);
        out.write_all(&data).unwrap();
        drop((out, err));
        exited(&mut c, 0);
    });
    let (mut st, _) = streams(None);
    st.stdout = Box::new(sink.clone());
    let mut o = opts();
    o.drain_timeout = Duration::from_secs(1);
    let out = Session::start(vm, config(), st, o).unwrap().finish_within(LIMIT);
    assert_eq!((out.exit_code, out.violation.as_deref()), (0, None), "{out:?}");
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    let got = sink.0.bytes();
    assert!(got == want, "{} of {} bytes arrived", got.len(), want.len());
}

/// When kiln gives up on a VMM (its kill did not take), the VMM may still write:
/// the output gets a fixed bound from then, however many bytes move, and a stream
/// cut off with bytes pending is warned about.
#[test]
fn output_after_giving_up_on_the_vmm_has_a_fixed_bound() {
    let vm = fake_vm(
        |sock, _| {
            let mut c = connect(&sock, port::CONTROL);
            handshake(&mut c);
            let (mut out, err) = (connect(&sock, port::STDOUT), connect(&sock, port::STDERR));
            boot(&mut c);
            let until = Instant::now() + Duration::from_secs(20);
            while Instant::now() < until && out.write_all(&[b'x'; 4096]).is_ok() {}
            drop((out, err, c));
        },
        true,
    );
    /// Takes its time, so bytes are always pending.
    struct Slow;
    impl Write for Slow {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            std::thread::sleep(Duration::from_millis(50));
            Ok(b.len().min(512))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let (mut st, _) = streams(None);
    st.stdout = Box::new(Slow);
    let mut o = opts();
    (o.kill_wait, o.drain_timeout) = (Duration::from_millis(300), Duration::from_millis(500));
    let mut s = Session::start(vm, config(), st, o).unwrap();
    assert!(s.wait_running());
    s.handle().kill();
    let started = Instant::now();
    let out = s.finish_within(LIMIT);
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    assert_eq!((out.exit_code, out.killed), (EXIT_KILLED, true), "{out:?}");
    assert!(
        out.warnings
            .iter()
            .any(|w| w.starts_with("the guest's stdout was cut off")),
        "{:?}",
        out.warnings
    );
}

/// A user's kill after `InitFailed` keeps init's code (127 here), as one after
/// `Exited` keeps the app's.
#[test]
fn a_user_kill_after_init_failed_keeps_its_code() {
    let (told, failed_sent) = std::sync::mpsc::channel::<()>();
    let vm = fake(move |sock, killed| {
        let mut c = connect(&sock, port::CONTROL);
        handshake(&mut c);
        for n in 3..=6 {
            send(&mut c, GuestMessage::Stage(Stage { n }));
        }
        send(
            &mut c,
            GuestMessage::InitFailed(InitFailed::new(6, Some(2), "exec /nope: No such file or directory")),
        );
        told.send(()).unwrap();
        wait_killed(&killed);
    });
    let (st, _) = streams(None);
    let mut s = Session::start(vm, config(), st, opts()).unwrap();
    failed_sent.recv_timeout(Duration::from_secs(10)).unwrap();
    s.pump(Duration::from_millis(300), |_| false);
    s.handle().interrupt();
    s.handle().interrupt();
    let out = s.finish_within(LIMIT);
    assert_eq!(
        (out.exit_code, out.killed, out.violation.as_deref()),
        (127, true, None),
        "{out:?}"
    );
}

/// `--boot-timeout 18446744073709551615`: a deadline too far to represent is none,
/// not a panic.
#[test]
fn a_huge_boot_timeout_is_no_deadline() {
    let vm = fake(|sock, _| {
        let mut c = connect(&sock, port::CONTROL);
        handshake(&mut c);
        boot(&mut c);
        drop((connect(&sock, port::STDOUT), connect(&sock, port::STDERR)));
        exited(&mut c, 0);
    });
    let (st, _) = streams(None);
    let mut o = opts();
    o.boot_timeout = Duration::from_secs(u64::MAX);
    let mut s = Session::start(vm, config(), st, o).unwrap();
    // No bound either (the VM's end may come before Running is handled).
    s.pump(Duration::MAX, |s| s.running());
    let out = s.finish_within(LIMIT);
    assert_eq!((out.exit_code, out.violation.as_deref()), (0, None), "{out:?}");
    assert!(out.running);
}

/// Output connected just as the VM ends is still drained: the listener accepts
/// its backlog once after the end, before the drain can count as done.
#[test]
fn output_connected_as_the_vm_ends_is_kept() {
    for _ in 0..30 {
        let vm = fake(|sock, _| {
            let mut c = connect(&sock, port::CONTROL);
            handshake(&mut c);
            boot(&mut c);
            exited(&mut c, 0);
            let (mut out, err) = (connect(&sock, port::STDOUT), connect(&sock, port::STDERR));
            out.write_all(b"last words\n").unwrap();
            drop((out, err));
        });
        let (st, io) = streams(None);
        let out = Session::start(vm, config(), st, opts()).unwrap().finish_within(LIMIT);
        assert_eq!((out.exit_code, out.violation.as_deref()), (0, None), "{out:?}");
        assert_eq!(io.out.bytes(), b"last words\n");
    }
}

/// A sink that never takes the output (a pager left open) does not hold kiln
/// once the user asks to stop after the VM's end: the output gets the fixed bound,
/// the app's code stands, and the cut is warned about.
#[test]
fn an_interrupt_after_the_end_stops_waiting_for_a_stuck_sink() {
    /// Blocks forever (until the test process ends).
    struct Stuck;
    impl Write for Stuck {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            loop {
                std::thread::sleep(Duration::from_secs(3600));
            }
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let vm = fake(|sock, _| {
        let mut c = connect(&sock, port::CONTROL);
        handshake(&mut c);
        let (mut out, err) = (connect(&sock, port::STDOUT), connect(&sock, port::STDERR));
        boot(&mut c);
        out.write_all(b"never read\n").unwrap();
        drop((out, err));
        exited(&mut c, 6);
    });
    let (mut st, _) = streams(None);
    st.stdout = Box::new(Stuck);
    let mut o = opts();
    o.drain_timeout = Duration::from_millis(500);
    let mut s = Session::start(vm, config(), st, o).unwrap();
    s.pump(Duration::from_secs(20), |s| s.ended());
    assert!(s.ended());
    // Still waiting for the sink, however long.
    s.pump(Duration::from_secs(2), |_| false);
    s.handle().interrupt();
    let started = Instant::now();
    let out = s.finish_within(LIMIT);
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    assert_eq!(
        (out.exit_code, out.killed, out.violation.as_deref()),
        (6, false, None),
        "{out:?}"
    );
    assert_eq!(
        out.warnings,
        ["the guest's stdout was cut off: kiln was asked to stop while its own output was not taking it"]
    );
}

/// D1: the guest waits for the host to close its side of the control connection before
/// it ends the VM, or its final message can be lost with the VM. The host closes it once
/// it has read the final message (`Exited` or `InitFailed`), and not before.
#[test]
fn the_host_closes_control_after_the_final_message() {
    let finals = [
        GuestMessage::Exited(Exited::main(false, 3)),
        GuestMessage::InitFailed(InitFailed::new(7, Some(2), "boom")),
    ];
    for last in finals {
        let (tx, rx) = std::sync::mpsc::channel();
        let vm = fake(move |sock, _| {
            let mut c = connect(&sock, port::CONTROL);
            handshake(&mut c);
            boot(&mut c);
            c.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
            let mut b = [0u8; 1];
            // Not before the final message: the host is still listening.
            let before = c.read(&mut b).map_err(|e| e.kind());
            send(&mut c, last);
            c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let after = c.read(&mut b).map_err(|e| e.kind());
            tx.send((before, after)).unwrap();
        });
        let (st, _io) = streams(None);
        let o = Session::start(vm, config(), st, opts()).unwrap().finish_within(LIMIT);
        assert_eq!(o.violation, None, "{o:?}");
        let (before, after) = rx.recv().unwrap();
        assert!(
            matches!(
                before,
                Err(std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
            ),
            "{before:?}"
        );
        assert_eq!(after, Ok(0), "the host did not close its side after the final message");
    }
}

/// The suspendable guest: boots with protocol version 4.
fn boot4(sock: &Path) -> (UnixStream, UnixStream, UnixStream) {
    let mut c = connect(sock, port::CONTROL);
    send(&mut c, GuestMessage::Hello(Hello { protocol: 4 }));
    let reply = read_message::<_, HostMessage>(&mut c).unwrap();
    assert!(matches!(reply, Some(HostMessage::Config(_))), "{reply:?}");
    let (out, err) = (connect(sock, port::STDOUT), connect(sock, port::STDERR));
    boot(&mut c);
    (c, out, err)
}

/// `Reconnect` until the host answers `Resume`, as kiln-init does.
fn come_back(sock: &Path) -> (UnixStream, Resume) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(Instant::now() < deadline, "the host never answered");
        let Ok(mut c) = UnixStream::connect(format!("{}_{}", sock.display(), port::CONTROL)) else {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        };
        send(&mut c, GuestMessage::Reconnect(Reconnect { protocol: 4 }));
        match read_message::<_, HostMessage>(&mut c) {
            Ok(Some(HostMessage::Resume(r))) => return (c, r),
            other => panic!("{other:?}"),
        }
    }
}

fn await_suspend(c: &mut UnixStream) {
    let m = read_message::<_, HostMessage>(c).unwrap();
    assert!(matches!(m, Some(HostMessage::Suspend)), "{m:?}");
}

/// Runs the session on a thread while `f` drives it through its handle.
fn drive<T>(s: Session, f: impl FnOnce(kiln_run::Handle) -> T) -> (kiln_run::Outcome, T) {
    let handle = s.handle();
    std::thread::scope(|scope| {
        let session = scope.spawn(move || s.finish_within(LIMIT));
        let r = f(handle);
        (session.join().unwrap(), r)
    })
}

/// Agent sandbox design §3.1: output from before, during and after two snapshots arrives
/// once and in order, on new connections; a connection given up on is no violation; what
/// the host sent meanwhile arrives afterwards.
#[test]
fn a_guest_goes_on_after_its_snapshots() {
    let entropy = Arc::new(Mutex::new(Vec::new()));
    let seen = entropy.clone();
    let vm = fake(move |sock, _| {
        let (mut c, mut out, mut err) = boot4(&sock);
        for n in 0..2 {
            out.write_all(format!("before {n}\n").as_bytes()).unwrap();
            await_suspend(&mut c);
            out.write_all(format!("parked {n}\n").as_bytes()).unwrap();
            drop((out, err));
            send(&mut c, GuestMessage::Suspended);
            drop(c);
            if n == 1 {
                // Reset right after the snapshot: once before and once after the answer.
                drop(connect(&sock, port::CONTROL));
                drop(come_back(&sock));
            }
            let (again, r) = come_back(&sock);
            c = again;
            assert_eq!(r.hostname, "h");
            seen.lock().unwrap().push(r.entropy);
            send(&mut c, GuestMessage::Running);
            (out, err) = (connect(&sock, port::STDOUT), connect(&sock, port::STDERR));
        }
        let m = read_message::<_, HostMessage>(&mut c).unwrap();
        assert!(matches!(m, Some(HostMessage::Signal(_))), "{m:?}");
        out.write_all(b"after\n").unwrap();
        drop((out, err));
        exited(&mut c, 3);
    });
    let (st, io) = streams(None);
    let dir = tempfile::tempdir().unwrap();
    let mut s = Session::start(vm, config(), st, opts()).unwrap();
    assert!(s.wait_running());
    let (o, _) = drive(s, |h| {
        for n in ["one", "two"] {
            let taken = h.snapshot(&dir.path().join(n), false).unwrap();
            assert_eq!(taken.protocol, 4);
            assert!(taken.bundle.dir.join("memory").exists());
        }
        h.signal(10);
    });
    assert_eq!((o.violation.as_deref(), o.exit_code), (None, 3), "{o:?}");
    assert_eq!(io.out.bytes(), b"before 0\nparked 0\nbefore 1\nparked 1\nafter\n");
    let entropy = entropy.lock().unwrap();
    assert!(entropy.len() == 2 && entropy[0] != entropy[1]);
}

/// A failed snapshot leaves the run as it was, and its directory empty. One asked for as
/// soon as the guest runs waits for its last stage.
#[test]
fn a_failed_snapshot_leaves_the_guest_running() {
    let vm = fake(move |sock, _| {
        let mut c = connect(&sock, port::CONTROL);
        send(&mut c, GuestMessage::Hello(Hello { protocol: 4 }));
        let _ = read_message::<_, HostMessage>(&mut c).unwrap();
        let (out, err) = (connect(&sock, port::STDOUT), connect(&sock, port::STDERR));
        for n in 3..=6 {
            send(&mut c, GuestMessage::Stage(Stage { n }));
        }
        send(&mut c, GuestMessage::Running);
        // The snapshot is asked for between the two.
        std::thread::sleep(Duration::from_millis(300));
        send(&mut c, GuestMessage::Stage(Stage { n: 7 }));
        await_suspend(&mut c);
        drop((out, err));
        send(&mut c, GuestMessage::Suspended);
        drop(c);
        let (mut c, _) = come_back(&sock);
        send(&mut c, GuestMessage::Running);
        exited(&mut c, 0);
    });
    let (st, _) = streams(None);
    let dir = tempfile::tempdir().unwrap();
    let mut s = Session::start(vm, config(), st, opts()).unwrap();
    assert!(s.wait_running());
    let (o, why) = drive(s, |h| h.snapshot(&dir.path().join("broken"), false).unwrap_err());
    assert!(why.contains("a broken snapshot"), "{why}");
    assert_eq!((o.violation.as_deref(), o.exit_code), (None, 0), "{o:?}");
    assert_eq!(std::fs::read_dir(dir.path().join("broken")).unwrap().count(), 0);
}

#[test]
fn a_guest_that_cannot_be_snapshotted_is_refused_and_not_told() {
    let cases: [(Config, u32, &str); 3] = [
        (config(), 3, "protocol version 3"),
        (
            Config {
                interactive: true,
                ..config()
            },
            4,
            "stdin is connected",
        ),
        (
            Config {
                tty: Some(WindowSize { rows: 24, cols: 80 }),
                ..config()
            },
            4,
            "terminal",
        ),
    ];
    for (config, version, want) in cases {
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let vm = fake(move |sock, _| {
            let mut c = connect(&sock, port::CONTROL);
            send(&mut c, GuestMessage::Hello(Hello { protocol: version }));
            read_message::<_, HostMessage>(&mut c).unwrap();
            boot(&mut c);
            let _ = wait.recv();
            exited(&mut c, 0);
            // Nothing came before the host closed its side.
            assert_eq!(read_message::<_, HostMessage>(&mut c).unwrap(), None);
        });
        let (st, _) = streams(None);
        let dir = tempfile::tempdir().unwrap();
        let mut s = Session::start(vm, config, st, opts()).unwrap();
        assert!(s.wait_running());
        let (o, why) = drive(s, |h| {
            // `Running` came, stage 7 may be on its way.
            std::thread::sleep(Duration::from_millis(100));
            let why = h.snapshot(&dir.path().join("x"), false).unwrap_err();
            drop(done);
            why
        });
        assert!(why.contains(want), "{why}");
        assert_eq!((o.violation.as_deref(), o.exit_code), (None, 0), "{o:?}");
        assert!(!dir.path().join("x").exists());
    }
}

/// The main process may end just as the host asks.
#[test]
fn a_guest_that_ends_instead_reports_its_exit() {
    let vm = fake(move |sock, _| {
        let (mut c, out, err) = boot4(&sock);
        await_suspend(&mut c);
        drop((out, err));
        exited(&mut c, 9);
    });
    let (st, _) = streams(None);
    let dir = tempfile::tempdir().unwrap();
    let mut s = Session::start(vm, config(), st, opts()).unwrap();
    assert!(s.wait_running());
    let (o, why) = drive(s, |h| h.snapshot(&dir.path().join("x"), false).unwrap_err());
    assert!(why.contains("ended"), "{why}");
    assert_eq!((o.violation.as_deref(), o.exit_code), (None, 9), "{o:?}");
}

#[test]
fn stopping_after_the_snapshot_kills_the_vm() {
    let vm = fake(move |sock, killed| {
        let (mut c, out, err) = boot4(&sock);
        await_suspend(&mut c);
        drop((out, err));
        send(&mut c, GuestMessage::Suspended);
        drop(c);
        wait_killed(&killed);
    });
    let (st, _) = streams(None);
    let dir = tempfile::tempdir().unwrap();
    let mut s = Session::start(vm, config(), st, opts()).unwrap();
    assert!(s.wait_running());
    let (o, r) = drive(s, |h| h.snapshot(&dir.path().join("x"), true));
    r.unwrap();
    assert_eq!((o.violation.as_deref(), o.exit_code), (None, EXIT_KILLED), "{o:?}");
}

/// A guest that never comes back is killed, after the boot timeout.
#[test]
fn a_guest_that_stays_away_is_killed() {
    let vm = fake(move |sock, killed| {
        let (mut c, out, err) = boot4(&sock);
        await_suspend(&mut c);
        drop((out, err));
        send(&mut c, GuestMessage::Suspended);
        drop(c);
        wait_killed(&killed);
    });
    let (st, _) = streams(None);
    let dir = tempfile::tempdir().unwrap();
    let opts = SessionOptions {
        boot_timeout: Duration::from_secs(1),
        ..opts()
    };
    let mut s = Session::start(vm, config(), st, opts).unwrap();
    assert!(s.wait_running());
    let (o, r) = drive(s, |h| h.snapshot(&dir.path().join("x"), false));
    r.unwrap();
    let why = o.violation.unwrap();
    assert!(why.contains("did not connect again within 1s"), "{why}");
}

/// The host of a restored guest: no `Hello`, no `Config`, and the new name.
#[test]
fn a_restored_guest_is_resumed() {
    let guest = move |sock: PathBuf, _| {
        let (mut c, r) = come_back(&sock);
        assert_eq!(r.hostname, "copy");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        assert!(now.as_secs() - r.unix_secs < 10);
        send(&mut c, GuestMessage::Running);
        connect(&sock, port::STDOUT).write_all(b"again\n").unwrap();
        exited(&mut c, 4);
    };
    let mut vm = fake(guest);
    // The fake's resume does nothing, so its guest runs from here.
    vm.start().unwrap();
    let (st, io) = streams(None);
    let config = Config {
        hostname: "copy".into(),
        ..config()
    };
    let opts = SessionOptions {
        restored: Some(4),
        ..opts()
    };
    let mut s = Session::start(vm, config, st, opts).unwrap();
    assert!(s.wait_running());
    let o = s.finish_within(LIMIT);
    assert_eq!((o.violation.as_deref(), o.exit_code), (None, 4), "{o:?}");
    assert_eq!(io.out.bytes(), b"again\n");
}

/// A restored guest that boots instead is not the one that was snapshotted.
#[test]
fn hello_from_a_restored_guest_is_a_violation() {
    let mut vm = fake(|sock, killed| {
        let mut c = connect(&sock, port::CONTROL);
        send(&mut c, GuestMessage::Hello(Hello { protocol: 4 }));
        wait_killed(&killed);
    });
    vm.start().unwrap();
    let (st, _) = streams(None);
    let opts = SessionOptions {
        restored: Some(4),
        ..opts()
    };
    let o = Session::start(vm, config(), st, opts).unwrap().finish_within(LIMIT);
    assert!(o.violation.unwrap().contains("Hello from a suspended guest"));
}

/// A guest too slow for the snapshot fails it, but is let back in once it has closed its
/// connections, and the next snapshot works.
#[test]
fn a_guest_that_parks_too_late_comes_back_all_the_same() {
    let vm = fake(move |sock, _| {
        let (mut c, mut out, mut err) = boot4(&sock);
        for late in [true, false] {
            await_suspend(&mut c);
            if late {
                std::thread::sleep(Duration::from_millis(10_500));
            }
            drop((out, err));
            send(&mut c, GuestMessage::Suspended);
            drop(c);
            (c, _) = come_back(&sock);
            send(&mut c, GuestMessage::Running);
            (out, err) = (connect(&sock, port::STDOUT), connect(&sock, port::STDERR));
        }
        drop((out, err));
        exited(&mut c, 0);
    });
    let (st, _) = streams(None);
    let dir = tempfile::tempdir().unwrap();
    let mut s = Session::start(vm, config(), st, opts()).unwrap();
    assert!(s.wait_running());
    let (o, why) = drive(s, |h| {
        let why = h.snapshot(&dir.path().join("a"), false).unwrap_err();
        std::thread::sleep(Duration::from_secs(1));
        h.snapshot(&dir.path().join("b"), false).unwrap();
        why
    });
    assert!(why.contains("did not close its connections within 10s"), "{why}");
    assert_eq!((o.violation.as_deref(), o.exit_code), (None, 0), "{o:?}");
}

/// A run's control socket in a directory of its own, for `s`.
struct Controlled {
    dir: tempfile::TempDir,
    store: Store,
    server: Option<Server>,
}

impl Controlled {
    fn new(s: &Session, built_init: Option<&[u8]>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("store")).unwrap();
        let init = built_init.map(|b| {
            let path = dir.path().join("init.erofs");
            std::fs::write(&path, b).unwrap();
            path
        });
        let digest = Digest::of(built_init.unwrap_or_default()).to_string();
        let mut config = config();
        config.process.env = vec!["A=1".into()];
        config.process.working_dir = Some("/w".into());
        let record = Record {
            version: record::VERSION,
            protocol: 0,
            image: "img".into(),
            manifest: digest.clone(),
            arch: "amd64".into(),
            init: digest,
            layers: vec![Digest::of(b"layer").to_string(); config.layers as usize],
            config,
            net: None,
        };
        let run = RunHandle::new(s.handle(), store.clone(), record, init);
        Self {
            server: Some(Server::start(dir.path(), run).unwrap()),
            dir,
            store,
        }
    }

    fn client(&self) -> Client {
        Client::connect(self.dir.path()).unwrap()
    }
}

/// A connected exec stream.
fn exec_stream(sock: &Path, id: u32, stream: ExecStream) -> UnixStream {
    let mut s = connect(sock, port::EXEC);
    s.write_all(&stream.header(id)).unwrap();
    s
}

fn next_host(c: &mut UnixStream) -> HostMessage {
    read_message::<_, HostMessage>(c).unwrap().expect("a message")
}

/// Agent sandbox design §6.2: an exec's descriptors cross the control socket, its signals
/// follow, and it takes the main process's environment and directory.
#[test]
fn execs_run_through_the_control_socket() {
    let vm = fake(|sock, _| {
        let (mut c, out, err) = boot4(&sock);
        let HostMessage::ExecStart(e) = next_host(&mut c) else {
            panic!()
        };
        assert_eq!(e.process.cmd, ["cat", "-"]);
        assert_eq!(e.process.env, ["A=1", "B=2"]);
        assert_eq!(e.process.working_dir.as_deref(), Some("/w"));
        assert!(e.stdin && e.tty.is_none());
        send(&mut c, GuestMessage::ExecStarted(ExecStarted { id: e.id }));
        let mut stdin = exec_stream(&sock, e.id, ExecStream::Stdin);
        let mut stdout = exec_stream(&sock, e.id, ExecStream::Stdout);
        let mut stderr = exec_stream(&sock, e.id, ExecStream::Stderr);
        let mut typed = Vec::new();
        stdin.read_to_end(&mut typed).unwrap();
        stdout.write_all(&typed).unwrap();
        stderr.write_all(b"oops").unwrap();
        let HostMessage::ExecSignal(s) = next_host(&mut c) else {
            panic!()
        };
        assert_eq!((s.id, s.sig), (e.id, 15));
        drop((stdout, stderr));
        send(
            &mut c,
            GuestMessage::ExecExited(ExecExited {
                id: e.id,
                signaled: true,
                code: 15,
                oom: false,
            }),
        );
        // The second one's client goes away: SIGHUP.
        let HostMessage::ExecStart(e) = next_host(&mut c) else {
            panic!()
        };
        assert!(!e.stdin);
        send(&mut c, GuestMessage::ExecStarted(ExecStarted { id: e.id }));
        let streams = [ExecStream::Stdout, ExecStream::Stderr].map(|s| exec_stream(&sock, e.id, s));
        let HostMessage::ExecSignal(s) = next_host(&mut c) else {
            panic!()
        };
        assert_eq!((s.id, s.sig), (e.id, 1));
        drop((streams, out, err));
        exited(&mut c, 0);
    });
    let (st, _) = streams(None);
    let mut s = Session::start(vm, config(), st, opts_exec()).unwrap();
    assert!(s.wait_running());
    let run = Controlled::new(&s, None);
    let (o, ()) = drive(s, |_| {
        let request = |cmd: &[&str], stdin| ExecRequest {
            cmd: cmd.iter().map(ToString::to_string).collect(),
            env: vec!["B=2".into()],
            stdin,
            ..ExecRequest::default()
        };
        let pipe = || std::io::pipe().unwrap();
        let ((in_r, mut in_w), (mut out_r, out_w), (mut err_r, err_w)) = (pipe(), pipe(), pipe());
        let exec = run
            .client()
            .exec(
                request(&["cat", "-"], true),
                Some(in_r.as_fd()),
                out_w.as_fd(),
                err_w.as_fd(),
            )
            .unwrap();
        drop((in_r, out_w, err_w));
        in_w.write_all(b"typed").unwrap();
        drop(in_w);
        let mut out = [0u8; 5];
        out_r.read_exact(&mut out).unwrap();
        assert_eq!(&out, b"typed");
        SignalTarget::terminate(&exec.target().unwrap());
        assert_eq!(exec.wait(), Ok(128 + 15));
        let mut err = String::new();
        err_r.read_to_string(&mut err).unwrap();
        assert_eq!(err, "oops", "the run closed its copies too");

        // Too big for a frame: refused here, and the run goes on.
        let big = "x".repeat(100 << 10);
        let null = std::fs::File::options().write(true).open("/dev/null").unwrap();
        let start = |r| run.client().exec(r, None, null.as_fd(), null.as_fd()).unwrap();
        let e = start(request(&[&big], false)).wait().unwrap_err();
        assert!(e.contains("bytes"), "{e}");
        drop(start(request(&["sleep"], false)));
    });
    assert_eq!((o.violation.as_deref(), o.exit_code), (None, 0), "{o:?}");
}

/// A command that cannot start fails its own exec only, even when the host hears of that
/// before it hears of the streams the guest had opened for it.
#[test]
fn a_failed_execs_late_streams_do_not_end_the_run() {
    let vm = fake(|sock, _| {
        let (mut c, out, err) = boot4(&sock);
        let HostMessage::ExecStart(e) = next_host(&mut c) else {
            panic!()
        };
        send(
            &mut c,
            GuestMessage::ExecFailed(ExecFailed::new(e.id, Some(2), "exec /missing: no such file")),
        );
        std::thread::sleep(Duration::from_millis(200));
        for s in [ExecStream::Stdout, ExecStream::Stderr] {
            let mut rest = Vec::new();
            let mut s = exec_stream(&sock, e.id, s);
            s.shutdown(std::net::Shutdown::Write).unwrap();
            s.read_to_end(&mut rest).unwrap();
        }
        // The run goes on.
        let HostMessage::ExecStart(e) = next_host(&mut c) else {
            panic!()
        };
        send(&mut c, GuestMessage::ExecStarted(ExecStarted { id: e.id }));
        drop([ExecStream::Stdout, ExecStream::Stderr].map(|s| exec_stream(&sock, e.id, s)));
        send(
            &mut c,
            GuestMessage::ExecExited(ExecExited {
                id: e.id,
                signaled: false,
                code: 4,
                oom: false,
            }),
        );
        drop((out, err));
        exited(&mut c, 0);
    });
    let (st, _) = streams(None);
    let mut s = Session::start(vm, config(), st, opts_exec()).unwrap();
    assert!(s.wait_running());
    let run = Controlled::new(&s, None);
    let (o, ()) = drive(s, |_| {
        let null = std::fs::File::options().write(true).open("/dev/null").unwrap();
        let exec = |cmd: &str| {
            let request = ExecRequest {
                cmd: vec![cmd.into()],
                ..ExecRequest::default()
            };
            let e = run.client().exec(request, None, null.as_fd(), null.as_fd()).unwrap();
            e.wait()
        };
        let e = exec("/missing").unwrap_err();
        assert!(e.contains("no such file"), "{e}");
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(exec("true"), Ok(4));
    });
    assert_eq!((o.violation.as_deref(), o.exit_code), (None, 0), "{o:?}");
}

fn opts_exec() -> SessionOptions {
    SessionOptions { exec: true, ..opts() }
}

/// A snapshot asked for on the control socket holds `kiln.json`, private to this user, and
/// puts an init layer built for the run in the store; one that fails leaves no directory; a
/// stop is passed on, and the socket goes with the run.
#[test]
fn snapshots_and_stops_through_the_control_socket() {
    use std::os::unix::fs::PermissionsExt;
    let vm = fake(|sock, _| {
        let (mut c, mut out, mut err) = boot4(&sock);
        for _ in 0..2 {
            await_suspend(&mut c);
            drop((out, err));
            send(&mut c, GuestMessage::Suspended);
            drop(c);
            c = come_back(&sock).0;
            send(&mut c, GuestMessage::Running);
            (out, err) = (connect(&sock, port::STDOUT), connect(&sock, port::STDERR));
        }
        assert!(matches!(next_host(&mut c), HostMessage::Shutdown(_)));
        drop((out, err));
        exited(&mut c, 143);
    });
    let (st, _) = streams(None);
    let mut s = Session::start(vm, config(), st, opts_exec()).unwrap();
    let mut run = Controlled::new(&s, Some(b"init"));
    let dest = run.dir.path().join("snap");
    let e = run.client().snapshot(&dest, false).unwrap_err();
    assert!(e.contains("still starting"), "{e}");
    assert!(!dest.exists());
    assert!(s.wait_running());
    let (o, ()) = drive(s, |_| {
        run.client().snapshot(&dest, false).unwrap();
        assert_eq!(dest.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        let record = Record::read(&dest).unwrap();
        assert_eq!((record.protocol, record.image.as_str()), (4, "img"));
        assert!(run.store.has_blob(&Digest::of(b"init")));
        let e = run.client().snapshot(&dest, false).unwrap_err();
        assert!(e.contains("not empty"), "{e}");
        let broken = run.dir.path().join("broken");
        let e = run.client().snapshot(&broken, false).unwrap_err();
        assert!(e.contains("broken"), "{e}");
        assert!(!broken.exists());
        run.client().stop().unwrap();
    });
    assert_eq!((o.violation.as_deref(), o.exit_code), (None, 143), "{o:?}");
    // After the run's end: one that waits for nothing is answered, and nobody can come.
    let late = run.client();
    run.server.take();
    assert!(late.snapshot(&run.dir.path().join("late"), false).is_err());
    assert!(Client::connect(run.dir.path()).is_err());
}

#[test]
fn another_kilns_client_is_refused() {
    let vm = fake(|_, killed| wait_killed(&killed));
    let (st, _) = streams(None);
    let s = Session::start(vm, config(), st, opts_exec()).unwrap();
    let run = Controlled::new(&s, None);
    let ask = |line: &str| {
        let mut c = UnixStream::connect(run.dir.path().join("kiln.sock")).unwrap();
        c.write_all(line.as_bytes()).unwrap();
        let mut reply = String::new();
        c.read_to_string(&mut reply).unwrap();
        reply
    };
    let reply = ask("{\"kiln\": \"9.9.9\", \"op\": {\"unknown\": 1}}\n");
    assert!(reply.contains("the command is kiln 9.9.9"), "{reply}");
    for junk in ["\n", "{}\n", "[1]\n"] {
        assert!(ask(junk).contains("failed"), "{junk:?}");
    }
    run.client().kill().unwrap();
    assert!(s.finish_within(LIMIT).killed);
}
