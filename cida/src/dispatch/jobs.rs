//! The journal of running jobs, kept beside the ledger, so that a restarted dispatcher takes over
//! jobs that still run instead of starting them a second time.
//!
//! Each job runs under a small `sh` wrapper that writes its pid when it starts and its exit
//! status when it ends. A job is therefore identified without being the dispatcher's child.

use crate::admit::units::run_with_timeout;
use rustix::process::{kill_process_group, Pid, Signal};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const IS_ACTIVE_LIMIT: Duration = Duration::from_secs(10);
const STOP_LIMIT: Duration = Duration::from_secs(30);

/// `$0` is the exit file, `$1` the pid file, the rest is the job. A pid file that exists means the
/// start was taken back: the job does not run.
const WRAPPER: &str = r#"set -C; echo $$ > "$1" || exit 125; set +C; shift; "$@"; rc=$?; echo $rc > "$0.tmp" && mv "$0.tmp" "$0"; exit $rc"#;

/// What [`JobRecord::claim_start`] leaves in the pid file.
const CLAIMED: &[u8] = b"claimed";

/// Everything needed to watch, finish or stop a job without its `Child` handle.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct JobRecord {
    pub item_id: String,
    pub holder: String,
    pub reservation_id: String,
    pub unit: String,
    pub scoped: bool,
    pub result_file: PathBuf,
    pub peak_file: PathBuf,
    pub exit_file: PathBuf,
    pub pid_file: PathBuf,
    pub started_epoch: i64,
}

impl JobRecord {
    /// The argv that runs `program args` under the wrapper.
    pub fn wrap(&self, program: &str, args: &[String]) -> Vec<String> {
        let mut argv = vec![
            "sh".to_string(),
            "-c".to_string(),
            WRAPPER.to_string(),
            self.exit_file.to_string_lossy().into_owned(),
            self.pid_file.to_string_lossy().into_owned(),
            program.to_string(),
        ];
        argv.extend(args.iter().cloned());
        argv
    }

    /// Take the start of a job that shows no sign of having run, so that it never will, however
    /// late its wrapper comes up. False when the job did start.
    pub fn claim_start(&self) -> bool {
        let created = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&self.pid_file);
        match created {
            Ok(mut file) => {
                let _ = file.write_all(CLAIMED);
                true
            }
            // Claimed before, by a dispatcher that died right after.
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                fs::read(&self.pid_file).is_ok_and(|now| now == CLAIMED)
            }
            // Where this cannot create it, the wrapper cannot either.
            Err(_) => true,
        }
    }

    /// The exit status the wrapper recorded.
    pub fn exit_code(&self) -> Option<i32> {
        fs::read_to_string(&self.exit_file)
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    /// The file the job's output and error messages go to: beside its results, under their name.
    pub fn log_file(&self) -> PathBuf {
        let state = self.result_file.parent().and_then(Path::parent);
        state
            .unwrap_or(Path::new(""))
            .join("logs")
            .join(self.result_file.file_name().unwrap_or_default())
            .with_extension("log")
    }

    /// The wrapper's pid and process group, only while that very wrapper is alive.
    ///
    /// Processes are looked up in the real `/proc`, never in the sensors' `--proc-root`.
    fn wrapper(&self) -> Option<(u32, i32)> {
        let pid: u32 = fs::read_to_string(&self.pid_file)
            .ok()?
            .trim()
            .parse()
            .ok()?;
        let dir = Path::new("/proc").join(pid.to_string());
        // A reused pid does not carry this job's exit file in its command line.
        let cmdline = fs::read(dir.join("cmdline")).ok()?;
        let marker = self.exit_file.as_os_str().as_encoded_bytes();
        if !cmdline.split(|&b| b == 0).any(|arg| arg == marker) {
            return None;
        }
        let stat = fs::read_to_string(dir.join("stat")).ok()?;
        let group = stat
            .rsplit_once(')')?
            .1
            .split_whitespace()
            .nth(2)?
            .parse()
            .ok()?;
        Some((pid, group))
    }

    /// Whether the job's own wrapper process is alive.
    pub fn wrapper_alive(&self) -> bool {
        self.wrapper().is_some()
    }

    /// Whether the wrapper never ran: it records its pid before anything else. A job that left an
    /// exit status or a result has run, and so has one whose pid file holds anything but
    /// [`CLAIMED`]: what it says is never discarded because the file cannot be read as a number.
    pub fn never_started(&self) -> bool {
        !self.exit_file.exists()
            && !self.result_file.exists()
            && fs::read(&self.pid_file).map_or(true, |pid| pid.is_empty() || pid == CLAIMED)
    }

    /// Whether the job still runs: its unit, or without systemd its wrapper. Only a `systemctl`
    /// that answers says a unit is gone; one that fails or is too slow says nothing.
    pub fn alive(&self, systemctl: &str) -> bool {
        if self.wrapper_alive() {
            return true;
        }
        if !self.scoped {
            return false;
        }
        let mut cmd = Command::new(systemctl);
        cmd.args(["--user", "is-active", "--quiet", &self.unit])
            .stdin(Stdio::null());
        // 3: not running; 4: no such unit. Anything else is not an answer.
        !matches!(
            run_with_timeout(&mut cmd, IS_ACTIVE_LIMIT),
            Ok((Some(3 | 4), ..))
        )
    }

    /// Stop the unit and whatever is left in it. A slow `systemctl` is not waited for: the stop it
    /// asked for goes on without it.
    pub fn stop_unit(&self, systemctl: &str) {
        if self.scoped {
            let mut cmd = Command::new(systemctl);
            cmd.args(["--user", "stop", &self.unit])
                .stdin(Stdio::null());
            if let Err(e) = run_with_timeout(&mut cmd, STOP_LIMIT) {
                eprintln!("cida run: cannot stop {}: {e}", self.unit);
            }
        }
    }

    /// Stop the job and everything it started.
    pub fn stop(&self, systemctl: &str) {
        self.stop_unit(systemctl);
        if let Some((_, group)) = self.wrapper() {
            if let Some(group) = Pid::from_raw(group) {
                let _ = kill_process_group(group, Signal::KILL);
            }
        }
    }
}

fn journal_dir(ledger_dir: &Path) -> PathBuf {
    ledger_dir.join("jobs")
}

pub fn save(ledger_dir: &Path, record: &JobRecord) -> Result<(), String> {
    let dir = journal_dir(ledger_dir);
    let write = || -> std::io::Result<()> {
        fs::create_dir_all(&dir)?;
        let tmp = dir.join(format!(".{}.tmp", record.item_id));
        fs::write(&tmp, serde_json::to_vec(record)?)?;
        fs::rename(tmp, dir.join(format!("{}.json", record.item_id)))
    };
    write().map_err(|e| format!("write job record for {}: {e}", record.item_id))
}

pub fn remove(ledger_dir: &Path, item_id: &str) {
    let _ = fs::remove_file(journal_dir(ledger_dir).join(format!("{item_id}.json")));
}

/// Every journalled job. One that cannot be read is said: its job may still run, and nothing
/// else would tell that this dispatcher does not watch it.
pub fn load_all(ledger_dir: &Path) -> Vec<JobRecord> {
    let (records, unread) = scan(ledger_dir);
    for why in unread {
        eprintln!("cida run: a job may run unwatched: {why}");
    }
    records
}

/// The records, and one line for each that could not be read.
fn scan(ledger_dir: &Path) -> (Vec<JobRecord>, Vec<String>) {
    let dir = journal_dir(ledger_dir);
    let (mut records, mut unread) = (Vec::<JobRecord>::new(), Vec::new());
    let cannot =
        |path: &Path, why: &dyn std::fmt::Display| format!("cannot read {}: {why}", path.display());
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return (records, unread),
        Err(e) => return (records, vec![cannot(&dir, &e)]),
    };
    for entry in entries {
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(e) => {
                unread.push(cannot(&dir, &e));
                continue;
            }
        };
        if !path.extension().is_some_and(|x| x == "json") {
            continue;
        }
        let read = fs::read(&path)
            .map_err(|e| e.to_string())
            .and_then(|raw| serde_json::from_slice(&raw).map_err(|e| e.to_string()));
        match read {
            Ok(record) => records.push(record),
            Err(e) => unread.push(cannot(&path, &e)),
        }
    }
    records.sort_by(|a, b| a.item_id.cmp(&b.item_id));
    (records, unread)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(dir: &Path) -> JobRecord {
        JobRecord {
            item_id: "att-1".into(),
            holder: "h".into(),
            reservation_id: "r".into(),
            unit: "u".into(),
            scoped: false,
            result_file: dir.join("result"),
            peak_file: dir.join("peak"),
            exit_file: dir.join("exit"),
            pid_file: dir.join("pid"),
            started_epoch: 0,
        }
    }

    #[test]
    fn a_record_that_cannot_be_read_is_named_not_forgotten() {
        let dir = std::env::temp_dir().join(format!("cida-scan-{}", std::process::id()));
        crate::testsupport::gone_with_the_test(&dir);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(scan(&dir), (Vec::new(), Vec::new()));
        save(&dir, &record(&dir)).expect("save");
        fs::write(journal_dir(&dir).join("torn.json"), "{\"item_id\":").expect("torn");
        let (records, unread) = scan(&dir);
        assert_eq!(records, vec![record(&dir)]);
        assert!(
            unread.len() == 1 && unread[0].contains("torn.json"),
            "{unread:?}"
        );
        fs::remove_dir_all(&dir).expect("clean up");
    }

    /// Only a `systemctl` that answers says a unit is gone.
    #[test]
    fn a_unit_is_gone_only_when_systemctl_says_so() {
        let dir = std::env::temp_dir().join(format!("cida-alive-{}", std::process::id()));
        crate::testsupport::gone_with_the_test(&dir);
        fs::create_dir_all(&dir).expect("dir");
        let ask = |code: u8| {
            let program = dir.join(format!("systemctl-{code}"));
            fs::write(&program, format!("#!/bin/sh\nexit {code}\n")).expect("script");
            crate::test_exe::make_executable(&program);
            let record = JobRecord {
                scoped: true,
                ..record(&dir)
            };
            record.alive(&program.to_string_lossy())
        };
        assert!(ask(0), "active");
        assert!(!ask(3), "not running");
        assert!(!ask(4), "no such unit");
        assert!(ask(1), "no answer");
        assert!(record(&dir).never_started());
        fs::remove_dir_all(&dir).ok();
    }

    /// A job that left an exit status or a result has run, whatever its pid file holds.
    #[test]
    fn a_job_that_left_something_is_never_taken_for_one_that_did_not_start() {
        let dir = std::env::temp_dir().join(format!("cida-ran-{}", std::process::id()));
        crate::testsupport::gone_with_the_test(&dir);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let record = record(&dir);
        for nothing in [None, Some(""), Some("claimed")] {
            let _ = fs::remove_file(&record.pid_file);
            if let Some(pid) = nothing {
                fs::write(&record.pid_file, pid).expect("pid");
            }
            assert!(record.never_started(), "{nothing:?}");
            for left in [&record.exit_file, &record.result_file] {
                fs::write(left, "0\n").expect("left");
                assert!(!record.never_started(), "{nothing:?} {left:?}");
                fs::remove_file(left).expect("remove");
            }
        }
        // What `systemd-run` once made of `$$`: something ran and wrote it.
        fs::write(&record.pid_file, "$\n").expect("pid");
        assert!(!record.never_started());
        fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn a_claimed_start_never_runs_and_a_started_job_cannot_be_claimed() {
        let dir = std::env::temp_dir().join(format!("cida-claim-{}", std::process::id()));
        crate::testsupport::gone_with_the_test(&dir);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let record = record(&dir);
        let ran = dir.join("ran");
        let run = || {
            let argv = record.wrap("touch", &[ran.to_string_lossy().into_owned()]);
            Command::new(&argv[0])
                .args(&argv[1..])
                .stderr(Stdio::null())
                .status()
                .expect("sh")
        };
        assert!(record.claim_start());
        assert!(record.claim_start(), "claimed again after a crash");
        assert!(!run().success());
        assert!(!ran.exists() && record.exit_code().is_none());

        fs::remove_file(&record.pid_file).expect("remove");
        assert!(run().success());
        assert!(ran.exists());
        assert_eq!(record.exit_code(), Some(0));
        assert!(!record.claim_start());
        fs::remove_dir_all(&dir).expect("clean up");
    }
}
