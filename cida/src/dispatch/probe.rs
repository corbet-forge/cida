//! A question put to an executor command ("landed?", "kept?"): exit 0 is yes, 1 is no, anything
//! else (also a timeout) means the answer is not known.

use rustix::process::{kill_process_group, Pid, Signal};
use std::io::{Read as _, Write as _};
use std::os::unix::process::CommandExt as _;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Yes,
    No,
    Unknown,
}

pub fn ask(argv: &[String], env: &[(String, String)], timeout: Duration) -> Answer {
    match run(argv, env, None, Stdio::null(), timeout) {
        Some((Some(0), _)) => Answer::Yes,
        Some((Some(1), _)) => Answer::No,
        _ => Answer::Unknown,
    }
}

/// A question answered by one short line on stdout and exit 0. `token` goes in on stdin.
pub fn line(
    argv: &[String],
    env: &[(String, String)],
    token: Option<&str>,
    timeout: Duration,
) -> Option<String> {
    let (code, mut child) = run(argv, env, token, Stdio::piped(), timeout)?;
    if code != Some(0) {
        return None;
    }
    let mut said = String::new();
    // The line fits the pipe, so the program could end before it was read.
    child
        .stdout
        .take()?
        .take(200)
        .read_to_string(&mut said)
        .ok()?;
    let said = said.trim().to_string();
    (!said.is_empty()).then_some(said)
}

fn run(
    argv: &[String],
    env: &[(String, String)],
    token: Option<&str>,
    stdout: Stdio,
    timeout: Duration,
) -> Option<(Option<i32>, Child)> {
    let (program, args) = argv.split_first()?;
    let mut command = Command::new(program);
    command
        .args(args)
        .env_remove(super::FORGE_TOKEN)
        .env_remove(super::FORGE_TOKEN_CMD)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(if token.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(stdout)
        .process_group(0);
    if token.is_some() {
        command.env("CIDA_FORGE_TOKEN_STDIN", "1");
    }
    let mut child = command.spawn().ok()?;
    if let (Some(token), Some(mut input)) = (token, child.stdin.take()) {
        // A short line into an empty pipe: it cannot block.
        let _ = input.write_all(format!("{token}\n").as_bytes());
    }
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some((status.code(), child)),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            _ => {
                if let Some(group) = i32::try_from(child.id()).ok().and_then(Pid::from_raw) {
                    let _ = kill_process_group(group, Signal::KILL);
                }
                let _ = child.wait();
                return None;
            }
        }
    }
}
