//! The control protocol between `kiln-init` and the host (spec §9.5, threat T9).
//!
//! The guest connects to the host (CID [`HOST_CID`]) over vsock. Port
//! [`port::CONTROL`] carries frames: a `u32` little-endian length, then a `u8`
//! message type, then a JSON object. The length counts the type byte and the
//! payload and is at most [`MAX_FRAME`]. Every message is validated when it is
//! encoded and when it is decoded; an unknown type, an oversize frame, a payload
//! that is not exactly one JSON object of the expected shape (unknown fields
//! included), or a value out of range is an error, and either side ends the VM.
//! The other ports carry raw stdio bytes, where EOF is a half-close.
#![forbid(unsafe_code)]

mod build;
mod config;
mod error;
mod exec;
mod exit;
mod frame;
mod message;
mod pod;
pub mod sanitize;
pub mod signal;
mod volume;

pub use build::{
    BuildDisk, Command, DIFF_ALIGN, DiskKind, MAX_BUILD_LOWERS, MAX_STEP_MOUNTS, MAX_STEP_SECRETS, Mode, RunStep,
    Secret, StepExited, StepMount, StepSealed, base64, check_target,
};
pub use config::{
    Config, ExitMethod, Ipv6Network, MAX_LAYERS, MAX_SERVICE_NAME, MAX_SERVICES, MAX_SOCKET_PATH, MIN_SCRATCH_BYTES,
    Network, Process, Ready, Scratch, Service, valid_service_name, validate_services,
};
pub use error::{ProtoError, Result};
pub use exec::{
    EXEC_HEADER, ExecContainer, ExecExited, ExecFailed, ExecSignal, ExecStart, ExecStarted, ExecStream, ExecWindowSize,
    MAX_EXECS,
};
pub use exit::{EXIT_CANNOT_INVOKE, EXIT_INFRA, EXIT_NOT_FOUND};
pub use frame::{read_message, write_message};
pub use message::{
    ENTROPY_BYTES, Exited, GuestMessage, Hello, HostMessage, InitFailed, MAX_MESSAGE_BYTES, Message, Reconnect, Resume,
    STAGES, Shutdown, Signal, Stage, WindowSize, stage_name,
};
pub use pod::{
    CAP_SYS_ADMIN, ContainerStart, ContainerUpdate, ContainerUpdated, CpuQuota, Layers, Limits, MAX_POD_PROCESSES,
    Privileges, SHARE_HEADER, Stats, StatsRequest, Usage,
};
pub use volume::{
    DEV_VOLUMES, FileEntry, FileUpdate, MAX_VOLUME_BYTES, MAX_VOLUME_FILES, MAX_VOLUMES, Volume, VolumeFile,
    VolumeKind, check_generation, check_relative_path, file_updates,
};

/// The highest protocol version this crate implements: what a guest announces in
/// [`Hello`], and the highest a host accepts (spec §9.8). Version 2 adds
/// `Config.services`, `Config.readyTimeoutMs` and `Exited.service`; version 3
/// adds build mode (`Config.mode`, `Config.disks`, `RunStep`, `Finish`,
/// `StepExited`, `StepSealed`); version 4 adds snapshots of a running guest (`Suspend`,
/// `Suspended`, `Reconnect`, `Resume`); version 5 adds pod mode (`Mode::Pod`, the
/// container and stats messages, shares, and what they add to volumes and execs).
pub const PROTOCOL_VERSION: u32 = 5;
/// The first version whose guest answers `Suspend`.
pub const SUSPEND_VERSION: u32 = 4;
/// The first version whose guest runs pods.
pub const POD_VERSION: u32 = 5;
/// The host's vsock CID; the guest connects to it.
pub const HOST_CID: u32 = 2;
/// The guest's vsock CID (spec §9.1).
pub const GUEST_CID: u32 = 3;
/// The largest frame: the type byte and payload, without the length field.
pub const MAX_FRAME: u32 = 64 * 1024;

/// vsock ports, all guest-initiated (spec §9.5).
pub mod port {
    /// Framed control messages, both directions.
    pub const CONTROL: u32 = 1024;
    /// The main process's stdin (host to guest); only connected when `interactive`.
    pub const STDIN: u32 = 1025;
    /// The main process's stdout (guest to host).
    pub const STDOUT: u32 = 1026;
    /// The main process's stderr (guest to host).
    pub const STDERR: u32 = 1027;
    /// The terminal in `tty` mode, both directions; replaces the three stdio ports.
    pub const TTY: u32 = 1028;
    /// Exec stdio: one connection per stream, each opened by a [`crate::ExecStream`] header.
    pub const EXEC: u32 = 1029;
    /// Pod mode: host files over FUSE, one connection per share, opened by its id
    /// ([`crate::SHARE_HEADER`]).
    pub const SHARE: u32 = 1030;
}
