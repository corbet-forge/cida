//! The journal of running jobs, kept beside the ledger, so that a restarted dispatcher takes over
//! jobs that still run instead of starting them a second time.
//!
//! Each job runs under a small `sh` wrapper that writes its pid when it starts and its exit
//! status when it ends. A job is therefore identified without being the dispatcher's child.

use rustix::process::{kill_process_group, Pid, Signal};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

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

    /// Whether the job still runs: its unit, or without systemd its wrapper.
    pub fn alive(&self, systemctl: &str) -> bool {
        self.wrapper().is_some()
            || (self.scoped
                && Command::new(systemctl)
                    .args(["--user", "is-active", "--quiet", &self.unit])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success()))
    }

    /// Stop the job and everything it started.
    pub fn stop(&self, systemctl: &str) {
        if self.scoped {
            let _ = Command::new(systemctl)
                .args(["--user", "stop", &self.unit])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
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

pub fn load_all(ledger_dir: &Path) -> Vec<JobRecord> {
    let Ok(entries) = fs::read_dir(journal_dir(ledger_dir)) else {
        return Vec::new();
    };
    let mut records: Vec<JobRecord> = entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| serde_json::from_slice(&fs::read(e.path()).ok()?).ok())
        .collect();
    records.sort_by(|a, b| a.item_id.cmp(&b.item_id));
    records
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_claimed_start_never_runs_and_a_started_job_cannot_be_claimed() {
        let dir = std::env::temp_dir().join(format!("cida-claim-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let record = JobRecord {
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
        };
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
