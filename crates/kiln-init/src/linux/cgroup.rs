//! A pod's containers each get a cgroup (v2) named by their id under the root one:
//! limits, usage, and killing everything in it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use kiln_proto::{Limits, Usage};
use rustix::fs::{Mode, OFlags};
use rustix::mount::{MountFlags, mount};

use crate::error::{Context, Failure, Result};

pub const ROOT: &str = "/sys/fs/cgroup";

/// Mounts the hierarchy and enables what the containers use.
pub fn init() -> Result<()> {
    mount(
        "cgroup2",
        ROOT,
        "cgroup2",
        MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
        None,
    )
    .context("mount the cgroup hierarchy")?;
    for c in ["cpu", "memory", "pids", "io"] {
        // A limit that needs a missing one fails where it is set.
        if let Err(e) = std::fs::write(format!("{ROOT}/cgroup.subtree_control"), format!("+{c}")) {
            eprintln!("kiln-init: enable the {c} controller: {e}");
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct Cgroup(PathBuf);

impl Cgroup {
    pub fn create(id: u32) -> Result<Cgroup> {
        let dir = Path::new(ROOT).join(format!("c{id}"));
        std::fs::create_dir(&dir).context(format!("create the cgroup of container {id}"))?;
        Ok(Cgroup(dir))
    }

    /// `cgroup.procs`, for a child to join by writing `0`.
    pub fn procs(&self) -> Result<std::os::fd::OwnedFd> {
        rustix::fs::open(
            self.0.join("cgroup.procs"),
            OFlags::WRONLY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .context("open the container's cgroup")
    }

    fn set(&self, file: &str, value: &str) -> Result<()> {
        std::fs::write(self.0.join(file), value).context(format!("set {file} to {value}"))
    }

    /// Applies `limits`; `previous` (a running container's) are what is there now.
    pub fn limit(&self, limits: &Limits, previous: Option<&Limits>) -> Result<()> {
        let old = previous.copied().unwrap_or_default();
        let max = |v: Option<u64>| v.map_or("max".into(), |n| n.to_string());
        if limits.memory_bytes != old.memory_bytes {
            if let (Some(_), Some(new)) = (previous, limits.memory_bytes) {
                // The kernel would kill to reach it: refuse instead, as runc does when asked.
                let used = self.number("memory.current").unwrap_or(0);
                let cache = stat(&self.read("memory.stat"), "inactive_file");
                if used.saturating_sub(cache) >= new {
                    return Err(Failure::msg(format!(
                        "the container uses {used} bytes, more than the new memory limit of {new}"
                    )));
                }
            }
            self.set("memory.max", &max(limits.memory_bytes))?;
        }
        if limits.oom_group != old.oom_group {
            self.set("memory.oom.group", if limits.oom_group { "1" } else { "0" })?;
        }
        if limits.cpu_quota != old.cpu_quota {
            let quota = limits
                .cpu_quota
                .map_or("max 100000".into(), |q| format!("{} {}", q.quota_us, q.period_us));
            self.set("cpu.max", &quota)?;
        }
        if limits.cpu_weight != old.cpu_weight {
            self.set("cpu.weight", &limits.cpu_weight.unwrap_or(100).to_string())?;
        }
        if limits.pids != old.pids {
            self.set("pids.max", &max(limits.pids))?;
        }
        Ok(())
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.0.join(file)).unwrap_or_default()
    }

    fn number(&self, file: &str) -> Option<u64> {
        self.read(file).trim().parse().ok()
    }

    pub fn usage(&self) -> Usage {
        let (cpu, mem, events) = (
            self.read("cpu.stat"),
            self.read("memory.stat"),
            self.read("memory.events"),
        );
        let (c, m, e) = (|k| stat(&cpu, k), |k| stat(&mem, k), |k| stat(&events, k));
        Usage {
            cpu_usage_us: c("usage_usec"),
            cpu_user_us: c("user_usec"),
            cpu_system_us: c("system_usec"),
            cpu_periods: c("nr_periods"),
            cpu_throttled: c("nr_throttled"),
            cpu_throttled_us: c("throttled_usec"),
            memory_bytes: self.number("memory.current").unwrap_or(0),
            memory_limit_bytes: self.number("memory.max").unwrap_or(u64::MAX),
            memory_anon: m("anon"),
            memory_file: m("file"),
            memory_active_anon: m("active_anon"),
            memory_inactive_anon: m("inactive_anon"),
            memory_active_file: m("active_file"),
            memory_inactive_file: m("inactive_file"),
            memory_slab: m("slab"),
            memory_kernel_stack: m("kernel_stack"),
            page_faults: m("pgfault"),
            major_page_faults: m("pgmajfault"),
            oom_events: e("oom"),
            oom_kills: e("oom_kill"),
            pids: self.number("pids.current").unwrap_or(0),
            pids_limit: self.number("pids.max").unwrap_or(u64::MAX),
        }
    }

    /// Whether the kernel has killed in it for want of memory.
    pub fn oom_killed(&self) -> bool {
        stat(&self.read("memory.events"), "oom_kill") > 0
    }

    pub fn kill(&self) {
        let _ = std::fs::write(self.0.join("cgroup.kill"), "1");
    }

    /// Kills what is in it until nothing is, then removes it.
    pub fn end(&self) {
        let mut wait = Duration::from_millis(1);
        while stat(&self.read("cgroup.events"), "populated") != 0 {
            self.kill();
            std::thread::sleep(wait);
            wait = (wait * 2).min(Duration::from_millis(100));
        }
    }

    pub fn remove(&self) {
        // A container may have made cgroups of its own in it.
        fn below(dir: &Path) {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    below(&e.path());
                }
            }
            if let Err(e) = std::fs::remove_dir(dir) {
                eprintln!("kiln-init: remove {}: {e}", dir.display());
            }
        }
        below(&self.0);
    }
}

/// The value of `key` in a flat-keyed file.
fn stat(text: &str, key: &str) -> u64 {
    text.lines()
        .filter_map(|l| l.split_once(' '))
        .find(|(k, _)| *k == key)
        .and_then(|(_, v)| v.trim().parse().ok())
        .unwrap_or(0)
}

/// Brings vCPUs online until `count` are. The host boots a pod's VM with all it may ever
/// use and `maxcpus=`, so more need no hotplug.
pub fn online_cpus(count: u32) -> Result<()> {
    for n in 1..count {
        let path = format!("/sys/devices/system/cpu/cpu{n}/online");
        match std::fs::read_to_string(&path) {
            Ok(s) if s.trim() == "1" => {}
            Ok(_) => std::fs::write(&path, "1").context(format!("bring vCPU {n} online"))?,
            Err(e) => return Err(Failure::os(format!("vCPU {n} of the {count} asked for"), &e)),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_keyed_files_are_read_by_whole_keys() {
        let text = "anon 10\nanon_thp 20\nfile 30\n";
        assert_eq!((stat(text, "anon"), stat(text, "file"), stat(text, "x")), (10, 30, 0));
        assert_eq!(stat("low 0\noom 2\noom_kill 1\n", "oom_kill"), 1);
    }
}
