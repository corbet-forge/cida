//! `cida work`: a workspace is opened and closed by the same hand, so no clone is
//! forgotten.
//!
//! A workspace is `<root>/<name>/` holding `src/` (the clone), `tmp/`, `target/` and a
//! complete `work.json`. There is no state beside the folders: a folder's name says
//! whether it is being opened or closed, and `closed.log` says what was closed.

mod close;
mod folder;
mod judge;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use folder::{WorkJson, CLOSING, DELETING, OPENING};
use judge::{absolutize_text, Git, LONG};

const USAGE: &str = "\
usage: cida work [--root <dir>] <open|close|list|remind> ...
  open <git-url> [--name <n>] [--owner <o>] [--task <text>] [--root <dir>]
      clone main into a new workspace and print the path of its src/
  close [<name>|<path>] [--give-up <reason>] [--root <dir>]
      delete a workspace; without --give-up only when nothing is left open in it
  list [--owner <o>] [--json] [--root <dir>]
      one line per open workspace
  remind --owner <o> [--root <dir>]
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
        "open" => cmd_open(&root, tail),
        "close" => close::cmd_close(&root, tail),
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

/// A name `valid_name` accepts, or empty when the url's base names nothing usable.
fn repo_base_name(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    let url = url.strip_suffix(".git").unwrap_or(url);
    let last = url.rsplit(['/', ':']).next().unwrap_or_default();
    let keep = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    let edge = |c: char| !c.is_ascii_alphanumeric();
    let cleaned: String = last
        .trim_matches(edge)
        .chars()
        .map(|c| if keep(c) { c } else { '-' })
        .take(48)
        .collect();
    let name = cleaned.trim_end_matches(edge);
    let usable = folder::valid_name(name) || name == "closed.log";
    if usable {
        name.to_string()
    } else {
        String::new()
    }
}

/// Take a free name and make `.opening-<name>`, all under the lock of the root.
fn claim(root: &Path, url: &str, explicit: Option<&str>) -> Result<(String, PathBuf), String> {
    let cannot = |e| format!("cannot write in {}: {e}", root.display());
    fs::create_dir_all(root).map_err(cannot)?;
    let _lock = folder::lock_root(root).map_err(cannot)?;
    let taken = |name: &str| {
        ["", OPENING, CLOSING, DELETING]
            .map(|prefix| root.join(format!("{prefix}{name}")))
            .into_iter()
            .find(|path| folder::lexists(path))
    };
    let name = match explicit {
        Some(name) => {
            if let Some(path) = taken(name) {
                return Err(format!(
                    "workspace '{name}' is already there: {}",
                    path.display()
                ));
            }
            name.to_string()
        }
        None => {
            let base = repo_base_name(url);
            let mut names = (1u32..).map(|n| format!("{base}-{n}"));
            names.find(|name| taken(name).is_none()).unwrap_or_default()
        }
    };
    let opening = root.join(format!("{OPENING}{name}"));
    fs::create_dir(&opening).map_err(cannot)?;
    Ok((name, opening))
}

/// The repository as `work.json` keeps it: a path relative to the caller is made
/// absolute, for git runs inside the workspace.
fn source_of(url: &str) -> String {
    let relative = url.starts_with("./")
        || url.starts_with("../")
        || (!url.contains(['/', ':']) && Path::new(url).is_dir());
    if relative {
        absolutize_text(Path::new(url)).display().to_string()
    } else {
        url.to_string()
    }
}

/// Clone main into `dir/src` and make the rest of the workspace. Returns the base.
fn build(dir: &Path, source: &str) -> Result<String, String> {
    for sub in ["tmp", "target"] {
        fs::create_dir(dir.join(sub)).map_err(|e| format!("cannot make {sub}/: {e}"))?;
    }
    let clone = [
        "clone",
        "-q",
        "--branch",
        "main",
        "--no-checkout",
        "--",
        source,
        "src",
    ];
    Git::new(dir, dir, Instant::now() + LONG)
        .run(&clone)
        .map_err(|why| format!("cannot clone {source} (main): {why}"))?;
    let git = Git::new(&dir.join("src"), dir, Instant::now() + LONG);
    git.run(&["checkout", "-q", "main"])?;
    git.id("HEAD^{commit}")
}

fn cmd_open(root: &Path, args: &[String]) -> i32 {
    let parsed = match parse_args(args, &["--name", "--owner", "--task"], &[]) {
        Ok(parsed) => parsed,
        Err(why) => return usage_err("open", &why),
    };
    let [url] = parsed.positional.as_slice() else {
        return usage_err("open", "a <git-url> is required");
    };
    if url.starts_with('-') || url.trim().is_empty() {
        return usage_err("open", &format!("'{url}' is not a git url"));
    }
    let explicit = parsed.value("--name");
    if explicit.is_some_and(|name| !folder::valid_name(name)) {
        return usage_err(
            "open",
            "invalid name (a letter or digit first, no '/' or '..')",
        );
    }
    if explicit.is_none() && repo_base_name(url).is_empty() {
        return usage_err("open", &format!("'{url}' has no repository name"));
    }
    close::finish_leftovers(root);
    let owner = parsed.value("--owner").map(str::trim);
    let owner = owner.filter(|owner| !owner.is_empty());
    let (name, opening) = match claim(root, url, explicit) {
        Ok(claimed) => claimed,
        Err(why) => {
            eprintln!("cida work open: {why}");
            return 1;
        }
    };
    let dir = root.join(&name);
    let source = source_of(url);
    let opened = build(&opening, &source).and_then(|base_commit| {
        let now = crate::ledger::current_epoch();
        let work = WorkJson {
            name: name.clone(),
            repository: source,
            owner: owner.map_or_else(default_owner, str::to_string),
            task: parsed.value("--task").unwrap_or_default().to_string(),
            opened_at: crate::admit::peaks::format_iso8601_utc(now),
            opened_at_epoch: now,
            base_commit,
        };
        let text = serde_json::to_string_pretty(&work).map_err(|e| e.to_string())?;
        fs::write(opening.join("work.json"), text + "\n")
            .map_err(|e| format!("cannot write work.json: {e}"))?;
        folder::rename_to_free(root, &opening, &dir)
    });
    if let Err(why) = opened {
        // This call made the folder, and it never had the workspace's name.
        let _ = fs::remove_dir_all(&opening);
        eprintln!("cida work open: {why}; nothing was left behind");
        return 1;
    }
    println!("{}", dir.join("src").display());
    0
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

fn state_word(folder: &Path, deadline: Instant) -> Result<String, String> {
    Ok(Git::open(folder, deadline)?.judge()?.word())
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
        let state = state_word(&dir, deadline).unwrap_or_else(|why| format!("unreadable: {why}"));
        let state = state.replace(char::is_control, " ");
        let age = age(work.opened_at_epoch);
        if parsed.value("--json").is_none() {
            println!(
                "{name}\t{}\t{}\t{age}\t{state}",
                work.repository, work.owner
            );
            continue;
        }
        items.push(serde_json::json!({
            "name": name, "repository": work.repository, "repo": work.repository,
            "owner": work.owner, "task": work.task, "opened_at": work.opened_at,
            "opened_at_epoch": work.opened_at_epoch, "age": age, "state": state,
            "status": state, "base_commit": work.base_commit,
            "path": dir.display().to_string(),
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
        .filter_map(|(name, _)| {
            let word = state_word(&root.join(&name), deadline).ok()?;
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
