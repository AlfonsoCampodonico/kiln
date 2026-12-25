//! Control messages (spec §9.5). Each direction has its own enum, so a message
//! sent the wrong way fails to decode like any other violation.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::build::{RunStep, StepExited, StepSealed};
use crate::config::Config;
use crate::error::{ProtoError, Result};
use crate::exec::{ExecExited, ExecFailed, ExecSignal, ExecStart, ExecStarted, ExecWindowSize, check_code, check_id};
use crate::pod::{ContainerStart, ContainerUpdate, ContainerUpdated, Stats, StatsRequest};
use crate::volume::FileUpdate;

/// The number of `kiln-init` stages (spec §9.6).
pub const STAGES: u8 = 7;
/// The longest `InitFailed` message, in bytes. [`InitFailed::new`] truncates to it.
pub const MAX_MESSAGE_BYTES: usize = 4096;
/// The longest payload error reason kept, in characters.
const MAX_REASON_CHARS: usize = 200;

/// The name of `kiln-init` stage `n` (1-based), for diagnostics.
pub fn stage_name(n: u8) -> &'static str {
    match n {
        1 => "early",
        2 => "control",
        3 => "storage",
        4 => "root",
        5 => "identity",
        6 => "process",
        7 => "supervise",
        _ => "unknown",
    }
}

/// The guest's first message; the host answers with `Config`, once per run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hello {
    pub protocol: u32,
}

/// `kiln-init` entered stage `n` (diagnostics only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stage {
    pub n: u8,
}

/// The run ended, and its stdout and stderr reached EOF. With `signaled`, `code`
/// is the signal that killed the process. Without `service` the status is the
/// main process's; with it (protocol version 2), that service exited first and
/// ended the run, and the status is the service's. Guest-asserted (spec §3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Exited {
    pub signaled: bool,
    pub code: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
}

impl Exited {
    /// The main process's status.
    pub fn main(signaled: bool, code: i32) -> Self {
        Self {
            signaled,
            code,
            service: None,
        }
    }
}

/// `kiln-init` failed in `stage`. At stage 6, `errno` is set only when exec(2)
/// of the entrypoint failed. `message` is untrusted text: sanitise it before
/// printing ([`InitFailed::describe`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitFailed {
    pub stage: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub errno: Option<i32>,
    pub message: String,
}

impl InitFailed {
    /// Builds the message, truncating `message` to [`MAX_MESSAGE_BYTES`] on a
    /// character boundary.
    pub fn new(stage: u8, errno: Option<i32>, message: &str) -> Self {
        let mut end = message.len().min(MAX_MESSAGE_BYTES);
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        Self {
            stage,
            errno,
            message: message[..end].to_string(),
        }
    }
}

/// Send `stopSignal` to the main process, then SIGKILL everything after `grace_secs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Shutdown {
    pub grace_secs: u32,
}

/// Forward signal `sig` to the main process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Signal {
    pub sig: i32,
}

/// The terminal's size (`tty` mode only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowSize {
    pub rows: u16,
    pub cols: u16,
}

/// A payload with no fields (`Running`): exactly `{}`.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

/// Messages from the guest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuestMessage {
    Hello(Hello),
    Stage(Stage),
    /// The workload started; ends the boot timeout.
    Running,
    Exited(Exited),
    InitFailed(InitFailed),
    ExecStarted(ExecStarted),
    ExecExited(ExecExited),
    ExecFailed(ExecFailed),
    /// Version 3: the build step's command ended.
    StepExited(StepExited),
    /// Version 3: the build step's diff is on the output disk.
    StepSealed(StepSealed),
    /// Version 4: the answer to `ContainerUpdate`.
    ContainerUpdated(ContainerUpdated),
    /// Version 4: the answer to `StatsRequest`.
    Stats(Box<Stats>),
}

/// Messages from the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostMessage {
    Config(Box<Config>),
    Shutdown(Shutdown),
    Signal(Signal),
    WindowSize(WindowSize),
    ExecStart(ExecStart),
    ExecSignal(ExecSignal),
    ExecWindowSize(ExecWindowSize),
    FileUpdate(FileUpdate),
    /// Version 3: run a build step.
    RunStep(Box<RunStep>),
    /// Version 3: the build is over; sync and end the VM.
    Finish,
    /// Version 4: start a container of the pod.
    ContainerStart(Box<ContainerStart>),
    /// Version 4: change a container's limits.
    ContainerUpdate(ContainerUpdate),
    /// Version 4: ask for a container's usage.
    StatsRequest(StatsRequest),
}

const HELLO: u8 = 1;
const CONFIG: u8 = 2;
const STAGE: u8 = 3;
const RUNNING: u8 = 4;
const EXITED: u8 = 5;
const INIT_FAILED: u8 = 6;
const SHUTDOWN: u8 = 7;
const SIGNAL: u8 = 8;
const WINDOW_SIZE: u8 = 9;
const EXEC_START: u8 = 10;
const EXEC_SIGNAL: u8 = 11;
const EXEC_WINDOW_SIZE: u8 = 12;
const FILE_UPDATE: u8 = 13;
const EXEC_STARTED: u8 = 14;
const EXEC_EXITED: u8 = 15;
const EXEC_FAILED: u8 = 16;
const RUN_STEP: u8 = 17;
const FINISH: u8 = 18;
const STEP_EXITED: u8 = 19;
const STEP_SEALED: u8 = 20;
const CONTAINER_START: u8 = 21;
const CONTAINER_UPDATE: u8 = 22;
const CONTAINER_UPDATED: u8 = 23;
const STATS_REQUEST: u8 = 24;
const STATS: u8 = 25;

fn type_name(ty: u8) -> Option<&'static str> {
    Some(match ty {
        HELLO => "Hello",
        CONFIG => "Config",
        STAGE => "Stage",
        RUNNING => "Running",
        EXITED => "Exited",
        INIT_FAILED => "InitFailed",
        SHUTDOWN => "Shutdown",
        SIGNAL => "Signal",
        WINDOW_SIZE => "WindowSize",
        EXEC_START => "ExecStart",
        EXEC_SIGNAL => "ExecSignal",
        EXEC_WINDOW_SIZE => "ExecWindowSize",
        FILE_UPDATE => "FileUpdate",
        EXEC_STARTED => "ExecStarted",
        EXEC_EXITED => "ExecExited",
        EXEC_FAILED => "ExecFailed",
        RUN_STEP => "RunStep",
        FINISH => "Finish",
        STEP_EXITED => "StepExited",
        STEP_SEALED => "StepSealed",
        CONTAINER_START => "ContainerStart",
        CONTAINER_UPDATE => "ContainerUpdate",
        CONTAINER_UPDATED => "ContainerUpdated",
        STATS_REQUEST => "StatsRequest",
        STATS => "Stats",
        _ => return None,
    })
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for super::GuestMessage {}
    impl Sealed for super::HostMessage {}
}

/// A direction's message set: [`GuestMessage`] or [`HostMessage`].
pub trait Message: sealed::Sealed + Sized {
    /// The frame's type byte.
    fn message_type(&self) -> u8;
    /// Checks every value against its allowed range.
    fn validate(&self) -> Result<()>;
    /// The JSON payload.
    fn payload(&self) -> Vec<u8>;
    /// Decodes and validates a frame of this direction.
    fn decode(ty: u8, payload: &[u8]) -> Result<Self>;
}

/// Parses a payload that must be exactly one JSON object.
fn parse<T: DeserializeOwned>(ty: u8, payload: &[u8]) -> Result<T> {
    let name = type_name(ty).unwrap_or("unknown");
    if payload.first() != Some(&b'{') || payload.last() != Some(&b'}') {
        return Err(ProtoError::Payload {
            name,
            reason: "not a single JSON object".into(),
        });
    }
    serde_json::from_slice(payload).map_err(|e| ProtoError::Payload {
        name,
        reason: sanitize(&e.to_string()),
    })
}

/// serde quotes unknown field names raw, and the guest chooses them: escape
/// control characters and cap the length before the text can reach a terminal.
fn sanitize(text: &str) -> String {
    text.escape_debug().take(MAX_REASON_CHARS).collect()
}

fn json<T: Serialize>(value: &T) -> Vec<u8> {
    serde_json::to_vec(value).expect("protocol messages serialize")
}

fn wrong_direction(ty: u8) -> ProtoError {
    match type_name(ty) {
        Some(name) => ProtoError::WrongDirection { ty, name },
        None => ProtoError::UnknownType(ty),
    }
}

fn check_stage(name: &'static str, n: u8) -> Result<()> {
    if (1..=STAGES).contains(&n) {
        Ok(())
    } else {
        Err(ProtoError::invalid(name, format!("stage {n} is not 1..={STAGES}")))
    }
}

fn check_errno(name: &'static str, errno: Option<i32>) -> Result<()> {
    match errno {
        Some(e) if !(1..=4095).contains(&e) => Err(ProtoError::invalid(name, format!("errno {e}"))),
        _ => Ok(()),
    }
}

fn check_text(name: &'static str, message: &str) -> Result<()> {
    if message.len() > MAX_MESSAGE_BYTES {
        return Err(ProtoError::invalid(name, format!("message of {} bytes", message.len())));
    }
    Ok(())
}

impl Message for GuestMessage {
    fn message_type(&self) -> u8 {
        match self {
            GuestMessage::Hello(_) => HELLO,
            GuestMessage::Stage(_) => STAGE,
            GuestMessage::Running => RUNNING,
            GuestMessage::Exited(_) => EXITED,
            GuestMessage::InitFailed(_) => INIT_FAILED,
            GuestMessage::ExecStarted(_) => EXEC_STARTED,
            GuestMessage::ExecExited(_) => EXEC_EXITED,
            GuestMessage::ExecFailed(_) => EXEC_FAILED,
            GuestMessage::StepExited(_) => STEP_EXITED,
            GuestMessage::StepSealed(_) => STEP_SEALED,
            GuestMessage::ContainerUpdated(_) => CONTAINER_UPDATED,
            GuestMessage::Stats(_) => STATS,
        }
    }

    fn validate(&self) -> Result<()> {
        match self {
            GuestMessage::Hello(h) if h.protocol == 0 => Err(ProtoError::invalid("Hello", "protocol 0")),
            GuestMessage::Hello(_) | GuestMessage::Running => Ok(()),
            GuestMessage::Stage(s) => check_stage("Stage", s.n),
            GuestMessage::Exited(e) => {
                check_code("Exited", e.signaled, e.code)?;
                match &e.service {
                    Some(name) if !crate::config::valid_service_name(name) => {
                        Err(ProtoError::invalid("Exited", "service name"))
                    }
                    _ => Ok(()),
                }
            }
            GuestMessage::ExecStarted(e) => check_id("ExecStarted", e.id),
            GuestMessage::ExecExited(e) => {
                check_id("ExecExited", e.id)?;
                check_code("ExecExited", e.signaled, e.code)
            }
            GuestMessage::ExecFailed(f) => {
                check_id("ExecFailed", f.id)?;
                check_errno("ExecFailed", f.errno)?;
                check_text("ExecFailed", &f.message)
            }
            GuestMessage::InitFailed(f) => {
                check_stage("InitFailed", f.stage)?;
                check_errno("InitFailed", f.errno)?;
                check_text("InitFailed", &f.message)
            }
            GuestMessage::StepExited(e) => e.validate(),
            GuestMessage::StepSealed(s) => s.validate(),
            GuestMessage::ContainerUpdated(u) => {
                check_id("ContainerUpdated", u.id)?;
                check_text("ContainerUpdated", u.error.as_deref().unwrap_or(""))
            }
            GuestMessage::Stats(s) => check_id("Stats", s.id),
        }
    }

    fn payload(&self) -> Vec<u8> {
        match self {
            GuestMessage::Hello(h) => json(h),
            GuestMessage::Stage(s) => json(s),
            GuestMessage::Running => json(&Empty {}),
            GuestMessage::Exited(e) => json(e),
            GuestMessage::InitFailed(f) => json(f),
            GuestMessage::ExecStarted(e) => json(e),
            GuestMessage::ExecExited(e) => json(e),
            GuestMessage::ExecFailed(f) => json(f),
            GuestMessage::StepExited(e) => json(e),
            GuestMessage::StepSealed(s) => json(s),
            GuestMessage::ContainerUpdated(u) => json(u),
            GuestMessage::Stats(s) => json(s),
        }
    }

    fn decode(ty: u8, payload: &[u8]) -> Result<Self> {
        let msg = match ty {
            HELLO => GuestMessage::Hello(parse(ty, payload)?),
            STAGE => GuestMessage::Stage(parse(ty, payload)?),
            RUNNING => {
                parse::<Empty>(ty, payload)?;
                GuestMessage::Running
            }
            EXITED => GuestMessage::Exited(parse(ty, payload)?),
            INIT_FAILED => GuestMessage::InitFailed(parse(ty, payload)?),
            EXEC_STARTED => GuestMessage::ExecStarted(parse(ty, payload)?),
            EXEC_EXITED => GuestMessage::ExecExited(parse(ty, payload)?),
            EXEC_FAILED => GuestMessage::ExecFailed(parse(ty, payload)?),
            STEP_EXITED => GuestMessage::StepExited(parse(ty, payload)?),
            STEP_SEALED => GuestMessage::StepSealed(parse(ty, payload)?),
            CONTAINER_UPDATED => GuestMessage::ContainerUpdated(parse(ty, payload)?),
            STATS => GuestMessage::Stats(Box::new(parse(ty, payload)?)),
            _ => return Err(wrong_direction(ty)),
        };
        msg.validate()?;
        Ok(msg)
    }
}

impl Message for HostMessage {
    fn message_type(&self) -> u8 {
        match self {
            HostMessage::Config(_) => CONFIG,
            HostMessage::Shutdown(_) => SHUTDOWN,
            HostMessage::Signal(_) => SIGNAL,
            HostMessage::WindowSize(_) => WINDOW_SIZE,
            HostMessage::ExecStart(_) => EXEC_START,
            HostMessage::ExecSignal(_) => EXEC_SIGNAL,
            HostMessage::ExecWindowSize(_) => EXEC_WINDOW_SIZE,
            HostMessage::FileUpdate(_) => FILE_UPDATE,
            HostMessage::RunStep(_) => RUN_STEP,
            HostMessage::Finish => FINISH,
            HostMessage::ContainerStart(_) => CONTAINER_START,
            HostMessage::ContainerUpdate(_) => CONTAINER_UPDATE,
            HostMessage::StatsRequest(_) => STATS_REQUEST,
        }
    }

    fn validate(&self) -> Result<()> {
        match self {
            HostMessage::Config(c) => c.validate(),
            HostMessage::Signal(s) if crate::signal::name(s.sig).is_none() => {
                Err(ProtoError::invalid("Signal", format!("signal {}", s.sig)))
            }
            HostMessage::ExecStart(e) => e.validate(),
            HostMessage::ExecSignal(s) => {
                check_id("ExecSignal", s.id)?;
                if crate::signal::name(s.sig).is_none() {
                    return Err(ProtoError::invalid("ExecSignal", format!("signal {}", s.sig)));
                }
                Ok(())
            }
            HostMessage::ExecWindowSize(w) => check_id("ExecWindowSize", w.id),
            HostMessage::FileUpdate(u) => u.validate(),
            HostMessage::RunStep(s) => s.validate(),
            HostMessage::ContainerStart(c) => c.validate(),
            HostMessage::ContainerUpdate(u) => u.validate(),
            HostMessage::StatsRequest(s) => check_id("StatsRequest", s.id),
            HostMessage::Signal(_) | HostMessage::Shutdown(_) | HostMessage::WindowSize(_) | HostMessage::Finish => {
                Ok(())
            }
        }
    }

    fn payload(&self) -> Vec<u8> {
        match self {
            HostMessage::Config(c) => json(c),
            HostMessage::Shutdown(s) => json(s),
            HostMessage::Signal(s) => json(s),
            HostMessage::WindowSize(w) => json(w),
            HostMessage::ExecStart(e) => json(e),
            HostMessage::ExecSignal(s) => json(s),
            HostMessage::ExecWindowSize(w) => json(w),
            HostMessage::FileUpdate(u) => json(u),
            HostMessage::RunStep(s) => json(s),
            HostMessage::Finish => json(&Empty {}),
            HostMessage::ContainerStart(c) => json(c),
            HostMessage::ContainerUpdate(u) => json(u),
            HostMessage::StatsRequest(s) => json(s),
        }
    }

    fn decode(ty: u8, payload: &[u8]) -> Result<Self> {
        let msg = match ty {
            CONFIG => HostMessage::Config(Box::new(parse(ty, payload)?)),
            SHUTDOWN => HostMessage::Shutdown(parse(ty, payload)?),
            SIGNAL => HostMessage::Signal(parse(ty, payload)?),
            WINDOW_SIZE => HostMessage::WindowSize(parse(ty, payload)?),
            EXEC_START => HostMessage::ExecStart(parse(ty, payload)?),
            EXEC_SIGNAL => HostMessage::ExecSignal(parse(ty, payload)?),
            EXEC_WINDOW_SIZE => HostMessage::ExecWindowSize(parse(ty, payload)?),
            FILE_UPDATE => HostMessage::FileUpdate(parse(ty, payload)?),
            RUN_STEP => HostMessage::RunStep(Box::new(parse(ty, payload)?)),
            FINISH => {
                parse::<Empty>(ty, payload)?;
                HostMessage::Finish
            }
            CONTAINER_START => HostMessage::ContainerStart(Box::new(parse(ty, payload)?)),
            CONTAINER_UPDATE => HostMessage::ContainerUpdate(parse(ty, payload)?),
            STATS_REQUEST => HostMessage::StatsRequest(parse(ty, payload)?),
            _ => return Err(wrong_direction(ty)),
        };
        msg.validate()?;
        Ok(msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payloads_are_compact_json_objects() {
        assert_eq!(
            GuestMessage::Hello(Hello { protocol: 1 }).payload(),
            br#"{"protocol":1}"#
        );
        assert_eq!(GuestMessage::Running.payload(), b"{}");
        assert_eq!(
            HostMessage::Shutdown(Shutdown { grace_secs: 10 }).payload(),
            br#"{"graceSecs":10}"#
        );
        let f = GuestMessage::InitFailed(InitFailed::new(3, None, "no disk"));
        assert_eq!(f.payload(), br#"{"stage":3,"message":"no disk"}"#);
    }

    #[test]
    fn each_direction_rejects_the_other() {
        let err = HostMessage::decode(HELLO, br#"{"protocol":1}"#).unwrap_err();
        assert!(
            matches!(err, ProtoError::WrongDirection { ty: 1, name: "Hello" }),
            "{err}"
        );
        let err = GuestMessage::decode(SHUTDOWN, br#"{"graceSecs":1}"#).unwrap_err();
        assert!(matches!(err, ProtoError::WrongDirection { ty: 7, .. }), "{err}");
        assert!(matches!(
            GuestMessage::decode(0, b"{}"),
            Err(ProtoError::UnknownType(0))
        ));
        assert!(matches!(
            HostMessage::decode(200, b"{}"),
            Err(ProtoError::UnknownType(200))
        ));
    }

    #[test]
    fn payloads_must_be_exactly_the_expected_object() {
        for bad in [
            &br#"{"protocol":1,"extra":true}"#[..],
            br#"[1]"#,
            br#" {"protocol":1}"#,
            br#"{"protocol":1} "#,
            br#"{"protocol":1}{}"#,
            br#"{"protocol":"1"}"#,
            br#"{"protocol":1,"protocol":2}"#,
            br#"{}"#,
            b"",
            b"\xff",
        ] {
            let err = GuestMessage::decode(HELLO, bad).unwrap_err();
            assert!(
                matches!(err, ProtoError::Payload { name: "Hello", .. }),
                "{:?}: {err}",
                String::from_utf8_lossy(bad)
            );
        }
        assert!(GuestMessage::decode(RUNNING, br#"{"a":1}"#).is_err());
        assert_eq!(GuestMessage::decode(RUNNING, b"{ }").unwrap(), GuestMessage::Running);
    }

    #[test]
    fn values_are_range_checked_on_decode() {
        assert!(GuestMessage::decode(STAGE, br#"{"n":0}"#).is_err());
        assert!(GuestMessage::decode(STAGE, br#"{"n":8}"#).is_err());
        assert!(GuestMessage::decode(EXITED, br#"{"signaled":false,"code":256}"#).is_err());
        assert!(GuestMessage::decode(EXITED, br#"{"signaled":true,"code":0}"#).is_err());
        assert!(GuestMessage::decode(EXITED, br#"{"signaled":true,"code":9}"#).is_ok());
        assert!(GuestMessage::decode(EXITED, br#"{"signaled":false,"code":1,"service":"php-fpm"}"#).is_ok());
        assert!(GuestMessage::decode(EXITED, br#"{"signaled":false,"code":1,"service":null}"#).is_ok());
        assert!(GuestMessage::decode(EXITED, br#"{"signaled":false,"code":1,"service":"Bad Name"}"#).is_err());
        assert!(GuestMessage::decode(EXITED, br#"{"signaled":false,"code":1,"service":""}"#).is_err());
        assert!(GuestMessage::decode(INIT_FAILED, br#"{"stage":6,"errno":0,"message":""}"#).is_err());
        assert!(GuestMessage::decode(INIT_FAILED, br#"{"stage":6,"errno":null,"message":""}"#).is_ok());
        assert!(HostMessage::decode(SIGNAL, br#"{"sig":0}"#).is_err());
        assert!(HostMessage::decode(SIGNAL, br#"{"sig":32}"#).is_err());
        assert!(GuestMessage::decode(HELLO, br#"{"protocol":0}"#).is_err());
    }

    #[test]
    fn payload_errors_do_not_echo_guest_control_bytes_or_bulk() {
        let err = GuestMessage::decode(HELLO, "{\"\\u001b]0;pwned\\u0007\":1}".as_bytes()).unwrap_err();
        assert!(matches!(err, ProtoError::Payload { .. }), "{err}");
        let shown = err.to_string();
        assert!(shown.bytes().all(|b| b >= 0x20 && b != 0x7f), "{shown:?}");
        assert!(shown.contains("pwned"), "{shown}");
        let huge = format!("{{\"{}\":1}}", "k".repeat(60_000));
        let ProtoError::Payload { reason, .. } = GuestMessage::decode(HELLO, huge.as_bytes()).unwrap_err() else {
            panic!("expected a payload error");
        };
        assert!(
            reason.chars().count() <= MAX_REASON_CHARS,
            "{} chars",
            reason.chars().count()
        );
    }

    #[test]
    fn build_messages_have_their_own_types_and_directions() {
        let sealed = GuestMessage::StepSealed(StepSealed {
            id: 2,
            offset: 4096,
            len: 2048,
            sha256: "0".repeat(64),
            entries: 3,
        });
        assert_eq!(sealed.message_type(), 20);
        assert_eq!(GuestMessage::decode(20, &sealed.payload()).unwrap(), sealed);
        let exited = GuestMessage::StepExited(StepExited {
            id: 2,
            code: None,
            signal: Some(9),
        });
        assert_eq!(exited.payload(), br#"{"id":2,"signal":9}"#);
        assert_eq!(HostMessage::decode(18, b"{}").unwrap(), HostMessage::Finish);
        assert!(HostMessage::decode(19, br#"{"id":2,"code":0}"#).is_err());
        assert!(GuestMessage::decode(17, b"{}").is_err());
        assert!(GuestMessage::decode(19, br#"{"id":2}"#).is_err());
    }

    #[test]
    fn init_failed_truncates_on_a_char_boundary() {
        let long = "é".repeat(MAX_MESSAGE_BYTES);
        let f = InitFailed::new(2, None, &long);
        assert!(f.message.len() <= MAX_MESSAGE_BYTES && f.message.len() >= MAX_MESSAGE_BYTES - 1);
        assert!(GuestMessage::InitFailed(f).validate().is_ok());
    }
}
