//! What `kiln restore` was asked to do (agent sandbox design §6.3).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use vmkit::lazy::ChunkSource;

use crate::error::Result;
use crate::options::NetOptions;

/// Options of [`super::Run::restore`].
pub struct RestoreOptions {
    /// The bundle directory; not needed any more once the run has started.
    pub bundle: PathBuf,
    /// Serves the files the directory lacks (a lazily pulled snapshot).
    pub chunks: Option<Arc<dyn ChunkSource>>,
    /// As [`crate::RunOptions::name`].
    pub name: Option<String>,
    /// The restored run's network policy and published ports: the snapshot's guest must have
    /// a network. `None` is the default policy, never the snapshot's.
    pub net: Option<NetOptions>,
    /// From resuming the VM to the guest answering.
    pub boot_timeout: Duration,
}

impl RestoreOptions {
    pub fn new(bundle: impl Into<PathBuf>) -> Self {
        Self {
            bundle: bundle.into(),
            chunks: None,
            name: None,
            net: None,
            boot_timeout: crate::options::DEFAULT_BOOT_TIMEOUT,
        }
    }

    pub(super) fn check(&self) -> Result<()> {
        if let Some(name) = &self.name {
            crate::runs::check_name(name)?;
        }
        if let Some(net) = &self.net {
            net.check()?;
        }
        Ok(())
    }
}
