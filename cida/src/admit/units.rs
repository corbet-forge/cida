//! The unit abstraction: everything the watcher (and `enter`) knows about a systemd user
//! unit goes through [`Units`]. The real implementation spawns `systemctl --user ...` with a
//! 10 s timeout built from std only (child + `try_wait` loop); the fake records every call and
//! answers from a table, which is how the tests run with no real systemd and no real signal.

use std::collections::HashMap;
use std::io::Read as _;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// What `systemctl show` reported about one unit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnitFacts {
    pub invocation_id: String,
    pub control_group: String,
    pub description: String,
    pub active_state: String,
}

/// Signals go through the unit only, never by pid. `Stop`/`Cont` pause and resume a
/// scope for the guard's sustained-active-swap leg (SIGSTOP to a cgroup's processes is
/// the documented scope-freeze primitive).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    Term,
    Kill,
    Stop,
    Cont,
}

impl Signal {
    pub fn as_str(&self) -> &'static str {
        match self {
            Signal::Term => "SIGTERM",
            Signal::Kill => "SIGKILL",
            Signal::Stop => "SIGSTOP",
            Signal::Cont => "SIGCONT",
        }
    }
}

pub trait Units {
    fn show(&self, unit: &str) -> Result<UnitFacts, String>;
    fn kill(&self, unit: &str, signal: Signal) -> Result<(), String>;
}

/// What a command ended with: its exit status (none when a signal ended it), stdout, stderr.
type Ended = (Option<i32>, String, String);

/// Run a command with a timeout using only std: spawn, then `try_wait` in a short-sleep loop,
/// killing the child when the deadline passes. Stdout/stderr are piped and read after exit
/// (the outputs here are a few lines, far under a pipe buffer, so this cannot deadlock).
pub(crate) fn run_with_timeout(cmd: &mut Command, timeout: Duration) -> Result<Ended, String> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("cannot spawn {}: {e}", cmd.get_program().to_string_lossy()))?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "{} timed out after {} s",
                        cmd.get_program().to_string_lossy(),
                        timeout.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(format!("cannot wait for child: {e}")),
        }
    };
    let mut out = String::new();
    let mut err = String::new();
    if let Some(mut so) = child.stdout.take() {
        let _ = so.read_to_string(&mut out);
    }
    if let Some(mut se) = child.stderr.take() {
        let _ = se.read_to_string(&mut err);
    }
    Ok((status.code(), out, err))
}

/// Parse `systemctl show` output in `Key=Value` form (or `--value` with one key at a time).
pub fn parse_show_output(text: &str) -> UnitFacts {
    let mut facts = UnitFacts::default();
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            match k.trim() {
                "InvocationID" => facts.invocation_id = v.trim().to_string(),
                "ControlGroup" => facts.control_group = v.trim().to_string(),
                "Description" => facts.description = v.trim().to_string(),
                "ActiveState" => facts.active_state = v.trim().to_string(),
                _ => {}
            }
        }
    }
    facts
}

/// The real `Units`: spawns `<program> --user ...`.
#[derive(Debug, Clone)]
pub struct SystemctlUnits {
    pub program: String,
}

impl SystemctlUnits {
    pub fn new(program: impl Into<String>) -> Self {
        SystemctlUnits {
            program: program.into(),
        }
    }

    fn show_one(&self, unit: &str, prop: &str) -> Result<String, String> {
        let mut cmd = Command::new(&self.program);
        cmd.args(["--user", "show", unit, "-p", prop, "--value"]);
        let (code, out, err) = run_with_timeout(&mut cmd, Duration::from_secs(10))?;
        if code != Some(0) {
            return Err(format!(
                "systemctl show {unit} -p {prop} failed: {}",
                err.trim()
            ));
        }
        Ok(out.trim().to_string())
    }
}

impl Units for SystemctlUnits {
    fn show(&self, unit: &str) -> Result<UnitFacts, String> {
        Ok(UnitFacts {
            invocation_id: self.show_one(unit, "InvocationID")?,
            control_group: self.show_one(unit, "ControlGroup")?,
            description: self.show_one(unit, "Description")?,
            active_state: self.show_one(unit, "ActiveState")?,
        })
    }

    fn kill(&self, unit: &str, signal: Signal) -> Result<(), String> {
        let mut cmd = Command::new(&self.program);
        cmd.args([
            "--user",
            "kill",
            &format!("--signal={}", signal.as_str()),
            "--kill-whom=all",
            unit,
        ]);
        let (code, _out, err) = run_with_timeout(&mut cmd, Duration::from_secs(10))?;
        if code == Some(0) {
            Ok(())
        } else {
            Err(format!("systemctl kill {unit} failed: {}", err.trim()))
        }
    }
}

/// A fake `Units` for tests: settable answers, every call recorded.
#[derive(Debug, Default)]
pub struct FakeUnits {
    pub answers: HashMap<String, UnitFacts>,
    pub fail_show: Option<String>,
    pub fail_kill: Option<String>,
    pub calls: std::sync::Mutex<Vec<String>>,
    pub kills: std::sync::Mutex<Vec<(String, Signal)>>,
}

impl FakeUnits {
    pub fn new() -> Self {
        FakeUnits::default()
    }

    pub fn set(&mut self, unit: &str, facts: UnitFacts) {
        self.answers.insert(unit.to_string(), facts);
    }

    pub fn recorded(&self) -> Vec<String> {
        self.calls.lock().expect("lock").clone()
    }

    pub fn kill_calls(&self) -> Vec<(String, Signal)> {
        self.kills.lock().expect("lock").clone()
    }
}

impl Units for FakeUnits {
    fn show(&self, unit: &str) -> Result<UnitFacts, String> {
        self.calls
            .lock()
            .expect("lock")
            .push(format!("show {unit}"));
        if let Some(e) = &self.fail_show {
            return Err(e.clone());
        }
        // As systemd answers for a unit it does not know: inactive, and no error.
        Ok(self
            .answers
            .get(unit)
            .cloned()
            .unwrap_or_else(|| UnitFacts {
                active_state: "inactive".to_string(),
                ..UnitFacts::default()
            }))
    }

    fn kill(&self, unit: &str, signal: Signal) -> Result<(), String> {
        self.calls
            .lock()
            .expect("lock")
            .push(format!("kill {} {}", signal.as_str(), unit));
        self.kills
            .lock()
            .expect("lock")
            .push((unit.to_string(), signal));
        match &self.fail_kill {
            Some(e) => Err(e.clone()),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_show_key_value() {
        let f = parse_show_output(
            "InvocationID=abc\nControlGroup=/user.slice/x.scope\nDescription=cida admit id (builder)\nActiveState=active\nOther=z\n",
        );
        assert_eq!(f.invocation_id, "abc");
        assert_eq!(f.control_group, "/user.slice/x.scope");
        assert_eq!(f.description, "cida admit id (builder)");
        assert_eq!(f.active_state, "active");
    }

    #[test]
    fn fake_records_calls() {
        let mut fake = FakeUnits::new();
        fake.set(
            "u.scope",
            UnitFacts {
                invocation_id: "i".into(),
                control_group: "/x/u.scope".into(),
                description: "d".into(),
                active_state: "active".into(),
            },
        );
        assert_eq!(fake.show("u.scope").expect("show").invocation_id, "i");
        fake.kill("u.scope", Signal::Term).expect("kill");
        fake.kill("u.scope", Signal::Stop).expect("pause");
        fake.kill("u.scope", Signal::Cont).expect("resume");
        assert_eq!(
            fake.kill_calls(),
            vec![
                ("u.scope".to_string(), Signal::Term),
                ("u.scope".to_string(), Signal::Stop),
                ("u.scope".to_string(), Signal::Cont),
            ]
        );
        assert_eq!(Signal::Stop.as_str(), "SIGSTOP");
        assert_eq!(Signal::Cont.as_str(), "SIGCONT");
    }
}
