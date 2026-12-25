//! The host's view of the guest's message sequence (spec §9.5, T9). Every guest
//! message goes through [`Protocol::accept`]; anything out of order is a violation,
//! and the host kills the VM. The accepted sequence is
//!
//! `Hello`, `Stage` 3, 4, 5, 6 (strictly increasing, gaps allowed), `Running`,
//! `Stage` 7, `Exited`
//!
//! with `InitFailed` allowed once at any point after `Hello`, naming a stage no
//! earlier than the one the host has seen (kiln-init records a stage before
//! reporting it; `Running` counts as stage 7, so a guest cannot claim an exec
//! failure, 127 or 126, after its process ran). Nothing may follow `Exited`;
//! whatever follows `InitFailed` is ignored, so the init failure is what is
//! reported. So a guest gets at most nine messages accepted, and the host's
//! memory for a session stays bounded whatever the guest sends.
//!
//! Versions (spec §9.8): the guest's `Hello` names the highest version it
//! speaks; the host accepts 1 to [`PROTOCOL_VERSION`]. A guest may use only what
//! its version defines (`Exited.service` needs 2, and must name one of the run's
//! services), and the host sends only what that version defines: a run whose
//! `Config` needs more ends before `Config` is sent ([`version_refusal`]).

use kiln_proto::{Config, EXIT_INFRA, Exited, GuestMessage, InitFailed, PROTOCOL_VERSION};

/// Why a message was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation(pub String);

impl std::fmt::Display for Violation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// What [`Protocol::accept`] did with a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Accepted {
    /// The first `Hello`: the host answers it with `Config`.
    Hello,
    /// Recorded.
    Recorded,
    /// Arrived after `InitFailed`, and dropped.
    Ignored,
    /// An exec message, in sequence: the exec registry checks its id and state.
    Exec,
}

/// What the guest has reported so far.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Protocol {
    /// The run's service names: the only ones `Exited.service` may name.
    services: Vec<String>,
    /// Pod mode: the guest answers questions about its containers.
    pod: bool,
    /// The version the guest's `Hello` announced (0 before it).
    version: u32,
    hello: bool,
    /// The highest stage reported (2 once `Hello` arrived: it stands for stage 2).
    stage: u8,
    running: bool,
    exited: Option<Exited>,
    failed: Option<InitFailed>,
}

impl Protocol {
    /// A session for a run with these services (none: [`Protocol::default`]).
    pub fn new(config: &Config) -> Self {
        Self {
            services: config.services.iter().map(|s| s.name.clone()).collect(),
            pod: config.mode == kiln_proto::Mode::Pod,
            ..Self::default()
        }
    }

    /// Checks `msg` against the sequence and records it.
    pub fn accept(&mut self, msg: &GuestMessage) -> Result<Accepted, Violation> {
        let v = |s: String| Err(Violation(s));
        if self.failed.is_some() {
            // Init has failed and is ending the VM; its report stands.
            return Ok(Accepted::Ignored);
        }
        if self.terminal() {
            return v(format!("{} after the guest's final message", name(msg)));
        }
        match msg {
            GuestMessage::Hello(h) => {
                if self.hello {
                    return v("a second Hello".into());
                }
                if !(1..=PROTOCOL_VERSION).contains(&h.protocol) {
                    return v(format!(
                        "unsupported guest protocol {} (this kiln speaks 1 to {PROTOCOL_VERSION})",
                        h.protocol
                    ));
                }
                self.version = h.protocol;
                self.hello = true;
                self.stage = 2;
                return Ok(Accepted::Hello);
            }
            _ if !self.hello => return v(format!("{} before Hello", name(msg))),
            GuestMessage::Stage(s) => {
                let n = s.n;
                if !(3..=7).contains(&n) || n <= self.stage {
                    return v(format!("Stage {n} after stage {}", self.stage));
                }
                if (n == 7) != self.running {
                    return v(format!(
                        "Stage {n} {} Running",
                        if self.running { "after" } else { "before" }
                    ));
                }
                self.stage = n;
            }
            GuestMessage::Running => {
                if self.running || self.stage != 6 {
                    return v(format!("Running at stage {}", self.stage));
                }
                self.running = true;
            }
            GuestMessage::Exited(e) => {
                if self.stage != 7 {
                    return v(format!("Exited at stage {}", self.stage));
                }
                if let Some(name) = &e.service {
                    if self.version < 2 {
                        return v(format!("Exited names a service from a protocol {} guest", self.version));
                    }
                    if !self.services.contains(name) {
                        return v(format!("Exited names service {name:?}, which this run does not have"));
                    }
                }
                self.exited = Some(e.clone());
            }
            GuestMessage::ExecStarted(_) | GuestMessage::ExecExited(_) | GuestMessage::ExecFailed(_) => {
                if !self.running {
                    return v(format!("{} before Running", name(msg)));
                }
                return Ok(Accepted::Exec);
            }
            GuestMessage::ContainerUpdated(_) | GuestMessage::Stats(_) => {
                if !self.pod || !self.running {
                    return v(format!("{} outside a running pod", name(msg)));
                }
                return Ok(Accepted::Exec);
            }
            GuestMessage::InitFailed(f) => {
                let seen = if self.running { 7 } else { self.stage };
                if f.stage < seen {
                    return v(format!("InitFailed at stage {} after stage {seen}", f.stage));
                }
                self.failed = Some(f.clone());
            }
            GuestMessage::StepExited(_) | GuestMessage::StepSealed(_) => {
                return v(format!("{} outside build mode", name(msg)));
            }
        }
        Ok(Accepted::Recorded)
    }

    /// `Exited` or `InitFailed` arrived: the guest has nothing more to say.
    pub fn terminal(&self) -> bool {
        self.exited.is_some() || self.failed.is_some()
    }

    pub fn hello(&self) -> bool {
        self.hello
    }

    pub fn running(&self) -> bool {
        self.running
    }

    pub fn stage(&self) -> u8 {
        self.stage
    }

    pub fn exited(&self) -> Option<&Exited> {
        self.exited.as_ref()
    }

    /// The protocol version the guest announced (0 before `Hello`).
    pub fn version(&self) -> u32 {
        self.version
    }

    pub fn init_failed(&self) -> Option<&InitFailed> {
        self.failed.as_ref()
    }

    /// The exit code `kiln run` reports when the host saw no violation (spec §9.5):
    /// the app's, init's failure as Docker numbers it, or 125.
    pub fn exit_code(&self) -> i32 {
        match (&self.exited, &self.failed) {
            (Some(e), _) => e.exit_code(),
            (None, Some(f)) => f.exit_code(),
            (None, None) => EXIT_INFRA,
        }
    }
}

/// Why the host must not send `config` to a guest that speaks `guest`: it needs a
/// later version (spec §9.8 rule 3). The run then ends with 125, before `Config`.
pub fn version_refusal(guest: u32, config: &Config) -> Option<String> {
    let needed = config.required_version();
    (guest < needed).then(|| {
        let what = if needed >= 4 {
            "pod mode needs"
        } else if needed >= 3 {
            "build mode needs"
        } else {
            "the image's services need"
        };
        format!(
            "{what} guest protocol version {needed}, and the guest's kiln-init speaks \
             version {guest}: boot it with a kiln-init from this kiln release"
        )
    })
}

fn name(msg: &GuestMessage) -> &'static str {
    match msg {
        GuestMessage::Hello(_) => "Hello",
        GuestMessage::Stage(_) => "Stage",
        GuestMessage::Running => "Running",
        GuestMessage::Exited(_) => "Exited",
        GuestMessage::InitFailed(_) => "InitFailed",
        GuestMessage::ExecStarted(_) => "ExecStarted",
        GuestMessage::ExecExited(_) => "ExecExited",
        GuestMessage::ExecFailed(_) => "ExecFailed",
        GuestMessage::StepExited(_) => "StepExited",
        GuestMessage::StepSealed(_) => "StepSealed",
        GuestMessage::ContainerUpdated(_) => "ContainerUpdated",
        GuestMessage::Stats(_) => "Stats",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_proto::{ExitMethod, Hello, Process, Ready, Scratch, Service, Stage};

    fn hello() -> GuestMessage {
        GuestMessage::Hello(Hello { protocol: 1 })
    }

    fn config(services: &[&str]) -> Config {
        Config {
            process: Process {
                cmd: vec!["nginx".into()],
                ..Process::default()
            },
            stop_signal: 15,
            tty: None,
            interactive: false,
            hostname: "h".into(),
            network: None,
            layers: 1,
            scratch: Scratch { size_bytes: 64 << 20 },
            exit_method: ExitMethod::Reboot,
            shutdown_grace_secs: 10,
            volumes: Vec::new(),
            pod_disk: None,
            ready_timeout_ms: (!services.is_empty()).then_some(1000),
            mode: kiln_proto::Mode::Run,
            disks: Vec::new(),
            source_date_epoch: None,
            services: services
                .iter()
                .map(|n| Service {
                    name: n.to_string(),
                    process: Process {
                        cmd: vec!["php-fpm".into()],
                        ..Process::default()
                    },
                    ready: Ready::None,
                    stop_signal: 3,
                })
                .collect(),
        }
    }

    fn service_exited(name: &str, code: i32) -> GuestMessage {
        GuestMessage::Exited(Exited {
            service: Some(name.into()),
            ..Exited::main(false, code)
        })
    }

    #[test]
    fn versions_one_and_two_are_accepted_and_the_config_needs_its_own() {
        for v in [1, 2, 3, 4] {
            let mut p = Protocol::default();
            assert_eq!(
                p.accept(&GuestMessage::Hello(Hello { protocol: v })),
                Ok(Accepted::Hello)
            );
            assert_eq!(p.version(), v);
        }
        let mut p = Protocol::default();
        let why = p.accept(&GuestMessage::Hello(Hello { protocol: 5 })).unwrap_err();
        assert!(
            why.0.contains("unsupported guest protocol 5 (this kiln speaks 1 to 4)"),
            "{why}"
        );
        assert_eq!(version_refusal(1, &config(&[])), None);
        assert_eq!(version_refusal(2, &config(&["php-fpm"])), None);
        let why = version_refusal(1, &config(&["php-fpm"])).unwrap();
        assert!(why.contains("version 2") && why.contains("speaks version 1"), "{why}");
        let build = Config {
            process: Process::default(),
            mode: kiln_proto::Mode::Build,
            ..config(&[])
        };
        build.validate().unwrap();
        let why = version_refusal(2, &build).unwrap();
        assert!(
            why.contains("build mode needs guest protocol version 3") && why.contains("speaks version 2"),
            "{why}"
        );
        assert_eq!(version_refusal(3, &build), None);
    }

    #[test]
    fn a_service_ending_the_run() {
        let c = config(&["php-fpm"]);
        let boot = |p: &mut Protocol, version: u32| {
            for m in [
                GuestMessage::Hello(Hello { protocol: version }),
                stage(6),
                GuestMessage::Running,
                stage(7),
            ] {
                p.accept(&m).unwrap();
            }
        };
        let mut p = Protocol::new(&c);
        boot(&mut p, 2);
        p.accept(&service_exited("php-fpm", 70)).unwrap();
        assert_eq!(p.exit_code(), 70);
        assert_eq!(p.exited().unwrap().service.as_deref(), Some("php-fpm"));
        // A name the run does not have, or any name from a version 1 guest, is a lie.
        let mut p = Protocol::new(&c);
        boot(&mut p, 2);
        let why = p.accept(&service_exited("nginx", 0)).unwrap_err();
        assert!(why.0.contains("does not have"), "{why}");
        let mut p = Protocol::new(&c);
        boot(&mut p, 1);
        let why = p.accept(&service_exited("php-fpm", 0)).unwrap_err();
        assert!(why.0.contains("protocol 1 guest"), "{why}");
        let mut p = Protocol::default();
        boot(&mut p, 2);
        assert!(p.accept(&service_exited("php-fpm", 0)).is_err());
    }

    fn stage(n: u8) -> GuestMessage {
        GuestMessage::Stage(Stage { n })
    }

    fn exited(code: i32) -> GuestMessage {
        GuestMessage::Exited(Exited::main(false, code))
    }

    fn failed(stage: u8, errno: Option<i32>) -> GuestMessage {
        GuestMessage::InitFailed(InitFailed::new(stage, errno, "x"))
    }

    fn run(msgs: &[GuestMessage]) -> Result<Protocol, (usize, Violation)> {
        let mut p = Protocol::default();
        for (i, m) in msgs.iter().enumerate() {
            p.accept(m).map_err(|v| (i, v))?;
        }
        Ok(p)
    }

    #[test]
    fn exec_messages_only_while_running() {
        let started = GuestMessage::ExecStarted(kiln_proto::ExecStarted { id: 1 });
        let mut p = run(&[hello(), stage(6)]).unwrap();
        assert!(p.accept(&started).is_err(), "before Running");
        let mut p = run(&[hello(), stage(6), GuestMessage::Running]).unwrap();
        assert_eq!(p.accept(&started), Ok(Accepted::Exec));
        p.accept(&stage(7)).unwrap();
        assert_eq!(p.accept(&started), Ok(Accepted::Exec));
        p.accept(&exited(0)).unwrap();
        assert!(p.accept(&started).is_err(), "after Exited");
    }

    #[test]
    fn build_messages_are_refused_in_run_mode() {
        let step_exited = GuestMessage::StepExited(kiln_proto::StepExited {
            id: 1,
            code: Some(0),
            signal: None,
        });
        let step_sealed = GuestMessage::StepSealed(kiln_proto::StepSealed {
            id: 1,
            offset: 0,
            len: 4096,
            sha256: "0".repeat(64),
            entries: 1,
        });
        for (msg, name) in [(step_exited, "StepExited"), (step_sealed, "StepSealed")] {
            for prefix in [&[hello()][..], &[hello(), stage(6), GuestMessage::Running]] {
                let mut p = run(prefix).unwrap();
                let why = p.accept(&msg).unwrap_err();
                assert!(why.0.contains(name) && why.0.ends_with("outside build mode"), "{why}");
            }
        }
    }

    #[test]
    fn the_normal_sequence() {
        let all = [
            hello(),
            stage(3),
            stage(4),
            stage(5),
            stage(6),
            GuestMessage::Running,
            stage(7),
            exited(3),
        ];
        let p = run(&all).unwrap();
        assert!(p.terminal() && p.running());
        assert_eq!(p.exit_code(), 3);
        let mut q = Protocol::default();
        assert_eq!(q.accept(&hello()), Ok(Accepted::Hello));
        assert_eq!(q.accept(&stage(3)), Ok(Accepted::Recorded));
        // Gaps are allowed (the guest reports stages, they need not all be seen).
        run(&[hello(), stage(6), GuestMessage::Running, stage(7), exited(0)]).unwrap();
    }

    #[test]
    fn init_failures_end_the_sequence_anywhere_after_hello() {
        let all = [
            hello(),
            stage(3),
            stage(4),
            stage(5),
            stage(6),
            GuestMessage::Running,
            stage(7),
        ];
        for prefix in 1..=7 {
            let mut msgs = all[..prefix].to_vec();
            msgs.push(failed(7, None));
            assert_eq!(run(&msgs).unwrap().exit_code(), EXIT_INFRA);
            if prefix <= 5 {
                // Before Running, an exec failure at stage 6 is 127.
                msgs.pop();
                msgs.push(failed(6, Some(2)));
                assert_eq!(run(&msgs).unwrap().exit_code(), 127);
            }
            // Whatever follows InitFailed is ignored: the failure is reported.
            let mut p = run(&msgs).unwrap();
            let code = p.exit_code();
            for late in [stage(7), GuestMessage::Running, exited(0), failed(7, None), hello()] {
                assert_eq!(p.accept(&late), Ok(Accepted::Ignored), "{msgs:?} {late:?}");
            }
            assert_eq!(
                (p.exit_code(), p.init_failed()),
                (code, run(&msgs).unwrap().init_failed())
            );
        }
        assert_eq!(run(&[hello(), failed(3, None)]).unwrap().exit_code(), EXIT_INFRA);
    }

    /// kiln-init records a stage before reporting it, so its failure never names an
    /// earlier stage than the host saw; a guest claiming one is lying (for instance
    /// an exec failure, 127, after its process ran).
    #[test]
    fn init_failures_cannot_name_a_stage_already_passed() {
        let bad: [&[GuestMessage]; 4] = [
            &[hello(), stage(4), failed(3, None)],
            &[hello(), stage(6), GuestMessage::Running, failed(6, Some(2))],
            &[hello(), stage(6), GuestMessage::Running, stage(7), failed(6, Some(2))],
            &[hello(), failed(1, None)],
        ];
        for msgs in bad {
            let (at, why) = run(msgs).unwrap_err();
            assert_eq!(at, msgs.len() - 1, "{msgs:?}: {why}");
            assert!(why.0.starts_with("InitFailed at stage"), "{why}");
        }
        // The stage being entered, before it was reported, is fine.
        assert_eq!(
            run(&[hello(), stage(4), failed(5, None)]).unwrap().exit_code(),
            EXIT_INFRA
        );
        assert_eq!(run(&[hello(), stage(5), failed(6, Some(13))]).unwrap().exit_code(), 126);
    }

    #[test]
    fn out_of_order_messages_are_violations() {
        let bad: [&[GuestMessage]; 13] = [
            &[stage(3)],
            &[GuestMessage::Running],
            &[failed(2, None)],
            &[hello(), hello()],
            &[hello(), stage(3), stage(3)],
            &[hello(), stage(4), stage(3)],
            &[hello(), stage(2)],
            &[hello(), stage(8)],
            &[hello(), stage(5), GuestMessage::Running],
            &[hello(), stage(6), stage(7)],
            &[hello(), stage(6), GuestMessage::Running, GuestMessage::Running],
            &[hello(), stage(6), GuestMessage::Running, exited(0)],
            &[hello(), stage(6), GuestMessage::Running, stage(7), exited(0), exited(0)],
        ];
        for msgs in bad {
            let (at, why) = run(msgs).unwrap_err();
            assert_eq!(at, msgs.len() - 1, "{msgs:?}: {why}");
        }
        let (_, why) = run(&[GuestMessage::Hello(Hello { protocol: 5 })]).unwrap_err();
        assert!(why.0.contains("unsupported guest protocol 5"), "{why}");
    }

    #[test]
    fn only_a_pod_answers_questions() {
        let stats = GuestMessage::Stats(Box::new(kiln_proto::Stats { id: 1, usage: None }));
        assert!(run(&[hello(), stage(6), GuestMessage::Running, stats.clone()]).is_err());
        let mut p = Protocol {
            pod: true,
            ..Protocol::default()
        };
        p.accept(&hello()).unwrap();
        assert!(p.accept(&stats).is_err(), "before it runs");
        p.accept(&stage(6)).unwrap();
        p.accept(&GuestMessage::Running).unwrap();
        assert_eq!(p.accept(&stats).unwrap(), Accepted::Exec);
    }

    #[test]
    fn a_stage_flood_is_refused_at_the_first_repeat() {
        let mut p = Protocol::default();
        p.accept(&hello()).unwrap();
        p.accept(&stage(3)).unwrap();
        assert!(p.accept(&stage(3)).is_err());
    }

    #[test]
    fn without_a_final_message_the_run_failed() {
        assert_eq!(Protocol::default().exit_code(), EXIT_INFRA);
        let p = run(&[hello(), stage(6), GuestMessage::Running]).unwrap();
        assert_eq!(p.exit_code(), EXIT_INFRA);
    }
}
