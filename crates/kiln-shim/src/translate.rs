//! The OCI spec in kiln terms (design §7.1): the guest's process and what it may do, its
//! hostname, and its limits. CRI has already merged the image's entrypoint and cmd with the pod's
//! `command` and `args` into `process.args`, so the argv goes to the guest whole.

use kiln_proto::{CpuQuota, Limits, Privileges, Process};

use crate::error::{Error, Result};
use crate::oci::Spec;

/// The guest's main process: the whole argv as the entrypoint, the spec's environment,
/// directory and numeric ids, and what it may do.
pub fn guest_process(spec: &Spec) -> Result<(Process, Privileges)> {
    let p = spec
        .process
        .as_ref()
        .ok_or_else(|| Error::invalid("the spec has no process"))?;
    Ok((process(p, "the spec's process")?, privileges(p)))
}

/// An exec's process (`ExecProcessRequest.spec`, an OCI `Process` as JSON), and whether
/// it has a terminal: translated as the main process is.
pub fn exec_process(json: &[u8]) -> Result<(Process, Privileges, bool)> {
    let p: crate::oci::Process =
        serde_json::from_slice(json).map_err(|e| Error::invalid(format!("the exec's process: {e}")))?;
    Ok((process(&p, "the exec's process")?, privileges(&p), p.terminal))
}

fn process(p: &crate::oci::Process, what: &str) -> Result<Process> {
    if p.args.first().is_none_or(|a| a.is_empty()) {
        return Err(Error::invalid(format!("{what} has no command (process.args is empty)")));
    }
    let process = Process {
        entrypoint: p.args.clone(),
        cmd: Vec::new(),
        env: p.env.clone(),
        working_dir: (!p.cwd.is_empty()).then(|| p.cwd.clone()),
        user: Some(format!("{}:{}", p.user.uid, p.user.gid)),
    };
    process
        .validate("the process")
        .map_err(|e| Error::invalid(e.to_string()))?;
    Ok(process)
}

/// kiln-proto's hostname rule: 1-64 of letters, digits, `-` and `.`, starting with a
/// letter or digit.
fn valid_hostname(h: &str) -> bool {
    (1..=64).contains(&h.len())
        && h.as_bytes()[0].is_ascii_alphanumeric()
        && h.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
}

/// The spec's hostname, else the pod's (CRI sets it on the sandbox only, as runc's
/// containers share its UTS namespace), when kiln-proto accepts it; else
/// `kiln-<the first 12 characters of the task id>`.
pub fn hostname(spec: &Spec, pod: Option<&str>, task_id: &str) -> String {
    match spec.hostname.as_deref().filter(|h| !h.is_empty()).or(pod) {
        Some(h) if valid_hostname(h) => h.to_string(),
        _ => {
            let short: String = task_id.chars().filter(char::is_ascii_alphanumeric).take(12).collect();
            if short.is_empty() {
                "kiln".into()
            } else {
                format!("kiln-{short}")
            }
        }
    }
}

/// The capabilities by number (`linux/capability.h`).
const CAPABILITIES: [&str; 41] = [
    "CHOWN",
    "DAC_OVERRIDE",
    "DAC_READ_SEARCH",
    "FOWNER",
    "FSETID",
    "KILL",
    "SETGID",
    "SETUID",
    "SETPCAP",
    "LINUX_IMMUTABLE",
    "NET_BIND_SERVICE",
    "NET_BROADCAST",
    "NET_ADMIN",
    "NET_RAW",
    "IPC_LOCK",
    "IPC_OWNER",
    "SYS_MODULE",
    "SYS_RAWIO",
    "SYS_CHROOT",
    "SYS_PTRACE",
    "SYS_PACCT",
    "SYS_ADMIN",
    "SYS_BOOT",
    "SYS_NICE",
    "SYS_RESOURCE",
    "SYS_TIME",
    "SYS_TTY_CONFIG",
    "MKNOD",
    "LEASE",
    "AUDIT_WRITE",
    "AUDIT_CONTROL",
    "SETFCAP",
    "MAC_OVERRIDE",
    "MAC_ADMIN",
    "SYSLOG",
    "WAKE_ALARM",
    "BLOCK_SUSPEND",
    "AUDIT_READ",
    "PERFMON",
    "BPF",
    "CHECKPOINT_RESTORE",
];

/// What the process may do. A name the shim does not know grants nothing.
fn privileges(p: &crate::oci::Process) -> Privileges {
    let names = p.capabilities.iter().flat_map(|c| &c.bounding);
    Privileges {
        capabilities: names
            .filter_map(|n| CAPABILITIES.iter().position(|c| n.strip_prefix("CAP_") == Some(c)))
            .fold(0, |a, bit| a | 1 << bit),
        no_new_privileges: p.no_new_privileges,
        groups: p.user.additional_gids.clone(),
    }
}

/// `base` with the limits `r` names: an update leaves the others as they are.
pub fn limits(r: &crate::oci::Resources, base: Limits) -> Limits {
    let positive = |n: i64| u64::try_from(n).ok().filter(|n| *n > 0);
    let mut out = base;
    if let Some(n) = r.memory.as_ref().and_then(|m| m.limit) {
        out.memory_bytes = positive(n);
    }
    if let Some(c) = &r.cpu {
        if let Some(quota) = c.quota {
            out.cpu_quota = positive(quota).map(|quota_us| CpuQuota {
                quota_us,
                period_us: c.period.filter(|p| *p > 0).unwrap_or(100_000),
            });
        }
        if let Some(shares) = c.shares.filter(|s| *s > 0) {
            // cgroup v1's 2 to 262144 as v2's 1 to 10000, as runc maps them.
            out.cpu_weight = Some((1 + (shares.clamp(2, 262_144) - 2) * 9_999 / 262_142) as u32);
        }
    }
    if let Some(n) = r.pids.as_ref().and_then(|p| p.limit) {
        out.pids = positive(n);
    }
    if let Some(v) = r.unified.get("memory.oom.group") {
        out.oom_group = v == "1";
    }
    out
}

/// The limits of the spec's container.
pub fn spec_limits(spec: &Spec) -> Limits {
    let r = spec.linux.as_ref().and_then(|l| l.resources.as_ref());
    r.map_or_else(Limits::default, |r| limits(r, Limits::default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(json: &str) -> Spec {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn exec_processes_translate_like_the_main_one() {
        let json = br#"{"terminal":true,"user":{"uid":1000,"gid":1000},"args":["sh","-c","id"],
            "env":["PATH=/bin"],"cwd":"/srv"}"#;
        let (p, _, tty) = exec_process(json).unwrap();
        assert!(tty);
        assert_eq!(p.entrypoint, ["sh", "-c", "id"]);
        assert_eq!(
            (p.user.as_deref(), p.working_dir.as_deref()),
            (Some("1000:1000"), Some("/srv"))
        );
        assert!(exec_process(br#"{"args":[]}"#).is_err());
        assert!(exec_process(br#"{"args":["a\u0000b"]}"#).is_err());
        assert!(exec_process(b"nope").is_err());
    }

    #[test]
    fn process() {
        let s = spec(
            r#"{"process":{"args":["sh","-c","echo hi"],"env":["PATH=/bin","A=1"],"cwd":"/w","user":{"uid":1000,"gid":1000}}}"#,
        );
        let (p, _) = guest_process(&s).unwrap();
        assert_eq!(p.entrypoint, ["sh", "-c", "echo hi"]);
        assert!(p.cmd.is_empty());
        assert_eq!(p.env, ["PATH=/bin", "A=1"]);
        assert_eq!(p.working_dir.as_deref(), Some("/w"));
        assert_eq!(p.user.as_deref(), Some("1000:1000"));
        let (root, _) = guest_process(&spec(r#"{"process":{"args":["id"]}}"#)).unwrap();
        assert_eq!(root.user.as_deref(), Some("0:0"));
        assert_eq!(root.working_dir, None);
        for bad in [r#"{"process":{"args":[]}}"#, r#"{"process":{"args":[""]}}"#] {
            let err = guest_process(&spec(bad)).unwrap_err().to_string();
            assert!(err.contains("no command"), "{err}");
        }
        assert!(guest_process(&spec("{}")).is_err());
    }

    #[test]
    fn hostname_is_kept_or_replaced() {
        let id = "4f0d2c1e9a8b7c6d5e4f";
        assert_eq!(hostname(&spec(r#"{"hostname":"web-0"}"#), None, id), "web-0");
        assert_eq!(hostname(&spec(r#"{"hostname":"web-0"}"#), Some("pod"), id), "web-0");
        assert_eq!(hostname(&spec("{}"), Some("pod"), id), "pod");
        assert_eq!(hostname(&spec(r#"{"hostname":""}"#), Some("pod"), id), "pod");
        for bad in [
            format!(r#"{{"hostname":"{}"}}"#, "a".repeat(70)),
            r#"{"hostname":"under_score"}"#.into(),
            "{}".into(),
        ] {
            assert_eq!(hostname(&spec(&bad), None, id), "kiln-4f0d2c1e9a8b", "{bad}");
        }
    }

    #[test]
    fn privileges_from_the_process() {
        let json = r#"{"process":{"args":["id"],"user":{"uid":1,"gid":2,"additionalGids":[2,3000]},"noNewPrivileges":true,
            "capabilities":{"bounding":["CAP_CHOWN","CAP_NET_BIND_SERVICE","CAP_CHECKPOINT_RESTORE","CAP_NEWER"]}}}"#;
        let (_, p) = guest_process(&spec(json)).unwrap();
        assert_eq!(p.capabilities, 1 | 1 << 10 | 1 << 40);
        assert_eq!((p.no_new_privileges, p.groups), (true, vec![2, 3000]));
        assert_eq!(CAPABILITIES[21], "SYS_ADMIN");
        assert_eq!(1 << 21, kiln_proto::CAP_SYS_ADMIN);
        let (_, p) = guest_process(&spec(r#"{"process":{"args":["id"]}}"#)).unwrap();
        assert_eq!((p.capabilities, p.no_new_privileges), (0, false));
    }

    #[test]
    fn limits_from_the_spec_and_updates() {
        let l = spec_limits(&spec(
            r#"{"linux":{"resources":{"cpu":{"quota":150000,"period":100000,"shares":1024},"memory":{"limit":536870912},
                "pids":{"limit":100},"unified":{"memory.oom.group":"1"}}}}"#,
        ));
        assert_eq!(l.memory_bytes, Some(512 << 20));
        assert_eq!(l.cpu_quota.map(|q| (q.quota_us, q.period_us)), Some((150_000, 100_000)));
        assert_eq!((l.cpu_weight, l.pids, l.oom_group), (Some(39), Some(100), true));
        assert_eq!(spec_limits(&spec("{}")), Limits::default());
        // An update changes what it names; -1 takes a limit away.
        let update = |json: &str| limits(&serde_json::from_str(json).unwrap(), l);
        let u = update(r#"{"memory":{"limit":1048576},"cpu":{"shares":2}}"#);
        assert_eq!((u.memory_bytes, u.cpu_weight), (Some(1 << 20), Some(1)));
        assert_eq!((u.cpu_quota, u.pids, u.oom_group), (l.cpu_quota, l.pids, true));
        let u = update(r#"{"memory":{"limit":-1},"cpu":{"quota":-1,"period":100000}}"#);
        assert_eq!((u.memory_bytes, u.cpu_quota), (None, None));
    }
}
