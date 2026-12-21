//! A question put to an executor command ("landed?", "kept?"): exit 0 is yes, 1 is no, anything
//! else (also a timeout) means the answer is not known.

use rustix::process::{kill_process_group, Pid, Signal};
use std::os::unix::process::CommandExt as _;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Yes,
    No,
    Unknown,
}

pub fn ask(argv: &[String], env: &[(String, String)], timeout: Duration) -> Answer {
    let Some((program, args)) = argv.split_first() else {
        return Answer::Unknown;
    };
    let child = Command::new(program)
        .args(args)
        .env_remove(super::FORGE_TOKEN)
        .env_remove(super::FORGE_TOKEN_CMD)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .process_group(0)
        .spawn();
    let Ok(mut child) = child else {
        return Answer::Unknown;
    };
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return match status.code() {
                    Some(0) => Answer::Yes,
                    Some(1) => Answer::No,
                    _ => Answer::Unknown,
                }
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            _ => {
                if let Some(group) = i32::try_from(child.id()).ok().and_then(Pid::from_raw) {
                    let _ = kill_process_group(group, Signal::KILL);
                }
                let _ = child.wait();
                return Answer::Unknown;
            }
        }
    }
}
