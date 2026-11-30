//! `sirbone jobs` — read-only scan of the background-jobs directory.
//!
//! Never adopts orphans or writes: it only reads logs, `.exit` sentinels and
//! `registry-<ownerpid>.json` files, so front-ends can poll it cheaply.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use sirbone::tools::jobs::{exit_path, pid_alive, read_exit_file};

const DEFAULT_SINCE_SECS: u64 = 86_400;

#[derive(Serialize, Debug)]
pub struct JobInfo {
    pub id: u32,
    pub owner_pid: u32,
    pub pid: Option<u32>,
    pub command: Option<String>,
    pub log: PathBuf,
    pub state: &'static str,
    pub exit: Option<i32>,
    pub started_unix: Option<u64>,
    pub ended_unix: Option<u64>,
    pub elapsed_secs: u64,
}

/// Mirror of the registry entry written by `tools::jobs` (extra fields ignored).
#[derive(Deserialize)]
struct RegEntry {
    pid: u32,
    command: String,
    log: PathBuf,
    started_unix: u64,
}

fn unix(t: SystemTime) -> Option<u64> {
    t.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs())
}

/// `<ownerpid>-<id>.log` → `(owner_pid, id)`.
fn parse_log_name(path: &Path) -> Option<(u32, u32)> {
    if path.extension()? != "log" {
        return None;
    }
    let (owner, id) = path.file_stem()?.to_str()?.split_once('-')?;
    Some((owner.parse().ok()?, id.parse().ok()?))
}

fn load_registries(dir: &Path) -> HashMap<PathBuf, RegEntry> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return HashMap::new();
    };
    rd.filter_map(Result::ok)
        .filter(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            n.starts_with("registry-") && n.ends_with(".json")
        })
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .filter_map(|s| serde_json::from_str::<Vec<RegEntry>>(&s).ok())
        .flatten()
        .map(|r| (r.log.clone(), r))
        .collect()
}

/// Scan `dir` for jobs whose log was modified within `since_secs` of `now`,
/// newest first.
pub fn scan(dir: &Path, since_secs: u64, now: SystemTime) -> Vec<JobInfo> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let regs = load_registries(dir);
    let now_unix = unix(now).unwrap_or(0);
    let mut jobs: Vec<(u64, JobInfo)> = rd
        .filter_map(Result::ok)
        .filter_map(|e| {
            let log = e.path();
            let (owner_pid, id) = parse_log_name(&log)?;
            let meta = e.metadata().ok()?;
            let mtime = meta.modified().ok().and_then(unix)?;
            if now_unix.saturating_sub(mtime) > since_secs {
                return None;
            }
            let reg = regs.get(&log);
            let exit = read_exit_file(&exit_path(&log));
            let running = exit.is_none() && reg.is_some_and(|r| pid_alive(r.pid));
            let ended_unix = (!running).then(|| {
                std::fs::metadata(exit_path(&log))
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(unix)
                    .unwrap_or(mtime)
            });
            let started_unix = reg.map(|r| r.started_unix);
            let start = started_unix
                .or_else(|| meta.created().ok().and_then(unix))
                .unwrap_or(mtime);
            let elapsed_secs = ended_unix.unwrap_or(now_unix).saturating_sub(start);
            Some((
                mtime,
                JobInfo {
                    id,
                    owner_pid,
                    pid: reg.map(|r| r.pid),
                    command: reg.map(|r| r.command.clone()),
                    log,
                    state: if running { "running" } else { "done" },
                    exit: exit.flatten(),
                    started_unix,
                    ended_unix,
                    elapsed_secs,
                },
            ))
        })
        .collect();
    jobs.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.id.cmp(&a.1.id)));
    jobs.into_iter().map(|(_, j)| j).collect()
}

fn human_line(j: &JobInfo) -> String {
    let status = match (j.state, j.exit) {
        ("running", _) => "running".to_string(),
        (_, Some(c)) => format!("done exit {c}"),
        _ => "done exit ?".to_string(),
    };
    format!(
        "#{} [{}] {}s  {}  ({})",
        j.id,
        status,
        j.elapsed_secs,
        j.command.as_deref().unwrap_or("?"),
        j.log.display()
    )
}

pub fn run_jobs(json: bool, since_secs: Option<u64>) -> Result<()> {
    let dir = dirs::home_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(".sirbone")
        .join("jobs");
    let jobs = scan(
        &dir,
        since_secs.unwrap_or(DEFAULT_SINCE_SECS),
        SystemTime::now(),
    );
    if json {
        println!("{}", serde_json::to_string(&jobs)?);
    } else if jobs.is_empty() {
        println!("no background jobs");
    } else {
        jobs.iter().for_each(|j| println!("{}", human_line(j)));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn write_registry(dir: &Path, owner: u32, entries: &[(u32, u32, &str, u64)]) {
        let v: Vec<_> = entries
            .iter()
            .map(|(id, pid, cmd, started)| {
                serde_json::json!({
                    "id": id, "pid": pid, "command": cmd,
                    "log": dir.join(format!("{owner}-{id}.log")),
                    "started_unix": started,
                })
            })
            .collect();
        std::fs::write(
            dir.join(format!("registry-{owner}.json")),
            serde_json::to_string(&v).unwrap(),
        )
        .unwrap();
    }

    fn set_mtime(path: &Path, t: SystemTime) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(t)
            .unwrap();
    }

    const DEAD_PID: u32 = 4_000_000_000;

    #[test]
    fn running_job_with_live_pid() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("10-1.log"), "x").unwrap();
        let start = unix(SystemTime::now()).unwrap() - 30;
        write_registry(d.path(), 10, &[(1, std::process::id(), "sleep 99", start)]);
        let jobs = scan(d.path(), 60, SystemTime::now());
        assert_eq!(jobs.len(), 1);
        let j = &jobs[0];
        assert_eq!(
            (j.state, j.exit, j.owner_pid, j.id),
            ("running", None, 10, 1)
        );
        assert_eq!(j.pid, Some(std::process::id()));
        assert_eq!(j.command.as_deref(), Some("sleep 99"));
        assert!(j.ended_unix.is_none() && j.elapsed_secs >= 30);
    }

    #[test]
    fn done_with_exit_zero() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("10-2.log"), "x").unwrap();
        std::fs::write(d.path().join("10-2.exit"), "0\n").unwrap();
        // Registry still lists a live pid, but the sentinel wins.
        write_registry(d.path(), 10, &[(2, std::process::id(), "true", 1)]);
        let jobs = scan(d.path(), 60, SystemTime::now());
        assert_eq!((jobs[0].state, jobs[0].exit), ("done", Some(0)));
        assert!(jobs[0].ended_unix.is_some());
    }

    #[test]
    fn dead_pid_without_exit_is_done_unknown() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("10-3.log"), "x").unwrap();
        write_registry(d.path(), 10, &[(3, DEAD_PID, "crashy", 1)]);
        let jobs = scan(d.path(), 60, SystemTime::now());
        assert_eq!((jobs[0].state, jobs[0].exit), ("done", None));
        assert_eq!(jobs[0].command.as_deref(), Some("crashy"));
    }

    #[test]
    fn log_without_registry_has_null_fields() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("77-4.log"), "x").unwrap();
        let jobs = scan(d.path(), 60, SystemTime::now());
        let j = &jobs[0];
        assert_eq!((j.id, j.owner_pid, j.state), (4, 77, "done"));
        assert!(j.pid.is_none() && j.command.is_none() && j.started_unix.is_none());
        let v = serde_json::to_value(j).unwrap();
        assert!(v["pid"].is_null() && v["command"].is_null() && v["exit"].is_null());
    }

    #[test]
    fn since_filter_and_newest_first() {
        let d = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        for (name, age) in [("1-1.log", 5000), ("1-2.log", 100), ("1-3.log", 10)] {
            let p = d.path().join(name);
            std::fs::write(&p, "x").unwrap();
            set_mtime(&p, now - Duration::from_secs(age));
        }
        let ids = |s| {
            scan(d.path(), s, now)
                .iter()
                .map(|j| j.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(86_400), vec![3, 2, 1]);
        assert_eq!(ids(200), vec![3, 2]);
        assert_eq!(ids(50), vec![3]);
    }

    #[test]
    fn missing_dir_is_empty_and_scan_writes_nothing() {
        assert!(scan(Path::new("/nonexistent/jobs-dir"), 60, SystemTime::now()).is_empty());
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("1-1.log"), "x").unwrap();
        scan(d.path(), 60, SystemTime::now());
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1);
    }
}
