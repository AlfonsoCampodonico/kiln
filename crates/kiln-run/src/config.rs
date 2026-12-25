//! The guest's `Config` (spec §9.5), from the image's process and the run's
//! options, checked before anything boots: valid, and small enough for one
//! control frame (D-4). Also the device budget (spec §9.7).

use std::net::{Ipv4Addr, Ipv6Addr};

use kiln_image::types::{Process as ImageProcess, Service as ImageService};
use kiln_proto::{
    Config, ExitMethod, HostMessage, Ipv6Network, MAX_FRAME, Network, Process, ProtoError, Scratch, WindowSize,
};

use crate::error::{Error, Result};
use crate::options::RunOptions;

/// The guest's address on vmkit's tap network (spec §9.3; vmkit's `net::GUEST`,
/// which a Linux test compares).
pub const GUEST: Ipv4Addr = Ipv4Addr::new(172, 30, 0, 2);
/// The guest's gateway and DNS server (vmkit's `net::GATEWAY`).
pub const GATEWAY: Ipv4Addr = Ipv4Addr::new(172, 30, 0, 1);
/// vmkit's `net::PREFIX`.
pub const PREFIX: u8 = 30;
/// The guest's IPv6 address, NAT'd like its IPv4 one (vmkit's `net::GUEST6`).
pub const GUEST6: Ipv6Addr = Ipv6Addr::new(0xfd76, 0x6d6b, 0x6974, 0, 0, 0, 0, 2);
/// The guest's IPv6 gateway (vmkit's `net::GATEWAY6`); DNS stays on [`GATEWAY`].
pub const GATEWAY6: Ipv6Addr = Ipv6Addr::new(0xfd76, 0x6d6b, 0x6974, 0, 0, 0, 0, 1);
/// vmkit's `net::PREFIX6`.
pub const PREFIX6: u8 = 64;

/// The run-specific values `Config` needs besides the image and options.
#[derive(Debug, Clone)]
pub struct Runtime {
    pub hostname: String,
    pub layers: u32,
    pub scratch_bytes: u64,
    pub exit_method: ExitMethod,
    /// The terminal's size, for `-t`.
    pub window: Option<WindowSize>,
    /// kiln's own environment, for `--env KEY` without a value.
    pub host_env: Vec<(String, String)>,
    /// With `--net`: the VM network carries IPv6 (the host has it), so the guest gets an
    /// IPv6 address and route.
    pub ipv6: bool,
}

/// Builds and checks the guest's `Config`. Run-time `--env` values are added to
/// the main process's environment and to every service's.
pub fn build(image: &ImageProcess, services: &[ImageService], opts: &RunOptions, rt: &Runtime) -> Result<Config> {
    let mut overrides = Vec::new();
    for e in &opts.env {
        match e.split_once('=') {
            Some(_) => overrides.push(e.clone()),
            // As Docker: `--env KEY` passes kiln's value, and nothing when it is unset.
            None => {
                if let Some((_, v)) = rt.host_env.iter().find(|(k, _)| k == e) {
                    overrides.push(format!("{e}={v}"));
                }
            }
        }
    }
    let mut env = image.env.clone();
    env.extend(overrides.iter().cloned());
    let services = services
        .iter()
        .map(|s| s.to_proto(&overrides))
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| Error::refused(format!("the image's services: {e}")))?;
    let cmd = if opts.cmd.is_empty() {
        image.cmd.clone()
    } else {
        opts.cmd.clone()
    };
    if image.entrypoint.is_empty() && cmd.is_empty() {
        return Err(Error::refused(
            "the image has no entrypoint or cmd: give a command after --",
        ));
    }
    let stop_signal = match &image.stop_signal {
        Some(s) => kiln_proto::signal::parse_stop_signal(s)?,
        None => kiln_proto::signal::DEFAULT_STOP,
    };
    let config = Config {
        process: Process {
            entrypoint: image.entrypoint.clone(),
            cmd,
            env,
            working_dir: image.working_dir.clone(),
            user: image.user.clone(),
        },
        stop_signal,
        tty: opts.tty.then(|| rt.window.unwrap_or(WindowSize { rows: 24, cols: 80 })),
        interactive: opts.interactive,
        hostname: rt.hostname.clone(),
        // `--net`: vmkit's fixed addressing, IPv4 and IPv6, with DNS through the gateway.
        network: opts.net.as_ref().map(|_| Network {
            address: GUEST,
            prefix_len: PREFIX,
            gateway: GATEWAY,
            dns: vec![GATEWAY],
            search: Vec::new(),
            options: Vec::new(),
            ipv6: rt.ipv6.then_some(Ipv6Network {
                address: GUEST6,
                prefix_len: PREFIX6,
                gateway: GATEWAY6,
            }),
        }),
        layers: rt.layers,
        scratch: Scratch {
            size_bytes: rt.scratch_bytes,
        },
        exit_method: rt.exit_method,
        shutdown_grace_secs: opts.stop_timeout,
        volumes: Vec::new(),
        pod_disk: None,
        // The session sets what remains of the boot timeout when it sends
        // `Config`; the largest value is what the size check must allow for.
        ready_timeout_ms: (!services.is_empty()).then_some(u32::MAX),
        mode: kiln_proto::Mode::Run,
        disks: Vec::new(),
        source_date_epoch: None,
        services,
    };
    check_size(&config)?;
    Ok(config)
}

/// Encodes `config` as the guest will receive it, refusing one over the frame limit
/// with an error that names what to shrink (D-4). Validates it too.
pub fn check_size(config: &Config) -> Result<()> {
    let mut frame = Vec::new();
    match kiln_proto::write_message(&mut frame, &HostMessage::Config(Box::new(config.clone()))) {
        Ok(()) => Ok(()),
        Err(ProtoError::Oversize(n)) => {
            let argv: usize = config.process.argv().iter().map(|a| a.len()).sum();
            let env: usize = config.process.env.iter().map(String::len).sum();
            let services = if config.services.is_empty() {
                String::new()
            } else {
                let bytes = serde_json::to_vec(&config.services).map_or(0, |v| v.len());
                format!(", and its {} services encode to {bytes} bytes", config.services.len())
            };
            Err(Error::refused(format!(
                "the run's configuration encodes to {n} bytes, over the control protocol's \
                 {MAX_FRAME}-byte frame: the command line has {argv} bytes and the environment {env} \
                 bytes ({} variables){services}; pass large values in a file instead",
                config.process.env.len()
            )))
        }
        Err(e) => Err(e.into()),
    }
}

/// The virtio devices a run needs: init and scratch disks, the app layers, vsock
/// and the NIC (spec §9.1). Checked against the VMM's budget before boot.
pub fn check_devices(layers: usize, net: bool, available: u32, vmm: &str) -> Result<()> {
    check_devices_with(layers, false, net, available, vmm)
}

/// [`check_devices`], with `memory` counting the device of a VM whose memory can grow.
pub fn check_devices_with(layers: usize, memory: bool, net: bool, available: u32, vmm: &str) -> Result<()> {
    let fixed = 3 + u32::from(net) + u32::from(memory);
    let needed = u32::try_from(layers).ok().and_then(|n| n.checked_add(fixed));
    if needed.is_none_or(|n| n > available) {
        let needed = needed.map_or_else(|| format!("more than {}", u32::MAX), |n| n.to_string());
        return Err(Error::refused(format!(
            "the image has {layers} layers, which with the init and scratch disks{}, vsock{} need \
             {needed} virtio devices; {vmm} has room for {available}. Convert the image again with \
             --max-layers {} or fewer",
            if memory { ", pluggable memory" } else { "" },
            if net { " and the network" } else { "" },
            available.saturating_sub(fixed)
        )));
    }
    if u32::try_from(layers).is_ok_and(|n| n > kiln_proto::MAX_LAYERS) {
        return Err(Error::refused(format!(
            "the image has {layers} layers; kiln-init mounts at most {}",
            kiln_proto::MAX_LAYERS
        )));
    }
    Ok(())
}

/// kiln's environment for [`Runtime::host_env`], from `std::env::vars_os()`:
/// entries whose name or value is not UTF-8 are skipped (`--env KEY` then passes
/// nothing for them, as for an unset variable).
pub fn host_env(vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>) -> Vec<(String, String)> {
    vars.into_iter()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect()
}

/// A hostname for the guest from the run id, as Docker uses the container id.
pub fn hostname(run_id: &str) -> String {
    run_id.chars().take(12).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt() -> Runtime {
        Runtime {
            hostname: "abc".into(),
            layers: 1,
            scratch_bytes: 64 << 20,
            exit_method: ExitMethod::Reboot,
            window: None,
            host_env: vec![("HOSTVAR".into(), "hv".into())],
            ipv6: true,
        }
    }

    fn image() -> ImageProcess {
        ImageProcess {
            entrypoint: vec!["/entry".into()],
            cmd: vec!["default".into()],
            env: vec!["A=1".into()],
            working_dir: Some("/app".into()),
            user: Some("app".into()),
            stop_signal: Some("SIGQUIT".into()),
        }
    }

    #[test]
    fn image_and_options_merge_as_docker_merges_them() {
        let mut o = RunOptions::new("img");
        let c = build(&image(), &[], &o, &rt()).unwrap();
        assert_eq!(c.process.argv(), ["/entry", "default"]);
        assert_eq!(c.stop_signal, 3);
        assert_eq!((c.tty, c.interactive, c.network.is_none()), (None, false, true));
        o.cmd = vec!["other".into(), "arg".into()];
        o.env = vec!["A=2".into(), "HOSTVAR".into(), "UNSET".into()];
        o.tty = true;
        o.interactive = true;
        o.net = Some(Default::default());
        o.stop_timeout = 3;
        let c = build(&image(), &[], &o, &rt()).unwrap();
        assert_eq!(c.process.argv(), ["/entry", "other", "arg"]);
        assert_eq!(c.process.env, ["A=1", "A=2", "HOSTVAR=hv"]);
        assert_eq!(c.tty, Some(WindowSize { rows: 24, cols: 80 }));
        assert_eq!(
            c.network,
            Some(Network {
                address: GUEST,
                prefix_len: 30,
                gateway: GATEWAY,
                dns: vec![GATEWAY],
                search: Vec::new(),
                options: Vec::new(),
                ipv6: Some(Ipv6Network {
                    address: "fd76:6d6b:6974::2".parse().unwrap(),
                    prefix_len: 64,
                    gateway: "fd76:6d6b:6974::1".parse().unwrap(),
                }),
            })
        );
        // A host without IPv6: the guest gets none either.
        let no6 = build(&image(), &[], &o, &Runtime { ipv6: false, ..rt() }).unwrap();
        assert_eq!(no6.network.map(|n| n.ipv6), Some(None));
        assert_eq!(c.shutdown_grace_secs, 3);
    }

    #[test]
    fn refusals() {
        let o = RunOptions::new("img");
        let mut p = image();
        p.stop_signal = Some("SIGRTMIN+3".into());
        assert!(build(&p, &[], &o, &rt()).unwrap_err().to_string().contains("real-time"));
        let empty = ImageProcess::default();
        assert!(
            build(&empty, &[], &o, &rt())
                .unwrap_err()
                .to_string()
                .contains("after --")
        );
    }

    #[test]
    fn an_oversized_config_is_refused_before_boot_naming_the_environment() {
        let mut o = RunOptions::new("img");
        o.env = (0..20).map(|i| format!("CERT{i}={}", "x".repeat(4000))).collect();
        let err = build(&image(), &[], &o, &rt()).unwrap_err().to_string();
        assert!(err.contains("environment") && err.contains("21 variables"), "{err}");
        o.env.truncate(10);
        build(&image(), &[], &o, &rt()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_host_variables_are_skipped() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let vars = [
            (OsString::from("GOOD"), OsString::from("yes")),
            (OsString::from("BADVALUE"), OsString::from_vec(b"\xff".to_vec())),
            (OsString::from_vec(b"BAD\xfeNAME".to_vec()), OsString::from("v")),
        ];
        let env = host_env(vars);
        assert_eq!(env, [("GOOD".to_string(), "yes".to_string())]);
        let mut o = RunOptions::new("img");
        o.env = vec!["GOOD".into(), "BADVALUE".into()];
        let r = Runtime { host_env: env, ..rt() };
        assert_eq!(build(&image(), &[], &o, &r).unwrap().process.env, ["A=1", "GOOD=yes"]);
    }

    #[test]
    fn services_get_the_run_time_environment_and_a_readiness_placeholder() {
        let services = kiln_image::types::services_from_label(
            r#"[{"name":"php-fpm","process":{"cmd":["php-fpm"],"env":["A=svc"]},"ready":"unix:/run/php-fpm.sock","stopSignal":"SIGQUIT"}]"#,
        )
        .unwrap();
        let mut o = RunOptions::new("img");
        o.env = vec!["APP_KEY=k".into(), "HOSTVAR".into()];
        let c = build(&image(), &services, &o, &rt()).unwrap();
        assert_eq!(c.services.len(), 1);
        assert_eq!(c.services[0].process.env, ["A=svc", "APP_KEY=k", "HOSTVAR=hv"]);
        assert_eq!(c.process.env, ["A=1", "APP_KEY=k", "HOSTVAR=hv"]);
        assert_eq!(c.services[0].stop_signal, 3);
        assert_eq!(c.ready_timeout_ms, Some(u32::MAX));
        assert_eq!(c.required_version(), 2);
        assert_eq!(build(&image(), &[], &o, &rt()).unwrap().ready_timeout_ms, None);
    }

    #[test]
    fn oversized_services_are_named_in_the_refusal() {
        let one = |i: usize| {
            format!(
                r#"{{"name":"s{i}","process":{{"cmd":["x"],"env":["BIG={}"]}}}}"#,
                "x".repeat(5000)
            )
        };
        let label = format!("[{}]", (0..14).map(one).collect::<Vec<_>>().join(","));
        let services = kiln_image::types::services_from_label(&label).unwrap();
        let err = build(&image(), &services, &RunOptions::new("img"), &rt())
            .unwrap_err()
            .to_string();
        assert!(err.contains("its 14 services encode to"), "{err}");
    }

    #[test]
    fn the_device_budget() {
        // Cloud Hypervisor: 31 devices, one its RNG.
        check_devices(26, true, 30, "cloud-hypervisor").unwrap();
        let err = check_devices(27, true, 30, "cloud-hypervisor").unwrap_err().to_string();
        assert!(
            err.contains("31 virtio devices") && err.contains("--max-layers 26"),
            "{err}"
        );
        check_devices(27, false, 30, "cloud-hypervisor").unwrap();
        let err = check_devices_with(26, true, true, 30, "cloud-hypervisor")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("pluggable memory") && err.contains("--max-layers 25"),
            "{err}"
        );
        assert!(check_devices(129, false, 300, "x").is_err());
        // Counts that do not fit a u32 are refused, never wrapped into the budget.
        if let Ok(huge) = usize::try_from(u64::from(u32::MAX) - 1) {
            let err = check_devices(huge, true, 30, "x").unwrap_err().to_string();
            assert!(err.contains("need more than"), "{err}");
            let err = check_devices(huge.saturating_mul(2), false, 30, "x")
                .unwrap_err()
                .to_string();
            assert!(err.contains("need more than"), "{err}");
        }
    }
}
