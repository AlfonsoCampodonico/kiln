//! The host side of a pod's shares: directories (CSI volumes, `subPath`s) and files (image
//! layers) of the host, served to the guest as FUSE over a vsock connection. The guest
//! mounts them with its own FUSE driver; this crate is the filesystem behind it.
//!
//! The guest is hostile. What it can reach is what a share was given: names are single
//! components opened with `O_NOFOLLOW` from directories already in the share, only regular
//! files are ever opened, and the server ([`server::main`]) runs in an empty mount
//! namespace without the capabilities that would let it do more.
#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]

mod abi;
mod fs;
mod serve;
pub mod server;

pub use fs::{Options, Share};
pub use serve::serve;
