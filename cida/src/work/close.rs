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
use super::judge::{absolutize_text, Git, State, LONG};
use super::{parse_args, usage_err, TRY_AGAIN};

/// Why a close ends without deleting: the exit code and what to say.
struct Refused(i32, String);

impl From<String> for Refused {
    fn from(why: String) -> Refused {
        Refused(1, why)
    }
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

/// Is everything still on main? Says what is not.
fn judged_again(folder: &Path, name: &str) -> Result<(), String> {
    let state = Git::open(folder, Instant::now() + LONG)?.judge()?;
    if !state.is_clear() {
        report_open(name, &state);
        return Err(format!("'{name}' changed while it was closed; it stays"));
    }
    Ok(())
}

/// Give the folder the name that says it may be deleted unjudged, then delete it.
fn remove(root: &Path, from: &Path, name: &str) -> Result<(), String> {
    let deleting = root.join(format!("{DELETING}{name}"));
    folder::rename_to_free(root, from, &deleting)?;
    folder::delete(root, &deleting)
}

fn close(root: &Path, name: &str, give_up: Option<&str>) -> Result<String, Refused> {
    let dir = root.join(name);
    if !folder::is_real_dir(&dir) {
        return Err(format!("no workspace '{name}' (a symlink is none)").into());
    }
    let _held = folder::hold(&dir).ok_or_else(|| format!("'{name}' is being closed already"))?;
    let work: WorkJson = folder::read_work_json(&dir)
        .ok_or_else(|| format!("'{name}' holds no complete work.json; refusing to delete it"))?;
    let git = Git::open(&dir, Instant::now() + LONG)?;
    let (tip, verdict, from) = match give_up {
        Some(reason) => {
            let tip = git.id("HEAD^{commit}").unwrap_or(work.base_commit.clone());
            (tip, format!("given up: {reason}"), dir)
        }
        None => {
            git.fetch(&work.repository)
                .map_err(|why| Refused(TRY_AGAIN, format!("main cannot be fetched: {why}")))?;
            let state = Git::open(&dir, Instant::now() + LONG)?.judge()?;
            if !state.is_clear() {
                report_open(name, &state);
                return Err(format!("'{name}' stays").into());
            }
            let closing = root.join(format!("{CLOSING}{name}"));
            folder::rename_to_free(root, &dir, &closing)?;
            if let Err(why) = judged_again(&closing, name) {
                restore(root, &closing, &dir);
                return Err(why.into());
            }
            (state.tip, "landed".to_string(), closing)
        }
    };
    remove(root, &from, name)?;
    folder::log_closed(root, name, Some(&work), &tip, &verdict);
    Ok(verdict)
}

/// Fetch main and judge a folder an interrupted close left; its tip when all is there.
fn proved(folder: &Path, work: &WorkJson) -> Option<String> {
    let open = || Git::open(folder, Instant::now() + LONG).ok();
    open()?.fetch(&work.repository).ok()?;
    let state = open()?.judge().ok()?;
    state.is_clear().then_some(state.tip)
}

/// Look once at what interrupted closes left, skipping what another call holds: a
/// `.deleting-` folder is deleted; a `.closing-` one is deleted when it is proved on a
/// freshly fetched main, else renamed back. Returns the names that are now closed.
pub(crate) fn finish_leftovers(root: &Path) -> Vec<String> {
    let mut closed = Vec::new();
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        let file = entry.file_name().to_string_lossy().into_owned();
        let (deleting, name) = match (file.strip_prefix(DELETING), file.strip_prefix(CLOSING)) {
            (Some(name), _) => (true, name),
            (_, Some(name)) => (false, name),
            _ => continue,
        };
        let moved = root.join(&file);
        if !folder::valid_name(name) || !folder::is_real_dir(&moved) {
            continue;
        }
        let Some(_held) = folder::hold(&moved) else {
            continue;
        };
        let work = folder::read_work_json(&moved);
        let (tip, verdict, gone) = if deleting {
            let gone = folder::delete(root, &moved);
            ("-".to_string(), "deleted later", gone)
        } else if let Some(tip) = work.as_ref().and_then(|work| proved(&moved, work)) {
            (tip, "landed", remove(root, &moved, name))
        } else {
            restore(root, &moved, &root.join(name));
            continue;
        };
        if gone.is_ok() {
            folder::log_closed(root, name, work.as_ref(), &tip, verdict);
            closed.push(name.to_string());
        }
    }
    closed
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
    let is_path = arg.is_none_or(|arg| arg.contains('/') || arg == ".");
    let name = if is_path {
        name_from_path(root, arg.unwrap_or("."))
    } else {
        arg.filter(|arg| folder::valid_name(arg))
            .map(str::to_string)
    };
    let Some(name) = name else {
        if !is_path {
            return usage_err("close", "invalid workspace name");
        }
        eprintln!(
            "cida work close: no workspace under {} holds that path",
            root.display()
        );
        return 1;
    };
    let finished = finish_leftovers(root);
    if finished.contains(&name) && !folder::lexists(&root.join(&name)) {
        eprintln!(
            "cida work close: '{name}' is already closed (an interrupted close was finished)"
        );
        return 1;
    }
    match close(root, &name, give_up) {
        Ok(verdict) => {
            println!("closed {name}: {verdict}");
            0
        }
        Err(Refused(code, why)) => {
            eprintln!("cida work close: {why}");
            code
        }
    }
}
