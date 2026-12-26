//! How big a pod's VM is: at boot, room for its containers' limits, and when they change
//! or a container starts, more or less memory plugged in and vCPUs brought online. A
//! container's own limit is its cgroup's in the guest; the VM only has to hold them all.

use kiln_proto::Limits;

use crate::settings::Settings;

/// What the guest's kernel and kiln-init take, on top of the containers' limits.
const GUEST_MIB: u32 = 64;
/// The smallest guest kiln boots.
const MIN_MIB: u32 = 128;
/// Memory is plugged in units of this (a memory block on most hosts).
const BLOCK_MIB: u32 = 128;
/// Without `max_memory_mib`, a VM grows to this many times its size at boot, or to
/// `MIN_MAX_MIB` when that is more.
const GROWTH: u32 = 4;
const MIN_MAX_MIB: u32 = 4096;

/// What a pod's containers need of its VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Needs {
    pub cpus: u8,
    pub memory_mib: u32,
}

/// The needs of the containers with these limits: their sum, and the settings' defaults
/// once for all that have none.
pub fn needs<'a>(limits: impl IntoIterator<Item = &'a Limits>, s: &Settings) -> Needs {
    let (mut bytes, mut unlimited_memory) = (0u64, false);
    let (mut micros, mut unlimited_cpu) = (0u64, false);
    for l in limits {
        match l.memory_bytes {
            Some(n) => bytes = bytes.saturating_add(n),
            None => unlimited_memory = true,
        }
        match l.cpu_quota {
            // Thousandths of a CPU.
            Some(q) => micros = micros.saturating_add(q.quota_us.saturating_mul(1000).div_ceil(q.period_us.max(1))),
            None => unlimited_cpu = true,
        }
    }
    let default = |on: bool, n: u32| if on { n } else { 0 };
    let mib = u32::try_from(bytes.div_ceil(1 << 20)).unwrap_or(u32::MAX);
    let cpus = u32::try_from(micros.div_ceil(1000))
        .unwrap_or(u32::MAX)
        .saturating_add(default(unlimited_cpu, s.default_cpus.into()));
    Needs {
        cpus: cpus.clamp(1, s.max_cpus.max(1).into()) as u8,
        memory_mib: mib
            .saturating_add(default(unlimited_memory, s.default_memory_mib))
            .saturating_add(GUEST_MIB)
            .max(MIN_MIB),
    }
}

/// A VM as it boots, and what it can grow to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Shape {
    /// The vCPUs online at boot, of `max_cpus`.
    pub cpus: u8,
    pub max_cpus: u8,
    pub memory_mib: u32,
    pub hotplug_mib: u32,
}

impl Shape {
    /// The VM for a pod whose first container has `needs`; `pod_bytes` is what the pod's
    /// memory limits come to, when CRI said.
    pub fn new(needs: Needs, pod_bytes: Option<u64>, s: &Settings, host_cpus: usize, host_mib: u32) -> Self {
        let pod = pod_bytes.map_or(0, |b| u32::try_from(b.div_ceil(1 << 20)).unwrap_or(u32::MAX));
        let memory_mib = needs.memory_mib.max(pod.saturating_add(GUEST_MIB));
        let max = s
            .max_memory_mib
            .unwrap_or(memory_mib.saturating_mul(GROWTH).max(MIN_MAX_MIB))
            .min(host_mib);
        let host_cpus = u8::try_from(host_cpus).unwrap_or(u8::MAX);
        Shape {
            cpus: needs.cpus,
            max_cpus: s.max_cpus.min(host_cpus).max(needs.cpus),
            memory_mib,
            hotplug_mib: max.saturating_sub(memory_mib) / BLOCK_MIB * BLOCK_MIB,
        }
    }

    /// The memory to have plugged in for `needs`, or the most the VM can hold when that is
    /// less than they are.
    pub fn plugged(&self, needs: Needs) -> Result<u32, u32> {
        let more = needs
            .memory_mib
            .saturating_sub(self.memory_mib)
            .div_ceil(BLOCK_MIB)
            .saturating_mul(BLOCK_MIB);
        if more > self.hotplug_mib {
            return Err((self.memory_mib + self.hotplug_mib).saturating_sub(GUEST_MIB));
        }
        Ok(more)
    }
}

#[cfg(test)]
mod tests {
    use kiln_proto::CpuQuota;

    use super::*;

    fn settings(extra: &str) -> Settings {
        Settings::parse(&format!(
            "user = \"kiln\"\nstore = \"/s\"\nkernel = \"/k\"\ninit = \"/i\"\n{extra}"
        ))
        .unwrap()
    }

    fn limits(mib: Option<u64>, milli: Option<u64>) -> Limits {
        Limits {
            memory_bytes: mib.map(|m| m << 20),
            cpu_quota: milli.map(|m| CpuQuota {
                quota_us: m * 100,
                period_us: 100_000,
            }),
            ..Limits::default()
        }
    }

    #[test]
    fn needs_are_the_sum_and_one_default() {
        let s = settings("");
        let n = |l: &[Limits]| needs(l, &s);
        assert_eq!(
            n(&[]),
            Needs {
                cpus: 1,
                memory_mib: 128
            }
        );
        assert_eq!(
            n(&[limits(Some(256), Some(1500)), limits(Some(100), Some(700))]),
            Needs {
                cpus: 3,
                memory_mib: 420
            }
        );
        assert_eq!(
            n(&[limits(Some(256), Some(500)), limits(None, None), limits(None, None)]),
            Needs {
                cpus: 2,
                memory_mib: 256 + 1024 + 64
            }
        );
        assert_eq!(n(&[limits(Some(1), Some(64_000))]).cpus, 8, "max_cpus");
    }

    #[test]
    fn a_vm_boots_for_the_pod_and_has_room_to_grow() {
        let s = settings("");
        let first = needs(&[limits(Some(128), Some(1000))], &s);
        let v = Shape::new(first, Some(512 << 20), &s, 4, 64 << 10);
        assert_eq!((v.cpus, v.max_cpus, v.memory_mib), (1, 4, 576));
        assert_eq!(v.hotplug_mib, 3456, "to 4 GiB, in whole blocks");
        // Already there; one block; too much, which says what fits.
        assert_eq!(v.plugged(first), Ok(0));
        assert_eq!(
            v.plugged(Needs {
                cpus: 1,
                memory_mib: 577
            }),
            Ok(128)
        );
        assert_eq!(
            v.plugged(Needs {
                cpus: 1,
                memory_mib: 5000
            }),
            Err(576 + 3456 - 64)
        );
        // The node's memory and the setting are bounds; a VM at its bound has no more.
        assert_eq!(Shape::new(first, None, &s, 1, 1024).hotplug_mib, 768);
        let s = settings("max_memory_mib = 1024\ndefault_memory_mib = 1024\n");
        let v = Shape::new(needs(&[limits(None, None)], &s), None, &s, 1, 64 << 10);
        assert_eq!((v.memory_mib, v.hotplug_mib), (1088, 0));
    }
}
