//! `fleet-wait` (`cida wait`): the read-only wait-for-fact tool of a deployment's workers.
//!
//! The port of the generalised `fleet-wait` of cdpl: every fact of the fleet (repository, forge, hosts, addresses) is a setting, from the
//! environment or from the config file `FLEET_WAIT_CONFIG` (default `${XDG_CONFIG_HOME:-~/.config}/fleet-wait/config`, see [`crate::config`]).
//! Facts come from processes exactly as before (`git`, `ssh`, `curl`), so a test can put stubs of them on `PATH`.
//!
//! Exit codes: 0 ok, 1 timeout or failed gate, 2 usage, missing setting or bad SHA.

use crate::config::Settings;
use base64::Engine;
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A refusal that ends the program with exit code 2: `fleet-wait: <message>`.
#[derive(Debug)]
pub struct Die(pub String);

type Res<T> = Result<T, Die>;

fn die<T>(msg: impl Into<String>) -> Res<T> {
    Err(Die(msg.into()))
}

/// What a check says: success, keep waiting, or a hard failure.
enum Check {
    Done,
    Keep,
    Fail,
}

fn usage_text(timeout: &str, ctx: &str) -> String {
    let ctx = if ctx.is_empty() {
        String::new()
    } else {
        format!(", now \"{ctx}\"")
    };
    format!(
        "usage: fleet-wait [--timeout SEC] <cmd>   (default timeout {timeout}s; exit 0 ok, 1 timeout/failure, 2 usage)
  landed <sha>             <sha> (the tip you queue-pushed) is part of main; fails at once when the queue rejected it (queue-rejected/**)
  converged <host> <sha>   the converged revision of <host> (setting FLEET_HOST_<host>) includes <sha>
  published <sha>          signed stable.json revision includes <sha>
  trained <sha>            every host of FLEET_TRAIN_HOSTS records a commit that includes <sha>
  lock-free <name>         the lock directory FLEET_LOCK_ROOT/<name> is gone
  gate <sha> [context]     forge status is success (context: the argument, else the setting FLEET_GATE_CONTEXT{ctx})
  status                   one-shot summary
  ci                       one-shot workflow queue health (setting FLEET_CI_WORKFLOW)
  ci-green [--after <sha>] a FLEET_CI_WORKFLOW run succeeded on a commit containing <sha>
  --version                print `fleet-wait <version>`
"
    )
}

/// Why a command could not run.
enum Stop {
    Die(Die),
    Usage,
}

impl From<Die> for Stop {
    fn from(d: Die) -> Stop {
        Stop::Die(d)
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Stdout of a command with its trailing newlines removed (a shell `$(...)`), whatever its exit status; `stderr` is dropped when `quiet`.
fn capture(cmd: &mut Command, quiet: bool) -> (bool, String) {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(if quiet {
            Stdio::null()
        } else {
            Stdio::inherit()
        });
    match cmd.output() {
        Ok(o) => (
            o.status.success(),
            String::from_utf8_lossy(&o.stdout)
                .trim_end_matches('\n')
                .to_string(),
        ),
        Err(_) => (false, String::new()),
    }
}

fn is_full_sha(s: &str) -> bool {
    s.len() == 40
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// What `jq -r` prints for a value.
fn jq_r(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn type_rank(v: &Value) -> u8 {
    match v {
        Value::Null => 0,
        Value::Bool(false) => 1,
        Value::Bool(true) => 2,
        Value::Number(_) => 3,
        Value::String(_) => 4,
        Value::Array(_) => 5,
        Value::Object(_) => 6,
    }
}

/// jq's order of values, enough for a `unique` over revisions: by type, then strings and numbers by value, the rest by text.
fn jq_cmp(a: &Value, b: &Value) -> Ordering {
    type_rank(a).cmp(&type_rank(b)).then_with(|| match (a, b) {
        (Value::String(x), Value::String(y)) => x.cmp(y),
        (Value::Number(x), Value::Number(y)) => x
            .as_f64()
            .partial_cmp(&y.as_f64())
            .unwrap_or(Ordering::Equal),
        _ => a.to_string().cmp(&b.to_string()),
    })
}

/// `[.. | objects | .revision? // empty]`: every `revision` of every object at any depth that is neither null nor false.
fn collect_revisions(v: &Value, out: &mut Vec<Value>) {
    match v {
        Value::Object(m) => {
            if let Some(r) = m.get("revision") {
                if !matches!(r, Value::Null | Value::Bool(false)) {
                    out.push(r.clone());
                }
            }
            m.values().for_each(|c| collect_revisions(c, out));
        }
        Value::Array(a) => a.iter().for_each(|c| collect_revisions(c, out)),
        _ => {}
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WorkflowRun {
    id: i64,
    workflow_id: String,
    status: String,
    commit_sha: String,
    created: String,
    started: String,
    stopped: String,
}

fn parse_workflow_runs(body: &str) -> Option<Vec<WorkflowRun>> {
    let doc: Value = serde_json::from_str(body).ok()?;
    let arr = doc.get("workflow_runs")?.as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item.as_object()?;
        let id = obj.get("id")?.as_i64()?;
        let workflow_id = obj.get("workflow_id")?.as_str()?.to_string();
        let status = obj.get("status")?.as_str()?.to_string();
        let commit_sha = obj
            .get("commit_sha")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| obj.get("head_sha").and_then(Value::as_str))
            .unwrap_or("")
            .to_string();
        let created = obj
            .get("created")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let started = obj
            .get("started")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let stopped = obj
            .get("stopped")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        out.push(WorkflowRun {
            id,
            workflow_id,
            status,
            commit_sha,
            created,
            started,
            stopped,
        });
    }
    Some(out)
}

fn parse_digits_u32(bytes: &[u8]) -> Option<u32> {
    let mut v = 0u32;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v * 10 + (b - b'0') as u32;
    }
    Some(v)
}

/// Parses an RFC 3339 timestamp (`Z`, fractional seconds, or `±HH:MM` / `±HHMM`) to Unix seconds.
fn parse_rfc3339_unix(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 20
        || b[4] != b'-'
        || b[7] != b'-'
        || !matches!(b[10], b'T' | b't')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let year = parse_digits_u32(&b[0..4])? as i64;
    let month = parse_digits_u32(&b[5..7])?;
    let day = parse_digits_u32(&b[8..10])?;
    let hour = parse_digits_u32(&b[11..13])?;
    let min = parse_digits_u32(&b[14..16])?;
    let sec = parse_digits_u32(&b[17..19])?;

    let is_leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap => 29,
        2 => 28,
        _ => return None,
    };
    if day == 0 || day > max_day || hour > 23 || min > 59 || sec > 60 {
        return None;
    }

    let mut pos = 19;
    if b.get(pos) == Some(&b'.') {
        pos += 1;
        let frac = b[pos..].iter().take_while(|c| c.is_ascii_digit()).count();
        if frac == 0 {
            return None;
        }
        pos += frac;
    }

    let offset_secs = match &b[pos..] {
        [b'Z'] | [b'z'] => 0i64,
        [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] | [sign @ (b'+' | b'-'), h1, h2, m1, m2] => {
            let oh = parse_digits_u32(&[*h1, *h2])?;
            let om = parse_digits_u32(&[*m1, *m2])?;
            if oh > 23 || om > 59 {
                return None;
            }
            let mag = (oh as i64) * 3600 + (om as i64) * 60;
            if *sign == b'+' {
                mag
            } else {
                -mag
            }
        }
        _ => return None,
    };

    // Howard Hinnant's civil-to-days formula.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + (doe as i64) - 719468;
    Some(days * 86_400 + (hour as i64) * 3600 + (min as i64) * 60 + (sec as i64) - offset_secs)
}

/// The program: settings and the work.
pub struct Wait {
    s: Settings,
    conf: String,
    timeout: String,
    poll: Duration,
    now_override: Option<i64>,
}

impl Wait {
    fn repo(&self) -> &str {
        self.s.get("FLEET_REPO")
    }
    fn api(&self) -> &str {
        self.s.get("FLEET_FORGE_API")
    }
    fn published_url(&self) -> &str {
        self.s.get("FLEET_PUBLISHED_URL")
    }
    fn state_dir(&self) -> &str {
        self.s.get("FLEET_STATE_DIR")
    }
    fn lock_root(&self) -> &str {
        self.s.get("FLEET_LOCK_ROOT")
    }
    fn train_hosts(&self) -> &str {
        self.s.get("FLEET_TRAIN_HOSTS")
    }
    fn gate_context(&self) -> &str {
        self.s.get("FLEET_GATE_CONTEXT")
    }
    fn ci_workflow(&self) -> &str {
        self.s.get("FLEET_CI_WORKFLOW")
    }
    fn current_time(&self) -> i64 {
        self.now_override.unwrap_or_else(now)
    }
    fn valid_workflow(&self) -> Res<&str> {
        self.need("CI_WORKFLOW", "FLEET_CI_WORKFLOW")?;
        let wf = self.ci_workflow();
        if wf
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '&' | '?' | '#'))
        {
            return die(format!("bad workflow id '{wf}'"));
        }
        Ok(wf)
    }

    /// `need NAME`: a setting that must not be empty (the message names the old variable, as before).
    fn need(&self, var: &str, name: &str) -> Res<()> {
        if self.s.get(name).is_empty() {
            return die(format!(
                "setting {var} is empty (environment or {})",
                self.conf
            ));
        }
        Ok(())
    }

    fn git(&self, args: &[&str]) -> Command {
        let mut c = Command::new("git");
        c.arg("-C").arg(self.repo()).args(args);
        c
    }

    fn fetch(&self) {
        let _ = self
            .git(&["fetch", "-q"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    /// Refuses short or unknown shas.
    fn fullsha(&self, sha: &str) -> Res<()> {
        if !is_full_sha(sha) {
            return die(format!("need a full 40-char SHA, got '{sha}'"));
        }
        self.fetch();
        let known = self
            .git(&["rev-parse", "--verify", "-q", &format!("{sha}^{{commit}}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !known {
            return die(format!(
                "commit {sha} does not exist in {} (misquoted?)",
                self.repo()
            ));
        }
        Ok(())
    }

    fn includes(&self, ancestor: &str, descendant: &str) -> bool {
        self.fetch();
        self.git(&["merge-base", "--is-ancestor", ancestor, descendant])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    fn dest_ok(&self, dest: &str) -> Res<()> {
        if dest.starts_with("root@") {
            return die(format!("refusing a root login ({dest}): the converged record is world-readable, read it as an ordinary user"));
        }
        Ok(())
    }

    /// The ssh destination of a named host; never a root login.
    fn host_dest(&self, name: &str) -> Res<String> {
        let var = format!("FLEET_HOST_{name}");
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return die(format!("bad host name '{name}'"));
        }
        let dest = self.s.get(&var);
        if dest.is_empty() {
            return die(format!(
                "no setting {var} (the ssh destination of host '{name}')"
            ));
        }
        self.dest_ok(dest)?;
        Ok(dest.to_string())
    }

    /// The `sourceRevision` of a host's converged record, read with an ordinary login. A root destination is refused with a message and
    /// reads as nothing (the old function died inside a command substitution).
    fn rev_of(&self, dest: &str) -> String {
        if let Err(Die(msg)) = self.dest_ok(dest) {
            eprintln!("fleet-wait: {msg}");
            return String::new();
        }
        let remote = format!(
            "jq -r .sourceRevision {}/converged-nixos.json",
            self.state_dir()
        );
        capture(
            Command::new("ssh").args([
                "-n",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                dest,
                &remote,
            ]),
            true,
        )
        .1
    }

    /// The decoded payload of the signed release pointer: empty when anything on the way fails (a pipeline of curl, jq and base64).
    fn pub_json(&self) -> String {
        let (_, body) = capture(
            Command::new("curl").args(["-q", "-fsS", "--max-time", "20", self.published_url()]),
            true,
        );
        let payload = match serde_json::from_str::<Value>(&body) {
            Ok(Value::Object(m)) => jq_r(m.get("payload").unwrap_or(&Value::Null)),
            Ok(Value::Null) => "null".to_string(),
            _ => return String::new(),
        };
        let compact: String = payload.chars().filter(|c| !c.is_whitespace()).collect();
        match base64::engine::general_purpose::STANDARD.decode(compact) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(_) => String::new(),
        }
    }

    /// The revisions of the pointer, sorted and unique; empty when it cannot be read.
    fn pub_revs(&self) -> Vec<String> {
        let Ok(doc) = serde_json::from_str::<Value>(&self.pub_json()) else {
            return Vec::new();
        };
        let mut revs = Vec::new();
        collect_revisions(&doc, &mut revs);
        revs.sort_by(jq_cmp);
        revs.dedup();
        revs.iter().map(jq_r).collect()
    }

    /// `.publishedAt` of the pointer; an error when the payload is not JSON, empty when there is none.
    fn pub_time(&self) -> Result<String, ()> {
        let json = self.pub_json();
        if json.trim().is_empty() {
            return Ok(String::new());
        }
        match serde_json::from_str::<Value>(&json) {
            Ok(Value::Object(m)) => Ok(jq_r(m.get("publishedAt").unwrap_or(&Value::Null))),
            Ok(Value::Null) => Ok("null".to_string()),
            _ => Err(()),
        }
    }

    /// One GET of the forge API; the token goes to curl on stdin, never into argv. `None`: the token command or curl failed.
    fn forge_get(&self, path: &str) -> Option<String> {
        let cmd = self.s.get_or("FLEET_FORGE_TOKEN_CMD", ":");
        let (ok, tok) = capture(Command::new("bash").arg("-c").arg(cmd), true);
        if !ok {
            return None;
        }
        let url = format!("{}/{}", self.api(), path);
        let mut c = Command::new("curl");
        if tok.is_empty() {
            c.args(["-q", "-fsS", "--max-time", "30", &url]);
            let (ok, body) = capture(&mut c, true);
            return ok.then_some(body);
        }
        c.args(["-q", "-K", "-", "-fsS", "--max-time", "30", &url])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = c.spawn().ok()?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = writeln!(stdin, "header = \"Authorization: token {tok}\"");
        }
        let out = child.wait_with_output().ok()?;
        out.status.success().then(|| {
            String::from_utf8_lossy(&out.stdout)
                .trim_end_matches('\n')
                .to_string()
        })
    }

    /// The state of a context for a sha: success, failure, error, pending or none. An error when the answer is not what `jq` can read.
    fn status_of(&self, sha: &str, ctx: &str) -> Result<String, ()> {
        let body = self
            .forge_get(&format!("commits/{sha}/statuses?limit=50"))
            .unwrap_or_default();
        if body.trim().is_empty() {
            return Ok(String::new());
        }
        let doc: Value = serde_json::from_str(&body).map_err(|_| ())?;
        let items: Vec<&Value> = match &doc {
            Value::Array(a) => a.iter().collect(),
            Value::Object(m) => m.values().collect(),
            _ => return Err(()),
        };
        for item in items {
            let context = match item {
                Value::Object(m) => m.get("context").unwrap_or(&Value::Null),
                Value::Null => &Value::Null,
                _ => return Err(()),
            };
            if matches!(context, Value::String(s) if s == ctx) {
                return Ok(match item.get("status") {
                    None | Some(Value::Null) | Some(Value::Bool(false)) => "none".to_string(),
                    Some(v) => jq_r(v),
                });
            }
        }
        Ok("none".to_string())
    }

    /// Bounded Forgejo Actions run listing (`page=1&limit=<n>` with `1 <= limit <= 100`).
    fn runs(&self, query: &str, limit: usize) -> Option<Vec<WorkflowRun>> {
        if limit == 0 || limit > 100 {
            return None;
        }
        let path = if query.is_empty() {
            format!("actions/runs?page=1&limit={limit}")
        } else {
            format!("actions/runs?{query}&page=1&limit={limit}")
        };
        let body = self.forge_get(&path)?;
        parse_workflow_runs(&body)
    }

    fn ci_report(&self, wf: &str) -> i32 {
        let Some(ok_runs) = self.runs(&format!("workflow_id={wf}&status=success"), 1) else {
            eprintln!("ci: runs API unreadable");
            return 1;
        };
        let Some(cancelled_runs) = self.runs(&format!("workflow_id={wf}&status=cancelled"), 30)
        else {
            eprintln!("ci: runs API unreadable");
            return 1;
        };
        let Some(waiting_runs) = self.runs("status=waiting", 100) else {
            eprintln!("ci: runs API unreadable");
            return 1;
        };

        let mut seen = BTreeSet::new();
        let all: Vec<WorkflowRun> = ok_runs
            .into_iter()
            .chain(cancelled_runs)
            .chain(waiting_runs)
            .filter(|r| seen.insert(r.id))
            .collect();

        let ok = all
            .iter()
            .find(|r| r.workflow_id == wf && r.status == "success");
        let ok_line = match ok {
            Some(r) => {
                let (Some(started), Some(stopped)) = (
                    parse_rfc3339_unix(&r.started),
                    parse_rfc3339_unix(&r.stopped),
                ) else {
                    eprintln!("ci: runs API unreadable");
                    return 1;
                };
                format!(
                    "last {wf} success: {} {}s at {}",
                    r.commit_sha,
                    stopped - started,
                    r.stopped
                )
            }
            None => format!("last {wf} success: none"),
        };

        let cancelled = all
            .iter()
            .filter(|r| {
                r.workflow_id == wf && r.status == "cancelled" && ok.is_none_or(|o| r.id > o.id)
            })
            .count();

        let waiting: Vec<&WorkflowRun> = all.iter().filter(|r| r.status == "waiting").collect();
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for r in &waiting {
            *counts.entry(r.workflow_id.as_str()).or_insert(0) += 1;
        }
        let waiting_line = if counts.is_empty() {
            "waiting per workflow: none".to_string()
        } else {
            let parts: Vec<String> = counts.iter().map(|(k, v)| format!("{k}={v}")).collect();
            format!("waiting per workflow: {}", parts.join(" "))
        };

        let oldest = waiting.iter().copied().min_by(|a, b| {
            match (
                parse_rfc3339_unix(&a.created),
                parse_rfc3339_unix(&b.created),
            ) {
                (Some(ta), Some(tb)) => ta.cmp(&tb).then_with(|| a.created.cmp(&b.created)),
                _ => a.created.cmp(&b.created),
            }
        });
        let oldest_line = match oldest {
            Some(o) => {
                let Some(ts) = parse_rfc3339_unix(&o.created) else {
                    eprintln!("ci: runs API unreadable");
                    return 1;
                };
                let age = self.current_time() - ts;
                format!("oldest waiting: {} run {} age {age}s", o.workflow_id, o.id)
            }
            None => "oldest waiting: none".to_string(),
        };

        println!("{ok_line}");
        println!("{wf} cancelled since then: {cancelled}");
        println!("{waiting_line}");
        println!("{oldest_line}");
        0
    }

    fn c_ci_green(&self, wf: &str, after: Option<&str>) -> Check {
        let Some(runs) = self.runs(&format!("workflow_id={wf}&status=success"), 10) else {
            return Check::Keep;
        };
        for run in runs {
            if run.workflow_id != wf || run.status != "success" {
                continue;
            }
            match after {
                None => {
                    println!("ci-green: {wf} succeeded on {}", run.commit_sha);
                    return Check::Done;
                }
                Some(a) => {
                    if is_full_sha(&run.commit_sha) && self.includes(a, &run.commit_sha) {
                        println!(
                            "ci-green: {wf} succeeded on {} (contains {a})",
                            run.commit_sha
                        );
                        return Check::Done;
                    }
                }
            }
        }
        Check::Keep
    }

    fn wait_loop(&self, mut check: impl FnMut() -> Check) -> i32 {
        let timeout: i64 = self.timeout.parse().unwrap_or(0);
        let end = now() + timeout;
        loop {
            match check() {
                Check::Done => return 0,
                Check::Fail => return 1,
                Check::Keep => {}
            }
            if now() >= end {
                eprintln!("fleet-wait: timeout after {}s", self.timeout);
                return 1;
            }
            std::thread::sleep(self.poll);
        }
    }

    fn c_landed(&self, sha: &str) -> Check {
        let _ = self
            .git(&["fetch", "-q", "origin"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if self
            .git(&["merge-base", "--is-ancestor", sha, "origin/main"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        {
            println!("landed: {sha} is part of main");
            return Check::Done;
        }
        let (_, refs) = capture(
            &mut self.git(&[
                "for-each-ref",
                "--format=%(objectname)",
                "refs/remotes/origin/queue-rejected/",
            ]),
            false,
        );
        if refs.lines().any(|l| l == sha) {
            eprintln!("REJECTED: {sha} is queue-rejected (see the commit status 'queue' on it)");
            return Check::Fail;
        }
        println!("waiting: {sha} is not on main yet");
        Check::Keep
    }

    fn c_converged(&self, name: &str, dest: &str, sha: &str) -> Check {
        let r = self.rev_of(dest);
        if !is_full_sha(&r) {
            eprintln!("{name} rev unreadable");
            return Check::Keep;
        }
        if self.includes(sha, &r) {
            println!("converged: {name} runs {r} which includes {sha}");
            return Check::Done;
        }
        Check::Keep
    }

    fn c_published(&self, sha: &str) -> Check {
        for line in self.pub_revs().iter().flat_map(|l| l.split_whitespace()) {
            if is_full_sha(line) && self.includes(sha, line) {
                println!("published: {line} includes {sha}");
                return Check::Done;
            }
        }
        Check::Keep
    }

    fn c_trained(&self, sha: &str) -> Check {
        let mut behind = String::new();
        for d in self.train_hosts().split_whitespace() {
            let r = self.rev_of(d);
            if !is_full_sha(&r) {
                eprintln!("{d} record unreadable");
                return Check::Keep;
            }
            if !self.includes(sha, &r) {
                behind.push(' ');
                behind.push_str(d);
            }
        }
        if behind.is_empty() {
            println!("trained: every train host runs a commit that includes {sha}");
            return Check::Done;
        }
        eprintln!("not yet on{behind}");
        Check::Keep
    }

    fn owner_text(dir: &Path) -> String {
        std::fs::read(dir.join("owner"))
            .map(|b| String::from_utf8_lossy(&b).replace('\n', " "))
            .unwrap_or_default()
    }

    fn c_lock(&self, lock: &str) -> Check {
        let dir = Path::new(lock);
        if !dir.is_dir() {
            println!("lock-free: {lock} is gone");
            return Check::Done;
        }
        eprintln!("lock held: {}", Self::owner_text(dir));
        Check::Keep
    }

    fn c_gate(&self, sha: &str, ctx: &str) -> Check {
        match self.status_of(sha, ctx) {
            Err(()) => {
                eprintln!("status query failed");
                Check::Keep
            }
            Ok(s) => match s.as_str() {
                "success" => {
                    println!("gate: {ctx} success on {sha}");
                    Check::Done
                }
                "failure" | "error" => {
                    eprintln!("gate: {ctx} is {s} on {sha}");
                    Check::Fail
                }
                _ => Check::Keep,
            },
        }
    }

    fn status(&self) -> i32 {
        for var in self.s.names_with_prefix("FLEET_HOST_") {
            let r = self.rev_of(self.s.get(&var));
            let r = if r.is_empty() {
                "unreadable".to_string()
            } else {
                r
            };
            println!("{} converged: {r}", &var["FLEET_HOST_".len()..]);
        }
        if !self.published_url().is_empty() {
            let time = self.pub_time().unwrap_or_else(|_| "unreadable".to_string());
            let revs: String = self.pub_revs().iter().map(|r| format!("{r} ")).collect();
            println!("published: {time} revs: {revs}");
        }
        if !self.train_hosts().is_empty() {
            let mut line = String::new();
            for d in self.train_hosts().split_whitespace() {
                let cut: Vec<String> = self
                    .rev_of(d)
                    .lines()
                    .map(|l| l.chars().take(12).collect())
                    .collect();
                line.push_str(&format!("{d}={} ", cut.join("\n")));
            }
            println!("train hosts: {}", line.trim_end_matches('\n'));
        }
        if !self.lock_root().is_empty() {
            let mut names: Vec<String> = std::fs::read_dir(self.lock_root())
                .map(|rd| {
                    rd.filter_map(|e| e.ok())
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .filter(|n| !n.starts_with('.'))
                        .collect()
                })
                .unwrap_or_default();
            names.sort();
            for n in names {
                let dir = Path::new(self.lock_root()).join(&n);
                if dir.is_dir() {
                    println!("lock {n}: HELD {}", Self::owner_text(&dir));
                }
            }
        }
        self.fetch();
        let (_, head) = capture(&mut self.git(&["rev-parse", "origin/main"]), false);
        let gate = if self.api().is_empty() {
            "unreadable".to_string()
        } else {
            if self.gate_context().is_empty() {
                "unreadable (FLEET_GATE_CONTEXT is empty)".to_string()
            } else {
                self.status_of(&head, self.gate_context())
                    .unwrap_or_else(|_| "unreadable".to_string())
            }
        };
        println!("origin/main: {head} gate: {gate}");
        0
    }

    fn run(&self, cmd: &str, args: &[String]) -> Result<i32, Stop> {
        let arg = |i: usize| args.get(i).map(String::as_str).unwrap_or("");
        if matches!(
            cmd,
            "landed" | "published" | "trained" | "gate" | "status" | "converged" | "ci-green"
        ) {
            self.need("REPO", "FLEET_REPO")?;
        }
        match cmd {
            "landed" => {
                self.fullsha(arg(0))?;
                Ok(self.wait_loop(|| self.c_landed(arg(0))))
            }
            "converged" => {
                if arg(0).is_empty() {
                    return Err(Stop::Usage);
                }
                let dest = self.host_dest(arg(0))?;
                self.need("STATE_DIR", "FLEET_STATE_DIR")?;
                self.fullsha(arg(1))?;
                Ok(self.wait_loop(|| self.c_converged(arg(0), &dest, arg(1))))
            }
            "published" => {
                self.need("PUBLISHED_URL", "FLEET_PUBLISHED_URL")?;
                self.fullsha(arg(0))?;
                Ok(self.wait_loop(|| self.c_published(arg(0))))
            }
            "trained" => {
                self.need("TRAIN_HOSTS", "FLEET_TRAIN_HOSTS")?;
                self.need("STATE_DIR", "FLEET_STATE_DIR")?;
                // a root login is refused here, once, and not found out at every poll until the timeout
                for d in self.train_hosts().split_whitespace() {
                    self.dest_ok(d)?;
                }
                self.fullsha(arg(0))?;
                Ok(self.wait_loop(|| self.c_trained(arg(0))))
            }
            "lock-free" => {
                if arg(0).is_empty()
                    || !arg(0)
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
                {
                    return Err(Stop::Usage);
                }
                self.need("LOCK_ROOT", "FLEET_LOCK_ROOT")?;
                let lock = format!("{}/{}", self.lock_root(), arg(0));
                Ok(self.wait_loop(|| self.c_lock(&lock)))
            }
            "gate" => {
                self.need("API", "FLEET_FORGE_API")?;
                let ctx = if args.len() > 1 && !arg(1).is_empty() {
                    arg(1).to_string()
                } else {
                    self.need("GATE_CONTEXT", "FLEET_GATE_CONTEXT")?;
                    self.gate_context().to_string()
                };
                self.fullsha(arg(0))?;
                Ok(self.wait_loop(|| self.c_gate(arg(0), &ctx)))
            }
            "status" => {
                let hosts = !self.s.names_with_prefix("FLEET_HOST_").is_empty()
                    || !self.train_hosts().is_empty();
                if hosts {
                    self.need("STATE_DIR", "FLEET_STATE_DIR")?;
                }
                Ok(self.status())
            }
            "ci" => {
                if !args.is_empty() {
                    return Err(Stop::Usage);
                }
                self.need("API", "FLEET_FORGE_API")?;
                let wf = self.valid_workflow()?.to_string();
                Ok(self.ci_report(&wf))
            }
            "ci-green" => {
                self.need("API", "FLEET_FORGE_API")?;
                let wf = self.valid_workflow()?.to_string();
                let after = match args {
                    [] => None,
                    [flag, sha] if flag == "--after" => {
                        self.fullsha(sha)?;
                        Some(sha.as_str())
                    }
                    _ => return Err(Stop::Usage),
                };
                Ok(self.wait_loop(|| self.c_ci_green(&wf, after)))
            }
            _ => Err(Stop::Usage),
        }
    }
}

/// The program: `args` are the arguments after the program name (`fleet-wait ...`, or `cida wait ...`). Returns the exit code.
pub fn main_with(args: &[String]) -> i32 {
    let mut s = Settings::from_env();
    let conf = match s.get("FLEET_WAIT_CONFIG") {
        "" => {
            let base = match s.get("XDG_CONFIG_HOME") {
                "" => format!("{}/.config", s.get("HOME")),
                x => x.to_string(),
            };
            format!("{base}/fleet-wait/config")
        }
        c => c.to_string(),
    };
    if Path::new(&conf).is_file() {
        let text = match std::fs::read_to_string(&conf) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("fleet-wait: cannot read {conf}: {e}");
                return 2;
            }
        };
        if let Err(e) = s.apply_file(&text) {
            eprintln!("fleet-wait: {conf}: {e}");
            return 2;
        }
    }
    let mut timeout = s.get_or("FLEET_TIMEOUT", "7200").to_string();
    let poll_text = s.get_or("FLEET_POLL", "45").to_string();
    let mut rest = args;
    if rest.first().map(String::as_str) == Some("--timeout") {
        match rest.get(1) {
            Some(t) if !t.is_empty() => timeout = t.clone(),
            _ => {
                eprintln!("fleet-wait: --timeout needs seconds");
                return 2;
            }
        }
        rest = &rest[2..];
    }
    let Some(cmd) = rest.first().filter(|c| !c.is_empty()) else {
        eprint!("{}", usage_text(&timeout, s.get("FLEET_GATE_CONTEXT")));
        return 2;
    };
    if timeout.parse::<i64>().is_err() {
        eprintln!("fleet-wait: the timeout '{timeout}' is not a number of seconds");
        return 2;
    }
    let Some(poll) = poll_text
        .parse::<f64>()
        .ok()
        .filter(|p| p.is_finite() && *p >= 0.0)
    else {
        eprintln!("fleet-wait: FLEET_POLL '{poll_text}' is not a number of seconds");
        return 2;
    };
    let now_override = match s.get("FLEET_NOW") {
        "" => None,
        t => match t.parse::<i64>() {
            Ok(v) => Some(v),
            Err(_) => {
                eprintln!("fleet-wait: FLEET_NOW '{t}' is not a Unix timestamp");
                return 2;
            }
        },
    };
    let w = Wait {
        s,
        conf,
        timeout: timeout.clone(),
        poll: Duration::from_secs_f64(poll),
        now_override,
    };
    match w.run(cmd, &rest[1..]) {
        Ok(code) => code,
        Err(Stop::Die(Die(msg))) => {
            eprintln!("fleet-wait: {msg}");
            2
        }
        Err(Stop::Usage) => {
            eprint!("{}", usage_text(&timeout, w.gate_context()));
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rfc3339_utc_offsets_and_leap_days() {
        assert_eq!(parse_rfc3339_unix("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339_unix("1970-01-01t00:00:00z"), Some(0));
        assert_eq!(parse_rfc3339_unix("2024-02-29T12:34:56Z"), Some(1709210096));
        assert_eq!(
            parse_rfc3339_unix("2024-02-29T12:34:56.789Z"),
            Some(1709210096)
        );
        assert_eq!(
            parse_rfc3339_unix("2024-02-29T14:34:56+02:00"),
            Some(1709210096)
        );
        assert_eq!(
            parse_rfc3339_unix("2024-02-29T07:34:56-05:00"),
            Some(1709210096)
        );
        assert_eq!(
            parse_rfc3339_unix("2024-02-29T12:34:56+0000"),
            Some(1709210096)
        );
        assert_eq!(parse_rfc3339_unix("2000-02-29T00:00:00Z"), Some(951782400));
        assert_eq!(parse_rfc3339_unix("2016-12-31T23:59:60Z"), Some(1483228800));
    }

    #[test]
    fn rejects_invalid_rfc3339_inputs() {
        for bad in [
            "",
            "2023-02-29T00:00:00Z",
            "2100-02-29T00:00:00Z",
            "2024-13-01T00:00:00Z",
            "2024-00-01T00:00:00Z",
            "2024-04-31T00:00:00Z",
            "2024-01-01T24:00:00Z",
            "2024-01-01T00:60:00Z",
            "2024-01-01T00:00:61Z",
            "2024-01-01T00:00:00",
            "2024-01-01T00:00:00.Z",
            "2024-01-01T00:00:00+24:00",
            "2024-01-01T00:00:00+00:60",
            "2024-01-01T00:00:00Z trailing",
            "2024-01-01 00:00:00Z",
        ] {
            assert_eq!(parse_rfc3339_unix(bad), None, "should reject {bad:?}");
        }
    }

    #[test]
    fn parses_workflow_runs_and_head_sha_fallback() {
        let body = r#"{
            "workflow_runs": [
                {
                    "id": 10,
                    "workflow_id": "ci.yml",
                    "status": "success",
                    "commit_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "created": "2026-01-01T00:00:00Z",
                    "started": "2026-01-01T00:01:00Z",
                    "stopped": "2026-01-01T00:03:05Z"
                },
                {
                    "id": 11,
                    "workflow_id": "ci.yml",
                    "status": "waiting",
                    "head_sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                }
            ]
        }"#;
        let runs = parse_workflow_runs(body).expect("valid runs");
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].id, 10);
        assert_eq!(runs[0].commit_sha, "a".repeat(40));
        assert_eq!(runs[0].started, "2026-01-01T00:01:00Z");
        assert_eq!(runs[0].stopped, "2026-01-01T00:03:05Z");
        assert_eq!(runs[1].id, 11);
        assert_eq!(runs[1].commit_sha, "b".repeat(40));
        assert_eq!(runs[1].created, "");

        assert_eq!(parse_workflow_runs(r#"{"workflow_runs":[]}"#), Some(vec![]));
        assert_eq!(parse_workflow_runs(r#"{}"#), None);
        assert_eq!(parse_workflow_runs(r#"{"workflow_runs":null}"#), None);
        assert_eq!(parse_workflow_runs("not json"), None);
    }
}
