//! Pod mode (protocol version 4): one VM runs all of a pod's containers. `Config` carries
//! what they share (hostname, network, scratch disk); each container is a
//! [`ContainerStart`], and its stdio, signals and exit are an exec's
//! ([`crate::ExecSignal`], [`crate::ExecExited`], [`crate::port::EXEC`]) under the same id.
//! Host files (image layers, volumes) come over [`crate::port::SHARE`]: one connection
//! per share, opened by its id, that then carries FUSE messages.

use serde::{Deserialize, Serialize};

use crate::config::{MAX_LAYERS, Process};
use crate::error::{ProtoError, Result};
use crate::exec::check_id;
use crate::message::WindowSize;
use crate::volume::{MAX_VOLUMES, Volume};

/// The most containers and execs a pod's VM runs at once.
pub const MAX_POD_PROCESSES: usize = 256;
/// The bytes that open a connection on [`crate::port::SHARE`]: the share's id (u32 LE).
pub const SHARE_HEADER: usize = 4;
/// The most supplementary groups a process is given.
const MAX_GROUPS: usize = 1024;

/// `CAP_SYS_ADMIN`'s bit: with it a container is privileged, and its `/proc`, `/sys` and
/// `/dev` are not hardened.
pub const CAP_SYS_ADMIN: u64 = 1 << 21;

/// What a process may do in the guest; by default nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Privileges {
    /// The capability bounding set, a bit per capability number.
    pub capabilities: u64,
    /// `no_new_privs` (`allowPrivilegeEscalation: false`).
    #[serde(default)]
    pub no_new_privileges: bool,
    /// Supplementary groups, besides those the image gives the user.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<u32>,
}

/// Where a container's image layers are, lowest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
pub enum Layers {
    /// The VM's own layer disks (`Config.layers`), all of them.
    Disks {},
    /// The files `0`, `1`, … `count - 1` of a share.
    Share { share: u32, count: u32 },
}

/// A container's cgroup limits; `None` is no limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Limits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
    /// CPU time per period, in microseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_quota: Option<CpuQuota>,
    /// `cpu.weight`, 1 to 10000.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_weight: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pids: Option<u64>,
    /// An OOM kill takes the whole container (`memory.oom.group`).
    #[serde(default)]
    pub oom_group: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CpuQuota {
    pub quota_us: u64,
    pub period_us: u64,
}

/// Start a container. The host answers for the ids: `id` is unique among the VM's
/// containers and execs. `ExecStarted` or `ExecFailed` answers it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContainerStart {
    pub id: u32,
    pub process: Process,
    pub privileges: Privileges,
    pub layers: Layers,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<Volume>,
    /// The id of `volumes[0]` in `FileUpdate`s; the next volume's is one more. The files
    /// volumes' first generations come before this message.
    #[serde(default)]
    pub first_volume: u32,
    pub limits: Limits,
    /// vCPUs to have online, as in [`ContainerUpdate`].
    pub cpus: u32,
    /// Share the pod's PID namespace (`shareProcessNamespace`) instead of a new one.
    #[serde(default)]
    pub pod_pids: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tty: Option<WindowSize>,
    #[serde(default)]
    pub stdin: bool,
}

/// Change a running container's limits, and bring vCPUs online (never offline: a lower
/// limit needs only its quota). Answered by [`ContainerUpdated`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContainerUpdate {
    pub id: u32,
    pub limits: Limits,
    pub cpus: u32,
}

/// The answer to [`ContainerUpdate`]: why it failed, if it did (untrusted text).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContainerUpdated {
    pub id: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Ask for a container's [`Stats`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatsRequest {
    pub id: u32,
}

/// A container's usage, from its cgroup; `usage` is absent when it is not running.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stats {
    pub id: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

/// cgroup v2's `cpu.stat`, `memory.*`, `pids.*` and `io.stat`. Guest-asserted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Usage {
    pub cpu_usage_us: u64,
    pub cpu_user_us: u64,
    pub cpu_system_us: u64,
    pub cpu_periods: u64,
    pub cpu_throttled: u64,
    pub cpu_throttled_us: u64,
    pub memory_bytes: u64,
    /// `u64::MAX` without a limit, as containerd reports it.
    pub memory_limit_bytes: u64,
    pub memory_anon: u64,
    pub memory_file: u64,
    pub memory_active_anon: u64,
    pub memory_inactive_anon: u64,
    pub memory_active_file: u64,
    pub memory_inactive_file: u64,
    pub memory_slab: u64,
    pub memory_kernel_stack: u64,
    pub page_faults: u64,
    pub major_page_faults: u64,
    pub oom_events: u64,
    pub oom_kills: u64,
    pub pids: u64,
    pub pids_limit: u64,
}

fn invalid(name: &'static str, reason: impl Into<String>) -> ProtoError {
    ProtoError::invalid(name, reason)
}

impl Privileges {
    pub(crate) fn validate(&self, name: &'static str) -> Result<()> {
        if self.groups.len() > MAX_GROUPS {
            return Err(invalid(
                name,
                format!("{} groups (at most {MAX_GROUPS})", self.groups.len()),
            ));
        }
        Ok(())
    }

    pub fn privileged(&self) -> bool {
        self.capabilities & CAP_SYS_ADMIN != 0
    }
}

impl Limits {
    fn validate(&self, name: &'static str) -> Result<()> {
        if self.memory_bytes == Some(0) || self.pids == Some(0) {
            return Err(invalid(name, "a limit of 0"));
        }
        if let Some(q) = self.cpu_quota
            && (!(1_000..=1_000_000).contains(&q.period_us) || q.quota_us < 1_000)
        {
            return Err(invalid(name, format!("a CPU quota of {}/{}", q.quota_us, q.period_us)));
        }
        if self.cpu_weight.is_some_and(|w| !(1..=10_000).contains(&w)) {
            return Err(invalid(name, format!("cpu weight {:?}", self.cpu_weight)));
        }
        Ok(())
    }
}

impl ContainerStart {
    pub fn validate(&self) -> Result<()> {
        const NAME: &str = "ContainerStart";
        check_id(NAME, self.id)?;
        self.process.validate(NAME)?;
        self.privileges.validate(NAME)?;
        self.limits.validate(NAME)?;
        if let Layers::Share { share, count } = self.layers {
            check_id(NAME, share)?;
            if !(1..=MAX_LAYERS).contains(&count) {
                return Err(invalid(NAME, format!("{count} layers (1 to {MAX_LAYERS})")));
            }
        }
        if self.volumes.len() > MAX_VOLUMES {
            return Err(invalid(
                NAME,
                format!("{} volumes (at most {MAX_VOLUMES})", self.volumes.len()),
            ));
        }
        if self.first_volume.checked_add(MAX_VOLUMES as u32).is_none() {
            return Err(invalid(NAME, "firstVolume"));
        }
        self.volumes.iter().try_for_each(Volume::validate)
    }
}

impl ContainerUpdate {
    pub fn validate(&self) -> Result<()> {
        check_id("ContainerUpdate", self.id)?;
        self.limits.validate("ContainerUpdate")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{GuestMessage, HostMessage, Message, VolumeKind};

    fn start() -> ContainerStart {
        ContainerStart {
            id: 3,
            process: Process {
                entrypoint: vec!["sh".into()],
                ..Process::default()
            },
            privileges: Privileges {
                capabilities: 0xa80425fb,
                no_new_privileges: true,
                groups: vec![2000],
            },
            layers: Layers::Share { share: 1, count: 2 },
            volumes: vec![Volume {
                path: "/data".into(),
                kind: VolumeKind::Share { share: 2, file: false },
                read_only: true,
            }],
            first_volume: 4,
            limits: Limits {
                memory_bytes: Some(64 << 20),
                cpu_quota: Some(CpuQuota {
                    quota_us: 50_000,
                    period_us: 100_000,
                }),
                cpu_weight: Some(20),
                pids: None,
                oom_group: true,
            },
            cpus: 1,
            pod_pids: false,
            tty: None,
            stdin: false,
        }
    }

    #[test]
    fn pod_messages_round_trip() {
        let limits = start().limits;
        for m in [
            HostMessage::ContainerStart(Box::new(start())),
            HostMessage::ContainerUpdate(ContainerUpdate { id: 3, limits, cpus: 2 }),
            HostMessage::StatsRequest(StatsRequest { id: 3 }),
        ] {
            assert_eq!(HostMessage::decode(m.message_type(), &m.payload()).unwrap(), m);
        }
        for m in [
            GuestMessage::ContainerUpdated(ContainerUpdated {
                id: 3,
                error: Some("no".into()),
            }),
            GuestMessage::Stats(Box::new(Stats { id: 3, usage: None })),
            GuestMessage::Stats(Box::new(Stats {
                id: 3,
                usage: Some(Usage {
                    memory_limit_bytes: u64::MAX,
                    ..Usage::default()
                }),
            })),
        ] {
            assert_eq!(GuestMessage::decode(m.message_type(), &m.payload()).unwrap(), m);
        }
    }

    #[test]
    fn bad_containers_are_refused() {
        type Break = fn(&mut ContainerStart);
        let cases: [Break; 7] = [
            |c| c.id = 0,
            |c| c.process.entrypoint.clear(),
            |c| c.layers = Layers::Share { share: 0, count: 1 },
            |c| c.layers = Layers::Share { share: 1, count: 129 },
            |c| c.limits.memory_bytes = Some(0),
            |c| c.limits.cpu_weight = Some(10_001),
            |c| c.first_volume = u32::MAX,
        ];
        assert!(start().validate().is_ok());
        for (n, change) in cases.iter().enumerate() {
            let mut c = start();
            change(&mut c);
            assert!(c.validate().is_err(), "case {n}");
        }
    }
}
