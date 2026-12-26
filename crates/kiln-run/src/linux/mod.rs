//! The Linux runtime: vmkit, the session, the terminal and signals.

mod build;
mod console;
pub mod control;
mod restore;
mod run;
mod session;
mod signals;
pub mod tty;

pub use build::{BuildVm, END_TIMEOUT, WarmVm, max_devices};
pub use console::ConsoleRelay;
pub use restore::RestoreOptions;
pub use run::{CMDLINE, Report, Run, RunHandle, backend, exit_method, net_spec, vm_spec, vmm_identity};
pub use session::{EXIT_KILLED, Handle, Outcome, Session, SessionOptions, Snapshot, Streams, listen_on};
pub use signals::{Forwarder, SignalTarget, install_signals};
pub use vmkit::lazy::ChunkSource;
