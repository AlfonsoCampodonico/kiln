//! `kiln build` against stand-ins for the builders' programs, which record their
//! command line and hand over a prepared image, and (with `KILN_TEST_BUILDERS`)
//! against the real ones.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use kiln_erofs::testtar::{Opts, TarBuilder};
use kiln_oci::testlayout::{LayoutBuilder, TestLayer};
use kiln_oci::{ContainerConfig, Platform};
use predicates::prelude::*;
use predicates::str::contains;

/// A store, a build context, a prepared OCI layout, and a PATH of stand-ins.
struct Case {
    /// Resolved, as kiln reports it: macOS keeps its temporary directory behind a symlink.
    root: PathBuf,
    _dir: tempfile::TempDir,
}

impl Case {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let c = Case {
            root: dir.path().canonicalize().unwrap(),
            _dir: dir,
        };
        for d in ["bin", "app"] {
            std::fs::create_dir(c.path(d)).unwrap();
        }
        std::fs::write(c.path("app/Dockerfile"), "FROM scratch\nCOPY hello /hello\n").unwrap();
        std::fs::write(c.path("app/hello"), "hi").unwrap();
        let tar = TarBuilder::new().file("hello", b"hi", &Opts::default()).finish();
        let mut b = LayoutBuilder::new(&c.path("layout"));
        let cfg = ContainerConfig {
            cmd: Some(vec!["/hello".into()]),
            ..Default::default()
        };
        let d = b.image(&Platform::host(), &[TestLayer::tar(tar)], cfg);
        b.add(d, None).finish();
        c
    }

    fn path(&self, p: &str) -> PathBuf {
        self.root.join(p)
    }

    /// A stand-in `name`: `$ROOT` is the case's directory, and `args` records each call.
    fn program(&self, name: &str, body: &str) {
        let path = self.path("bin").join(name);
        let root = self.root.display();
        let script = format!("#!/bin/sh\nROOT='{root}'\necho \"{name} $*\" >> \"$ROOT/args\"\n{body}\n");
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
    }

    fn docker(&self, driver: &str, status: &str) {
        self.program(
            "docker",
            &format!(
                r#"case "$1 $2" in
"buildx inspect") printf 'Name:   mine\nDriver: {driver}\n' ;;
"info --format") echo '{status}' ;;
"buildx build")
  echo "a build step"
  for a; do case "$a" in type=oci,*) cp -R "$ROOT/layout" "${{a##*dest=}}" ;; esac; done ;;
esac"#
            ),
        );
    }

    fn calls(&self) -> String {
        std::fs::read_to_string(self.path("args")).unwrap_or_default()
    }

    /// kiln with only the stand-ins and the system's basic tools on PATH.
    fn kiln(&self, args: &[&str]) -> Command {
        let mut c = Command::cargo_bin("kiln").unwrap();
        c.env("KILN_HOME", self.path("store"))
            .env("PATH", self.tools())
            .env_remove("BUILDKIT_HOST")
            .current_dir(&self.root)
            .args(args);
        c
    }

    /// The stand-ins first, then links to the few tools they use: the machine's own
    /// builders must not be found.
    fn tools(&self) -> String {
        let tools = self.path("tools");
        if !tools.exists() {
            std::fs::create_dir(&tools).unwrap();
            for t in ["cp", "cat"] {
                std::os::unix::fs::symlink(Path::new("/bin").join(t), tools.join(t)).unwrap();
            }
        }
        format!("{}:{}", self.path("bin").display(), tools.display())
    }

    /// `kiln build` without boot layers, which would need the network.
    fn build(&self, args: &[&str]) -> Command {
        self.kiln(&[&["build", "--boot-layers", "none"], args].concat())
    }
}

#[test]
fn buildx_builds_when_nothing_better_is_there() {
    let c = Case::new();
    c.docker("docker", r#"[["driver-type","io.containerd.snapshotter.v1"]]"#);
    let out = c
        .build(&["--build-arg", "A=1", "--target", "prod", "--json", "app"])
        .assert()
        .success()
        // The builder's output is not mixed with the summary.
        .stderr(contains("kiln: building app:latest with BuildKit (docker buildx)").and(contains("a build step")))
        .get_output()
        .stdout
        .clone();
    let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!((&v["tag"], &v["builder"]), (&"app:latest".into(), &"buildkit".into()));
    assert_eq!(v["images"][0]["platform"], Platform::host().to_string());
    let calls = c.calls();
    let build = calls.lines().last().unwrap();
    let want = format!(
        "docker buildx build --provenance=false --sbom=false --platform {} --file {root}/app/Dockerfile \
         --target prod --build-arg A=1 --output type=oci,tar=false,dest=",
        Platform::host(),
        root = c.root.display()
    );
    assert!(build.starts_with(&want), "{build}");
    assert!(build.ends_with(&format!(" {}/app", c.root.display())), "{build}");
    c.kiln(&["inspect", "app:latest"])
        .assert()
        .success()
        .stdout(contains("cmd:        /hello"));
    // The layout is gone.
    assert_eq!(std::fs::read_dir(c.path("store/tmp")).unwrap().count(), 0);
}

#[test]
fn a_docker_driver_that_cannot_export_oci_is_explained() {
    let c = Case::new();
    c.docker("docker", r#"[["Backing Filesystem","extfs"]]"#);
    c.build(&["--builder", "buildkit", "app"])
        .assert()
        .code(1)
        .stderr(contains(
            "docker buildx create --name kiln --driver docker-container --use",
        ));
    assert!(!c.calls().contains("buildx build") && !c.calls().contains("create"));
    c.docker("docker-container", "[]");
    c.build(&["--builder", "buildkit", "app"]).assert().success();
}

#[test]
fn podman_and_buildah_export_what_they_built() {
    let c = Case::new();
    let build = r#"iid=; for a; do [ "$iid" = next ] && echo sha256:abc > "$a"; iid=; [ "$a" = --iidfile ] && iid=next; done; :"#;
    c.program(
        "podman",
        &format!(
            r#"case "$1" in build) {build} ;; save) for a; do case "$a" in /*) cp -R "$ROOT/layout" "$a" ;; esac; done ;; esac"#
        ),
    );
    c.program(
        "buildah",
        &format!(
            r#"case "$1" in build) {build} ;; push) for a; do case "$a" in oci:*) cp -R "$ROOT/layout" "${{a#oci:}}" ;; esac; done ;; esac"#
        ),
    );
    c.build(&["-t", "p:1", "app"])
        .assert()
        .success()
        .stderr(contains("building p:1 with Podman"));
    c.build(&["-t", "b:1", "--builder", "buildah", "app"])
        .assert()
        .success();
    let calls = c.calls();
    assert!(calls.contains("podman save --quiet --format oci-dir --output /") && calls.contains(" abc\n"));
    assert!(calls.contains("buildah push --quiet abc oci:/"), "{calls}");
    c.kiln(&["ls"])
        .assert()
        .success()
        .stdout(contains("p:1").and(contains("b:1")));
}

#[test]
fn a_failed_build_leaves_the_tag_alone() {
    let c = Case::new();
    c.program(
        "podman",
        r#"[ "$1" = build ] && { echo "exec /bin/sh: exec format error" >&2; exit 1; }; exit 0"#,
    );
    c.build(&["app"])
        .assert()
        .code(1)
        .stderr(contains("the build failed: podman ended with exit status: 1"));
    // For another architecture the reason is known.
    let other = match Platform::host().architecture.as_str() {
        "amd64" => "linux/arm64",
        _ => "linux/amd64",
    };
    c.build(&["--platform", other, "app"])
        .assert()
        .code(1)
        .stderr(contains("could not run another architecture's programs").and(contains("exec /bin/sh")));
    c.kiln(&["inspect", "app:latest"]).assert().failure();
}

#[test]
fn what_cannot_be_built_fails_before_any_builder_runs() {
    let c = Case::new();
    for (args, why) in [
        (&["app"][..], "no builder for the Dockerfile"),
        (&["--builder", "potter", "app"], "potter is not on PATH"),
        (
            &["--builder", "podman", "--executor", "ns", "app"],
            "--executor applies only to --builder potter",
        ),
        (&["nowhere"], "is not a directory"),
        (&["-f", "nofile", "app"], "no such Dockerfile"),
        (&["-t", "bad tag", "app"], "invalid --tag"),
        (&["--platform", "x", "app"], "invalid --platform"),
    ] {
        c.build(args).assert().code(1).stderr(contains(why));
    }
    c.build(&["--secret", "id=a", "app"])
        .assert()
        .code(2)
        .stderr(contains("expected id=ID,src=FILE"));
}

/// potter runs on Linux only.
#[cfg(target_os = "linux")]
mod potter {
    use super::*;

    /// A case whose stand-in potter reports the prepared image, already in the store.
    fn case() -> Case {
        let c = Case::new();
        c.kiln(&["convert", "--boot-layers", "none", "--tag", "made:1", "layout"])
            .assert()
            .success();
        let out = c.kiln(&["inspect", "--json", "made:1"]).output().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let digest = v["digest"].as_str().unwrap();
        c.program(
            "potter",
            &format!(
                r#"echo "KILN_HOME=$KILN_HOME" >> "$ROOT/args"
echo '{{"event":"step_start","target":"app","step":"copy"}}'
echo '{{"event":"sealed","target":"app","step":"copy","secs":0.5}}'
echo '{{"event":"target_built","target":"app","reference":"x","digest":"{digest}"}}'"#
            ),
        );
        c
    }

    #[test]
    fn potters_image_is_taken_from_the_store() {
        let c = case();
        c.build(&["--executor", "ns", "-t", "p:1", "app"])
            .assert()
            .success()
            .stdout(contains("p:1 → sha256:"))
            .stderr(contains("building p:1 with potter").and(contains("[app] copy: done (0.5s)")));
        let root = c.root.display();
        assert_eq!(
            c.calls(),
            format!(
                "potter build --progress json --executor ns --file {root}/app/Dockerfile --tag p:1 -- {root}/app\n\
                 KILN_HOME={root}/store\n"
            )
        );
        c.kiln(&["inspect", "p:1"]).assert().success();
    }

    #[test]
    fn auto_passes_over_a_potter_that_cannot_build_the_platform() {
        let c = case();
        c.docker("docker-container", "[]");
        let other = match Platform::host().architecture.as_str() {
            "amd64" => "linux/arm64",
            _ => "linux/amd64",
        };
        // The prepared image is the host's, so converting for the other fails later.
        c.build(&["--platform", other, "app"])
            .assert()
            .code(1)
            .stderr(contains("kiln: not using potter: potter builds only for").and(contains("(docker buildx)")));
        assert!(!c.calls().contains("potter build"));
        c.build(&["--platform", other, "--builder", "potter", "app"])
            .assert()
            .code(1)
            .stderr(contains("potter builds only for"));
    }

    #[test]
    fn potters_refusal_is_final_and_names_the_way_out() {
        let c = Case::new();
        c.docker("docker-container", "[]");
        c.program("potter", "echo 'error: Dockerfile:2: ADD of a URL' >&2; exit 2");
        c.build(&["--executor", "ns", "app"])
            .assert()
            .code(1)
            .stderr(contains("Dockerfile:2: ADD of a URL").and(contains("--builder buildkit takes Dockerfiles")));
        assert!(!c.calls().contains("docker"));
        c.program("potter", "exit 0");
        c.build(&["--executor", "ns", "app"])
            .assert()
            .code(1)
            .stderr(contains("potter reported no image"));
    }

    /// The program is stopped, not left behind, and kiln exits as interrupted.
    #[test]
    fn a_signal_stops_the_builder() {
        let c = Case::new();
        c.program(
            "potter",
            "trap 'echo stopped >> \"$ROOT/args\"; exit 130' TERM; echo ready >> \"$ROOT/args\"; \
             while :; do /bin/sleep 0.1; done",
        );
        let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_kiln"))
            .args(["build", "--boot-layers", "none", "--executor", "ns", "app"])
            .env("KILN_HOME", c.path("store"))
            .env("PATH", c.tools())
            .current_dir(&c.root)
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        while !c.calls().contains("ready") {
            assert!(child.try_wait().unwrap().is_none(), "kiln ended early");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let pid = rustix::process::Pid::from_child(&child);
        rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(130));
        assert!(c.calls().ends_with("stopped\n"), "{}", c.calls());
    }
}

/// The builders in `KILN_TEST_BUILDERS` (comma-separated, as `--builder` names them;
/// `potter-ns` is potter in namespaces), for real: a `RUN` step, a build argument, a
/// secret and a second stage give the same files everywhere. With
/// `KILN_TEST_BUILD_RUN=1` each image also boots, which needs what `kiln run` needs.
#[test]
fn real_builders() {
    let Ok(builders) = std::env::var("KILN_TEST_BUILDERS") else {
        eprintln!("skipped: KILN_TEST_BUILDERS is not set");
        return;
    };
    let run = std::env::var("KILN_TEST_BUILD_RUN").is_ok_and(|v| v == "1");
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("app");
    std::fs::create_dir(&app).unwrap();
    std::fs::write(app.join("hello"), "hello\n").unwrap();
    std::fs::write(app.join(".dockerignore"), "ignored\n").unwrap();
    std::fs::write(app.join("ignored"), "x").unwrap();
    std::fs::write(dir.path().join("token"), "s3cret").unwrap();
    let base = std::env::var("KILN_TEST_BUILD_BASE").unwrap_or_else(|_| "docker.io/library/alpine:3".into());
    std::fs::write(
        app.join("Dockerfile"),
        format!(
            "FROM {base} AS build\nARG WHO=nobody\nCOPY . /src/\n\
             RUN --mount=type=secret,id=token test \"$(cat /run/secrets/token)\" = s3cret\n\
             RUN test ! -e /src/ignored && echo \"$WHO\" | cat /src/hello - > /out\n\
             FROM {base} AS prod\nCOPY --from=build /out /out\nCMD [\"cat\", \"/out\"]\n\
             FROM prod AS unused\nRUN false\n"
        ),
    )
    .unwrap();
    for builder in builders.split(',') {
        let kiln = || {
            let mut c = Command::cargo_bin("kiln").unwrap();
            c.env("KILN_HOME", dir.path().join("store")).current_dir(dir.path());
            c
        };
        let tag = format!("{builder}:1");
        let mut c = kiln();
        match builder {
            "potter-ns" => c.args(["build", "--executor", "ns"]),
            b => c.args(["build", "--builder", b]),
        };
        if !run {
            c.args(["--boot-layers", "none"]);
        }
        c.args(["--build-arg", "WHO=kiln", "--secret", "id=token,src=token"])
            .args(["--target", "prod", "--tag", &tag, "app"])
            .assert()
            .success();
        kiln()
            .args(["inspect", &tag])
            .assert()
            .success()
            .stdout(contains("cmd:        cat /out"));
        if run {
            kiln().args(["run", &tag]).assert().success().stdout("hello\nkiln\n");
        }
    }
}
