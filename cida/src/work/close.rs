//! `close` and what an interrupted close left behind.
//!
//! Lock the workspace folder, fetch main, judge, rename to `.closing-<name>`, judge
//! again, rename to `.deleting-<name>`, delete, write the log line. `--give-up` judges
//! nothing and renames straight to `.deleting-<name>`. A folder is deleted only by the
//! call that holds its lock.

use std::fs;
use std::path::Path;
use std::time::Instant;

use super::folder::{self, WorkJson, CLOSING, DELETING};
use super::judge::{self, Git, State, LONG};
use super::output::measure;
use super::{parse_args, resolve, usage_err, TRY_AGAIN};

/// Why a close ends without deleting.
pub(crate) enum Refused {
    /// Main cannot be fetched.
    Fetch(String),
    /// There is work in it.
    Open(Box<State>),
    /// Work turned up while it was closed.
    Changed(Box<State>),
    /// A process of ours runs inside.
    Busy(String),
    Other(String),
}

impl From<String> for Refused {
    fn from(why: String) -> Refused {
        Refused::Other(why)
    }
}

fn report_open(name: &str, state: &State) {
    eprintln!("cida work close: '{name}' is still open:");
    if !state.dirty.is_empty() {
        eprintln!("  uncommitted changes:");
        for line in &state.dirty {
            eprintln!("    {line}");
        }
    }
    if state.stash > 0 {
        eprintln!("  stash: {} stash entries", state.stash);
    }
    for reason in &state.unproved {
        eprintln!("  {reason}");
    }
    for (at, commits) in &state.open {
        eprintln!("  {at} has {commits} commits not on main");
    }
}

/// Give a folder its name back, or say where it is.
fn restore(root: &Path, moved: &Path, dir: &Path) {
    if let Err(why) = folder::rename_to_free(root, moved, dir) {
        eprintln!("cida work: the folder is at {}: {why}", moved.display());
    }
}

/// Give the folder the name that says it may be deleted unjudged, then delete it.
fn remove(root: &Path, from: &Path, name: &str) -> Result<(), String> {
    let deleting = root.join(format!("{DELETING}{name}"));
    folder::rename_to_free(root, from, &deleting)?;
    folder::delete(root, &deleting)
}

/// Fetch main and judge. `Ok` when the whole workspace is proved, with the tags asked
/// for.
pub(crate) fn check(folder: &Path, work: &WorkJson) -> Result<(State, Vec<String>), Refused> {
    let mut tags = Vec::new();
    for clone in &work.clones {
        let fetched = Git::open(folder, &clone.dir, Instant::now() + LONG)?
            .fetch(&clone.repository)
            .map_err(|why| Refused::Fetch(format!("{}: {why}", clone.dir)))?;
        tags.push(fetched);
    }
    let state = judge::judge(folder, work, Some(&tags), Instant::now() + LONG)?;
    if !state.is_clear() {
        return Err(Refused::Open(Box::new(state)));
    }
    Ok((state, tags))
}

/// HEAD of each clone for the log of a give-up; no git runs in a clone that is unsafe.
fn heads(folder: &Path, work: &WorkJson) -> Result<Vec<String>, String> {
    let head = |clone: &folder::Source| {
        let git = Git::open(folder, &clone.dir, Instant::now() + LONG)?;
        let head = git.id("HEAD^{commit}");
        Ok(head.unwrap_or_else(|_| clone.base_commit.clone()))
    };
    work.clones.iter().map(head).collect()
}

/// Close one workspace: proved on main and empty of anything else, or given up.
pub(crate) fn close(root: &Path, name: &str, give_up: Option<&str>) -> Result<String, Refused> {
    let dir = root.join(name);
    if !folder::is_real_dir(&dir) {
        return Err(format!("no workspace '{name}' (a symlink is none)").into());
    }
    let _held = folder::hold(&dir).ok_or_else(|| format!("'{name}' is in use by another call"))?;
    close_held(root, name, give_up, &|| Ok(()))
}

/// `close` for a caller that holds the workspace. `last_look` can still keep it,
/// directly before the rename.
pub(crate) fn close_held(
    root: &Path,
    name: &str,
    give_up: Option<&str>,
    last_look: &dyn Fn() -> Result<(), Refused>,
) -> Result<String, Refused> {
    let dir = root.join(name);
    let work: WorkJson = folder::read_work_json(&dir)
        .ok_or_else(|| format!("'{name}' holds no complete work.json; refusing to delete it"))?;
    let (tips, verdict, from) = match give_up {
        Some(reason) => (heads(&dir, &work)?, format!("given up: {reason}"), dir),
        None => {
            let (state, tags) = check(&dir, &work)?;
            last_look()?;
            let closing = root.join(format!("{CLOSING}{name}"));
            folder::rename_to_free(root, &dir, &closing)?;
            // Judged again, now that nobody finds the folder under its name.
            let again = judge::judge(&closing, &work, Some(&tags), Instant::now() + LONG);
            if !matches!(&again, Ok(state) if state.is_clear()) {
                restore(root, &closing, &dir);
                return Err(Refused::Changed(Box::new(again?)));
            }
            (state.tips, "landed".to_string(), closing)
        }
    };
    remove(root, &from, name)?;
    folder::log_closed(root, name, Some(&work), &tips, &verdict);
    Ok(verdict)
}

/// A workspace whose interrupted close is now finished.
pub(crate) struct Finished {
    pub name: String,
    pub owner: String,
    pub bytes: u64,
}

/// Look once at what interrupted closes left, skipping what another call holds: a
/// `.deleting-` folder is deleted; a `.closing-` one is deleted when it is proved on a
/// freshly fetched main, else renamed back.
pub(crate) fn finish_leftovers(root: &Path) -> Vec<Finished> {
    let mut closed = Vec::new();
    for (moved, name, deleting) in leftovers(root) {
        let Some(_held) = folder::hold(&moved) else {
            continue;
        };
        let work = folder::read_work_json(&moved);
        let bytes = measure(&moved).0;
        let (tips, verdict, gone) = if deleting {
            (Vec::new(), "deleted later", folder::delete(root, &moved))
        } else if let Some((state, _)) = work.as_ref().and_then(|work| check(&moved, work).ok()) {
            (state.tips, "landed", remove(root, &moved, &name))
        } else {
            restore(root, &moved, &root.join(&name));
            continue;
        };
        if gone.is_ok() {
            folder::log_closed(root, &name, work.as_ref(), &tips, verdict);
            let owner = work.map_or_else(|| "-".to_string(), |work| work.owner);
            closed.push(Finished { name, owner, bytes });
        }
    }
    closed
}

/// The folders an interrupted close left: path, name, and whether it was being deleted.
pub(crate) fn leftovers(root: &Path) -> Vec<(std::path::PathBuf, String, bool)> {
    let mut found = Vec::new();
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        let file = entry.file_name().to_string_lossy().into_owned();
        let (deleting, name) = match (file.strip_prefix(DELETING), file.strip_prefix(CLOSING)) {
            (Some(name), _) => (true, name),
            (_, Some(name)) => (false, name),
            _ => continue,
        };
        if folder::valid_name(name) && folder::is_real_dir(&entry.path()) {
            found.push((entry.path(), name.to_string(), deleting));
        }
    }
    found
}

pub(crate) fn cmd_close(root: &Path, args: &[String]) -> i32 {
    let parsed = match parse_args(args, &["--give-up"], &[]) {
        Ok(parsed) if parsed.positional.len() <= 1 => parsed,
        Ok(_) => return usage_err("close", "at most one workspace may be named"),
        Err(why) => return usage_err("close", &why),
    };
    let give_up = parsed.value("--give-up").map(str::trim);
    if give_up == Some("") {
        return usage_err("close", "--give-up requires a reason that is not empty");
    }
    let arg = parsed.positional.first().map(String::as_str);
    let name = match resolve(root, "close", arg) {
        Ok(name) => name,
        Err(code) => return code,
    };
    let finished = finish_leftovers(root);
    if finished.iter().any(|done| done.name == name) && !folder::lexists(&root.join(&name)) {
        eprintln!(
            "cida work close: '{name}' is already closed (an interrupted close was finished)"
        );
        return 1;
    }
    let (code, why) = match close(root, &name, give_up) {
        Ok(verdict) => {
            println!("closed {name}: {verdict}");
            return 0;
        }
        Err(Refused::Fetch(why)) => (TRY_AGAIN, format!("main cannot be fetched: {why}")),
        Err(Refused::Open(state)) => {
            report_open(&name, &state);
            (1, format!("'{name}' stays"))
        }
        Err(Refused::Changed(state)) => {
            report_open(&name, &state);
            (1, format!("'{name}' changed while it was closed; it stays"))
        }
        Err(Refused::Busy(why) | Refused::Other(why)) => (1, why),
    };
    eprintln!("cida work close: {why}");
    code
}
