//! This user's live runs on this host, and finding one by name or id (agent sandbox
//! design §6.1).

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};

use kiln_proto::sanitize::clean_line;

use crate::error::{Error, Result};
use crate::rundir::{self, Identity, RUN_INFO_VERSION, RunInfo};

/// The longest `--name`.
pub const MAX_NAME: usize = 63;

/// A name is `[A-Za-z0-9][A-Za-z0-9_.-]*`, at most [`MAX_NAME`] bytes.
pub fn check_name(name: &str) -> Result<()> {
    let word = |c: u8| c.is_ascii_alphanumeric();
    let b = name.as_bytes();
    if b.len() <= MAX_NAME && b.first().is_some_and(|&c| word(c)) && b.iter().all(|&c| word(c) || b"_.-".contains(&c)) {
        Ok(())
    } else {
        Err(Error::invalid(
            "--name",
            format!(
                "{name:?} (letters, digits, '_', '.' and '-', starting with a letter or digit, at most {MAX_NAME})"
            ),
        ))
    }
}

/// A live run: its `kiln` process is alive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveRun {
    pub info: RunInfo,
    pub dir: PathBuf,
}

impl LiveRun {
    /// Its name, or its id when it has none.
    pub fn name(&self) -> &str {
        self.info.name.as_deref().unwrap_or(&self.info.id)
    }
}

/// The live runs in [`rundir::base_dir`], oldest first.
pub fn live() -> Result<Vec<LiveRun>> {
    let base = rundir::base_dir()?;
    Ok(live_in(&base, &rundir::boot_id(), &rundir::hostname(), rundir::alive))
}

fn live_in(base: &Path, boot_id: &str, hostname: &str, alive: impl Fn(&Identity) -> bool) -> Vec<LiveRun> {
    let mut runs: Vec<LiveRun> = std::fs::read_dir(base)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| {
            let info: RunInfo = serde_json::from_slice(&rundir::read_run_json(&e.path().join("run.json"))?).ok()?;
            let ours = info.version == RUN_INFO_VERSION
                && e.file_name().to_str() == Some(&info.id)
                && info.boot_id == boot_id
                && info.hostname == hostname;
            (ours && alive(&info.kiln)).then(|| LiveRun { info, dir: e.path() })
        })
        .collect();
    runs.sort_by(|a, b| (a.info.started, &a.info.id).cmp(&(b.info.started, &b.info.id)));
    runs
}

/// The run `key` names: a name, an id, or a prefix of only one run's id.
pub fn find(key: &str) -> Result<LiveRun> {
    find_in(live()?, key)
}

fn find_in(mut runs: Vec<LiveRun>, key: &str) -> Result<LiveRun> {
    let shown = clean_line(key);
    if let Some(i) = runs
        .iter()
        .position(|r| r.info.name.as_deref() == Some(key))
        .or_else(|| runs.iter().position(|r| r.info.id == key))
    {
        return Ok(runs.swap_remove(i));
    }
    runs.retain(|r| !key.is_empty() && r.info.id.starts_with(key));
    match runs.len() {
        1 => Ok(runs.remove(0)),
        0 => Err(Error::refused(format!("no run {shown} is live (kiln ps lists them)"))),
        n => Err(Error::refused(format!("{shown} is the start of {n} runs' ids"))),
    }
}

/// Runs `record`, which makes `info` visible, unless a live run has `name` already. Two
/// runs that claim one name at once take turns.
pub fn claim(base: &Path, name: &str, info: &RunInfo, record: impl FnOnce() -> Result<()>) -> Result<()> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(base.join("names.lock"))?;
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive).map_err(std::io::Error::from)?;
    let taken = live_in(base, &info.boot_id, &info.hostname, rundir::alive);
    if let Some(r) = taken.iter().find(|r| r.info.name.as_deref() == Some(name)) {
        return Err(Error::refused(format!(
            "the name {name} is taken by run {}; stop it (kiln stop {name}) or choose another",
            r.info.id
        )));
    }
    record()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(base: &Path, id: &str, name: Option<&str>, pid: u32) {
        let info = RunInfo {
            version: RUN_INFO_VERSION,
            id: id.into(),
            name: name.map(String::from),
            started: Some(u64::from(pid)),
            boot_id: "boot".into(),
            hostname: "host".into(),
            kiln: Identity { pid, start_time: 1 },
            vmm: None,
            vmm_kind: "firecracker".into(),
            image: "img".into(),
            custom_kernel: None,
            custom_init: None,
            keep: false,
            scratch_dir: None,
            persist: None,
        };
        let dir = base.join(id);
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("run.json"), serde_json::to_vec(&info).unwrap()).unwrap();
    }

    #[test]
    fn runs_are_found_by_name_id_and_prefix() {
        let dir = tempfile::tempdir().unwrap();
        run(dir.path(), "aa11", Some("web"), 3);
        run(dir.path(), "aa22", None, 2);
        run(dir.path(), "bb33", Some("aa22"), 1);
        run(dir.path(), "cc44", Some("dead"), 9);
        std::fs::write(dir.path().join("names.lock"), "").unwrap();
        let live = || live_in(dir.path(), "boot", "host", |i| i.pid != 9);
        let ids: Vec<String> = live().into_iter().map(|r| r.info.id).collect();
        assert_eq!(ids, ["bb33", "aa22", "aa11"], "oldest first, without the dead one");
        let find = |key: &str| find_in(live(), key).map(|r| r.info.id).map_err(|e| e.to_string());
        assert_eq!(find("web").unwrap(), "aa11");
        assert_eq!(find("aa22").unwrap(), "bb33", "a name wins over an id");
        assert_eq!(find("aa1").unwrap(), "aa11");
        assert!(find("aa").unwrap_err().contains("2 runs"));
        for gone in ["dead", "", "zz"] {
            assert!(find(gone).unwrap_err().contains("no run"), "{gone}");
        }
        assert!(live_in(dir.path(), "other", "host", |_| true).is_empty());
    }

    #[test]
    fn a_live_runs_name_is_taken() {
        let dir = tempfile::tempdir().unwrap();
        // This process is alive.
        let me = rundir::identity(std::process::id());
        let Some(me) = me else { return };
        run(dir.path(), "aa11", Some("web"), 3);
        let path = dir.path().join("aa11/run.json");
        let mut info: RunInfo = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(claim(dir.path(), "web", &info, || Ok(())).is_ok(), "its run is dead");
        info.kiln = me;
        std::fs::write(&path, serde_json::to_vec(&info).unwrap()).unwrap();
        let e = claim(dir.path(), "web", &info, || panic!("recorded")).unwrap_err();
        assert!(e.to_string().contains("taken by run aa11"), "{e}");
        assert!(claim(dir.path(), "web2", &info, || Ok(())).is_ok());
    }

    #[test]
    fn names() {
        for ok in ["a", "web-1", "A_b.c", "0"] {
            assert!(check_name(ok).is_ok(), "{ok}");
        }
        for bad in ["", "-a", ".a", "a b", "a/b", "é", &"x".repeat(64)] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
    }
}
