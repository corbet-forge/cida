//! `cida work`: a workspace is opened and closed by the same hand, so no clone is
//! forgotten.
//!
//! A workspace is `<root>/<name>/` holding `src/<repository>/` (the clones), `tmp/`,
//! `target/`, `keep/` and a complete `work.json`. There is no state beside the folders: a folder's name says
//! whether it is being opened or closed, and `closed.log` says what was closed.

mod close;
mod folder;
mod judge;
mod open;
mod output;
mod sweep;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use folder::WorkJson;
use judge::{absolutize_text, judge, LONG};

const USAGE: &str = "\
usage: cida work [--root <dir>] <command> ...
  open <git-url>... [--name <n>] [--owner <o>] [--task <text>]
      clone main of each into a new workspace and print the path of each clone
  add <git-url> [--in <name>]
      add a clone to an open workspace
  close [<name>|<path>] [--give-up <reason>]
      delete a workspace; without --give-up only when nothing is left open in it
  drop-build [<name>|<path>]
      delete the build output of a workspace, which stays open
  sweep [--unused <duration>] [--dry-run] [--json]
      finish interrupted closes and list the rest; with --unused (as in 30m, 12h,
      7d) close what is all on main and was opened and last written longer ago,
      and drop build output not written that long
  list [--owner <o>] [--json]
      one line per open workspace
  remind --owner <o>
      one line for a hook at the end of a turn, or nothing; always exit 0";

const TRY_AGAIN: i32 = 75;

pub fn work_main(args: &[String]) -> i32 {
    // `remind` never fails, also with a bad command line.
    let remind = args.iter().any(|arg| arg == "remind");
    let mut rest = args.to_vec();
    let mut root = None;
    while let Some(at) = rest
        .iter()
        .position(|arg| arg == "--root" || arg.starts_with("--root="))
    {
        let word = rest.remove(at);
        root = match word.strip_prefix("--root=") {
            Some(value) => Some(value.to_string()),
            None => (at < rest.len()).then(|| rest.remove(at)),
        };
        if root.as_deref().is_none_or(str::is_empty) {
            return if remind {
                0
            } else {
                usage_err("", "--root requires a value")
            };
        }
    }
    let root = root_path(root);
    if rest.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("{USAGE}");
        return 0;
    }
    let Some((command, tail)) = rest.split_first() else {
        eprintln!("{USAGE}");
        return 2;
    };
    match command.as_str() {
        "open" => open::cmd_open(&root, tail),
        "add" => open::cmd_add(&root, tail),
        "close" => close::cmd_close(&root, tail),
        "drop-build" => output::cmd_drop_build(&root, tail),
        "sweep" => sweep::cmd_sweep(&root, tail),
        "list" => cmd_list(&root, tail),
        "remind" => cmd_remind(&root, tail),
        "help" => {
            println!("{USAGE}");
            0
        }
        other => usage_err("", &format!("unknown subcommand '{other}'")),
    }
}

fn env_value(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

fn root_path(flag: Option<String>) -> PathBuf {
    if let Some(dir) = flag.or_else(|| env_value("CIDA_WORKSPACES")) {
        return dir.into();
    }
    let state = env_value("XDG_STATE_HOME").map(PathBuf::from);
    state
        .unwrap_or_else(|| {
            PathBuf::from(env_value("HOME").unwrap_or_default()).join(".local/state")
        })
        .join("cida/workspaces")
}

fn default_owner() -> String {
    if let Some(owner) = env_value("CIDA_OWNER") {
        return owner;
    }
    let login = env_value("USER").or_else(|| env_value("LOGNAME"));
    let host = fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    format!("{}@{}", login.as_deref().unwrap_or("unknown"), host.trim())
}

struct Parsed {
    positional: Vec<String>,
    /// Flags with their values; a switch has an empty one.
    flags: Vec<(String, String)>,
}

impl Parsed {
    fn value(&self, flag: &str) -> Option<&str> {
        let found = self.flags.iter().rev().find(|(name, _)| name == flag);
        found.map(|(_, value)| value.as_str())
    }
}

fn parse_args(args: &[String], values: &[&str], switches: &[&str]) -> Result<Parsed, String> {
    let mut parsed = Parsed {
        positional: Vec::new(),
        flags: Vec::new(),
    };
    let mut words = args.iter();
    while let Some(word) = words.next() {
        let (name, inline) = match word.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name, Some(value)),
            _ => (word.as_str(), None),
        };
        if values.contains(&name) {
            let value = inline.or_else(|| words.next().map(String::as_str));
            let value = value.ok_or_else(|| format!("{name} requires a value"))?;
            parsed.flags.push((name.to_string(), value.to_string()));
        } else if switches.contains(&word.as_str()) {
            parsed.flags.push((word.clone(), String::new()));
        } else if word.starts_with('-') && word.len() > 1 {
            return Err(format!("unknown flag '{word}'"));
        } else {
            parsed.positional.push(word.clone());
        }
    }
    Ok(parsed)
}

fn usage_err(command: &str, why: &str) -> i32 {
    eprintln!("cida work {command}: {why}\n{USAGE}");
    2
}

/// The workspace name a path lies in, by text alone.
fn name_from_path(root: &Path, arg: &str) -> Option<String> {
    let mut root = absolutize_text(root);
    // The current folder comes without symlinks, so the root is compared without too.
    if arg == "." {
        root = root.canonicalize().unwrap_or(root);
    }
    let path = absolutize_text(Path::new(arg));
    let first = path.strip_prefix(&root).ok()?.iter().next()?.to_str()?;
    folder::valid_name(first).then(|| first.to_string())
}

/// The workspace a command line names: a name, a path, or else the current folder. The
/// error is the exit code.
fn resolve(root: &Path, command: &str, arg: Option<&str>) -> Result<String, i32> {
    match arg {
        Some(name) if !name.contains('/') && name != "." => {
            if !folder::valid_name(name) {
                return Err(usage_err(command, "invalid workspace name"));
            }
            Ok(name.to_string())
        }
        _ => name_from_path(root, arg.unwrap_or(".")).ok_or_else(|| {
            eprintln!(
                "cida work {command}: no workspace under {} holds that path",
                root.display()
            );
            1
        }),
    }
}

/// The workspaces of the root by their `work.json` alone, oldest first.
fn workspaces(root: &Path, owner: Option<&str>) -> Vec<(String, WorkJson)> {
    let entries = fs::read_dir(root).into_iter().flatten().flatten();
    let mut found: Vec<(String, WorkJson)> = entries
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| folder::valid_name(name) && folder::is_real_dir(&root.join(name)))
        .filter_map(|name| Some((folder::read_work_json(&root.join(&name))?, name)))
        .filter(|(work, _)| owner.is_none_or(|owner| owner == work.owner))
        .map(|(work, name)| (name, work))
        .collect();
    found.sort_by(|a, b| (a.1.opened_at_epoch, &a.0).cmp(&(b.1.opened_at_epoch, &b.0)));
    found
}

fn state_word(folder: &Path, work: &WorkJson, deadline: Instant) -> Result<String, String> {
    Ok(judge(folder, work, None, deadline)?.word())
}

fn age(opened: i64) -> String {
    let secs = (crate::ledger::current_epoch() - opened).max(0);
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..86400 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86400),
    }
}

fn cmd_list(root: &Path, args: &[String]) -> i32 {
    let parsed = match parse_args(args, &["--owner"], &["--json"]) {
        Ok(parsed) if parsed.positional.is_empty() => parsed,
        Ok(_) => return usage_err("list", "no argument is taken"),
        Err(why) => return usage_err("list", &why),
    };
    let mut found = workspaces(root, parsed.value("--owner").map(str::trim));
    found.sort_by(|a, b| a.0.cmp(&b.0));
    let deadline = Instant::now() + LONG;
    let mut items = Vec::new();
    for (name, work) in found {
        let dir = root.join(&name);
        let state =
            state_word(&dir, &work, deadline).unwrap_or_else(|why| format!("unreadable: {why}"));
        let state = state.replace(char::is_control, " ");
        let age = age(work.opened_at_epoch);
        let clones: Vec<&str> = work.clones.iter().map(|c| c.repository.as_str()).collect();
        if parsed.value("--json").is_none() {
            let clones = clones.join(",");
            println!("{name}\t{clones}\t{}\t{age}\t{state}", work.owner);
            continue;
        }
        items.push(serde_json::json!({
            "name": name, "repositories": clones, "owner": work.owner, "task": work.task,
            "opened_at": work.opened_at, "opened_at_epoch": work.opened_at_epoch,
            "age": age, "state": state, "path": dir.display().to_string(),
        }));
    }
    if parsed.value("--json").is_some() {
        println!("{:#}", serde_json::Value::Array(items));
    }
    0
}

/// The owner's five oldest from `work.json` alone, then git: two seconds in all, one
/// line of at most 300 characters. A state not known by then is left out.
fn cmd_remind(root: &Path, args: &[String]) -> i32 {
    let deadline = Instant::now() + Duration::from_secs(2);
    let owner = parse_args(args, &["--owner"], &[]).ok();
    let owner = owner.and_then(|parsed| parsed.value("--owner").map(|o| o.trim().to_string()));
    let owner = owner.filter(|owner| !owner.is_empty());
    let owner = owner.unwrap_or_else(default_owner);
    let known: Vec<(String, String)> = workspaces(root, Some(&owner))
        .into_iter()
        .take(5)
        .filter_map(|(name, work)| {
            let word = state_word(&root.join(&name), &work, deadline).ok()?;
            Some((name, word))
        })
        .collect();
    let (noun, close) = match known.as_slice() {
        [] => return 0,
        [(name, _)] => ("workspace", name.as_str()),
        _ => ("workspaces", "<name>"),
    };
    let suffix = format!("; close with: cida work close {close}");
    let mut line = format!("cida work: {} {noun} open: ", known.len());
    for (at, (name, word)) in known.iter().enumerate() {
        let part = format!("{}{name} ({word})", if at == 0 { "" } else { ", " });
        // Room is kept for " (+4 more)".
        if line.chars().count() + part.chars().count() + suffix.chars().count() > 290 {
            line += &format!(" (+{} more)", known.len() - at);
            break;
        }
        line += &part;
    }
    let line: String = (line + &suffix).chars().take(300).collect();
    println!("{line}");
    0
}
