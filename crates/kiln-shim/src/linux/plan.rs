//! What a VM worker is told, as the first line of its channel (design §7.4).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::netconf::PodNet;
use crate::passwd::Account;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerPlan {
    pub account: Account,
    pub kernel: PathBuf,
    /// The static kiln-init binary.
    pub init: PathBuf,
    /// `firecracker` or `cloud-hypervisor`.
    pub vmm: String,
    /// The vCPUs online at boot, of `max_cpus`.
    pub cpus: u8,
    pub max_cpus: u8,
    pub memory_mib: u32,
    /// What can be plugged in on top.
    pub hotplug_mib: u32,
    pub boot_timeout_secs: u64,
    /// The first container's erofs layer files, lowest first (bind-mounted into
    /// `vm_dir/layers`), as disks.
    pub layers: Vec<PathBuf>,
    pub hostname: String,
    /// The pod netns the worker joins, and its attachment (the guest's NIC).
    pub netns: Option<PathBuf>,
    pub pod: Option<PodNet>,
    pub network: Option<kiln_proto::Network>,
    pub cgroup: Option<PathBuf>,
    /// The worker's own directory (the kiln user's): layer mount points, the init
    /// layer and the VMM's run directory.
    pub vm_dir: PathBuf,
    /// The pod's disk (the kiln user's, on the store's filesystem), for its containers'
    /// writable layers and `emptyDir`s. It outlives the VM: the pod's next one, if this
    /// one crashes, finds the `emptyDir`s on it.
    pub scratch: PathBuf,
    pub scratch_bytes: u64,
}
