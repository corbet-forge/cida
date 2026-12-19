//! `cida push` and `cida main-push`: put commits into the push queue of a repository, and optionally wait for the landing.
//!
//! The port of `queue-push` and `queue-main-push`: the same argument grammar, the same texts, the same guards, the same
//! verification of a push error against what the forge holds (O185). Git stays a process.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Where the final success line of a push goes: stdout for `push`, stderr for `main-push` (the old script ran queue-push with `>&2`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sink {
    Stdout,
    Stderr,
}

/// A word of a lane or a topic: `[A-Za-z0-9][A-Za-z0-9._-]*`.
pub fn valid_word(s: &str) -> bool {
    let mut it = s.chars();
    matches!(it.next(), Some(c) if c.is_ascii_alphanumeric())
        && it.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn say(msg: &str) {
    eprintln!("queue-push: {msg}");
}

/// A git invocation whose stdout is captured, with stderr inherited. `None` when git could not be started.
fn git_capture(args: &[&str], quiet: bool) -> Option<(i32, String)> {
    let mut c = Command::new("git");
    c.args(args).stdin(Stdio::null()).stdout(Stdio::piped());
    c.stderr(if quiet {
        Stdio::null()
    } else {
        Stdio::inherit()
    });
    let out = c.output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout)
        .trim_end_matches('\n')
        .to_string();
    Some((out.status.code().unwrap_or(128), text))
}

fn git_ok(args: &[&str]) -> bool {
    Command::new("git")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// A `git fetch` that may not outlive `limit`: `None` when it did not finish in time (it is killed), else whether it succeeded.
fn git_fetch_within(args: &[&str], limit: Duration) -> Option<bool> {
    let mut child = Command::new("git")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status.success()),
            Ok(None) => {}
            Err(_) => return Some(false),
        }
        if started.elapsed() >= limit {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The sha origin holds for REF (empty: no such ref); `None` when origin cannot be asked.
fn remote_tip(refname: &str) -> Option<String> {
    let (code, out) = git_capture(&["ls-remote", "origin", refname], false)?;
    if code != 0 {
        return None;
    }
    for line in out.lines() {
        let mut f = line.split('\t');
        let (sha, name) = (f.next().unwrap_or(""), f.next());
        if name == Some(refname) {
            return Some(sha.to_string());
        }
    }
    Some(String::new())
}

/// One repeat after the backoff: the line that dropped the push may still be stalled.
fn ask_tip(refname: &str, backoff: Duration) -> Option<String> {
    remote_tip(refname).or_else(|| {
        std::thread::sleep(backoff);
        remote_tip(refname)
    })
}

/// The backoff in seconds from `QUEUE_PUSH_BACKOFF` (default 3).
pub fn backoff_from_env() -> Duration {
    let v = std::env::var("QUEUE_PUSH_BACKOFF").ok();
    let secs = v
        .as_deref()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s >= 0.0)
        .unwrap_or(3.0);
    Duration::from_secs_f64(secs)
}

fn announce(sink: Sink, line: &str) {
    match sink {
        Sink::Stdout => {
            let _ = writeln!(std::io::stdout(), "{line}");
        }
        Sink::Stderr => {
            let _ = writeln!(std::io::stderr(), "{line}");
        }
    }
}

/// `git push --force origin <sha>:<ref>`, its stdout following `sink` like the old script's.
fn git_push(sha: &str, refname: &str, sink: Sink) -> bool {
    let mut c = Command::new("git");
    c.args(["push", "--force", "origin", &format!("{sha}:{refname}")])
        .stdin(Stdio::null());
    if sink == Sink::Stderr {
        match std::io::stderr().lock_dup() {
            Some(s) => {
                c.stdout(s);
            }
            None => {
                c.stdout(Stdio::null());
            }
        }
    }
    c.status().map(|s| s.success()).unwrap_or(false)
}

/// A duplicate of this process's stderr as a child's stdout.
trait DupStderr {
    fn lock_dup(&self) -> Option<Stdio>;
}

impl DupStderr for std::io::Stderr {
    fn lock_dup(&self) -> Option<Stdio> {
        use std::os::fd::AsFd;
        self.as_fd().try_clone_to_owned().ok().map(Stdio::from)
    }
}

/// The exit code of `queue-push <lane> <topic> [REV]`.
pub fn queue_push(lane: &str, topic: &str, rev: &str, sink: Sink, backoff: Duration) -> i32 {
    if !(valid_word(lane) && valid_word(topic)) {
        eprintln!("queue-push: lane and topic are [A-Za-z0-9._-] words");
        return 2;
    }
    let sha = match git_capture(
        &["rev-parse", "--verify", &format!("{rev}^{{commit}}")],
        false,
    ) {
        Some((0, s)) => s,
        Some((code, _)) => return code,
        None => return 127,
    };
    let refname = format!("refs/heads/queue/{lane}/{topic}");

    // Two guards against the same slip: a conflicted rebase leaves HEAD on main and pushes a ref that carries nothing of yours.
    for dir in ["rebase-merge", "rebase-apply"] {
        let path = git_capture(&["rev-parse", "--git-path", dir], true)
            .map(|(_, p)| p)
            .unwrap_or_default();
        if !path.is_empty() && Path::new(&path).is_dir() {
            eprintln!("queue-push: a rebase is still in progress in this checkout: finish or abort it first, nothing was pushed");
            return 2;
        }
    }
    if git_ok(&[
        "rev-parse",
        "--verify",
        "--quiet",
        "refs/remotes/origin/main",
    ]) {
        let range = format!("refs/remotes/origin/main..{sha}");
        if git_capture(&["rev-list", "--count", &range], false).map(|(_, n)| n)
            == Some("0".to_string())
        {
            eprintln!("queue-push: {sha} has no commit ahead of origin/main (already in main, or a rebase dropped your commits): nothing was pushed");
            return 2;
        }
    }

    // A push error is not the end of the story (O185): after any push error the forge is asked what it holds.
    //   the pushed sha -> the push landed; the value from before the push -> it did not arrive: retry once after the backoff;
    //   anything else (another sha, or the forge cannot be asked) -> a real error.
    let old = ask_tip(&refname, backoff).unwrap_or_else(|| "?".to_string());
    for attempt in 1..=2 {
        if git_push(&sha, &refname, sink) {
            break;
        }
        let Some(tip) = ask_tip(&refname, backoff) else {
            say(&format!("the push failed and origin cannot be asked what it holds for {refname} (git ls-remote failed): the outcome is unknown, check with: git ls-remote origin {refname}"));
            return 1;
        };
        if tip == sha {
            say(&format!("git reported an error but origin holds {sha} for {refname}: the push landed (verified with git ls-remote)"));
            break;
        }
        if tip != old {
            let tip_text = if tip.is_empty() {
                "no ref"
            } else {
                tip.as_str()
            };
            let old_text = if old.is_empty() {
                "absent"
            } else {
                old.as_str()
            };
            say(&format!("the push failed and origin holds {tip_text} for {refname}, neither the pushed {sha} nor the value from before the push ({old_text}): a real error"));
            return 1;
        }
        let old_text = if old.is_empty() {
            "absent"
        } else {
            old.as_str()
        };
        if attempt == 2 {
            say(&format!("the push failed twice and {refname} on origin is unchanged ({old_text}): a real error"));
            return 1;
        }
        say(&format!("the push did not arrive ({refname} on origin is still {old_text}): retrying once in {}s", backoff_text(backoff)));
        std::thread::sleep(backoff);
    }
    announce(
        sink,
        &format!("queue-push: {sha} is queued as queue/{lane}/{topic}"),
    );
    0
}

/// The backoff as the old script printed it: the text of the setting (`3`, `0`, `0.5`).
fn backoff_text(d: Duration) -> String {
    let s = d.as_secs_f64();
    if s.fract() == 0.0 {
        format!("{}", s as u64)
    } else {
        format!("{s}")
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The exit code of `queue-main-push <rev> <lane> <topic> [--wait SECONDS]`; `poll` is the pause between looks (20 s in the program).
pub fn queue_main_push(
    rev: &str,
    lane: &str,
    topic: &str,
    wait: u64,
    backoff: Duration,
    poll: Duration,
) -> i32 {
    let sha = match git_capture(
        &["rev-parse", "--verify", &format!("{rev}^{{commit}}")],
        false,
    ) {
        Some((0, s)) => s,
        Some((code, _)) => return code,
        None => return 127,
    };
    let code = queue_push(lane, topic, &sha, Sink::Stderr, backoff);
    if code != 0 {
        return code;
    }
    if wait == 0 {
        return 0;
    }
    let end = now().saturating_add(wait);
    let rejected_ref = format!("refs/remotes/origin/queue-rejected/{lane}/{topic}");
    while now() < end {
        // Two fetches, not one: the old script asked for both refs in one command, and git refuses the whole command when the
        // queue-rejected ref does not exist (the usual case), so origin/main was never updated and --wait could not see a landing.
        let spec = format!("+refs/heads/queue-rejected/{lane}/{topic}:{rejected_ref}");
        // a fetch may not outlive the wait: a hung one ends it with a failure
        for args in [
            &[
                "fetch",
                "-q",
                "origin",
                "+refs/heads/main:refs/remotes/origin/main",
            ][..],
            &["fetch", "-q", "origin", &spec][..],
        ] {
            let left = Duration::from_secs(end.saturating_sub(now()).max(1));
            if git_fetch_within(args, left).is_none() {
                eprintln!("queue-main-push: git fetch did not finish within the wait of {wait}s: the wait ends, {sha} is not known to be on main");
                return 1;
            }
        }
        if git_ok(&[
            "merge-base",
            "--is-ancestor",
            &sha,
            "refs/remotes/origin/main",
        ]) {
            eprintln!("queue-main-push: {sha} is part of main");
            return 0;
        }
        let held = git_capture(&["rev-parse", "-q", "--verify", &rejected_ref], true)
            .map(|(_, s)| s)
            .unwrap_or_default();
        if held == sha {
            eprintln!("queue-main-push: {sha} was rejected by the queue (queue-rejected/{lane}/{topic}; see the status 'queue' on it)");
            return 1;
        }
        std::thread::sleep(poll);
    }
    eprintln!("queue-main-push: {sha} is not on main after {wait}s");
    2
}

/// `cida push <lane> <topic> [REV]`: the arguments after the subcommand.
pub fn push_main(args: &[String]) -> i32 {
    let (Some(lane), Some(topic)) = (
        args.first().filter(|s| !s.is_empty()),
        args.get(1).filter(|s| !s.is_empty()),
    ) else {
        eprintln!("usage: cida push <lane> <topic> [REV]");
        return 2;
    };
    let rev = args
        .get(2)
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("HEAD");
    queue_push(lane, topic, rev, Sink::Stdout, backoff_from_env())
}

/// `cida main-push <rev> <lane> <topic> [--wait SECONDS]`: the arguments after the subcommand.
pub fn main_push_main(args: &[String]) -> i32 {
    let usage = "usage: cida main-push <rev> <lane> <topic> [--wait SECONDS]";
    let (Some(rev), Some(lane), Some(topic)) = (
        args.first().filter(|s| !s.is_empty()),
        args.get(1).filter(|s| !s.is_empty()),
        args.get(2).filter(|s| !s.is_empty()),
    ) else {
        eprintln!("{usage}");
        return 2;
    };
    let mut wait = 0;
    if args.get(3).map(String::as_str) == Some("--wait") {
        match args.get(4).and_then(|s| s.parse::<u64>().ok()) {
            Some(n) => wait = n,
            None => {
                eprintln!("cida main-push: --wait needs seconds");
                return 2;
            }
        }
    }
    queue_main_push(
        rev,
        lane,
        topic,
        wait,
        backoff_from_env(),
        Duration::from_secs(20),
    )
}
