//! Build output, which can be made again, and the processes that use a folder.

use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use super::folder::{self, WorkJson};
use super::judge::{absolutize_text, has_entries, Git, LONG};
use super::{parse_args, resolve, usage_err};

/// The bytes a folder takes and when something in it was last written. No symlink is
/// followed.
pub(crate) fn measure(path: &Path) -> (u64, i64) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return (0, 0);
    };
    let mut total = (meta.blocks() * 512, meta.mtime());
    if meta.is_dir() {
        for entry in fs::read_dir(path).into_iter().flatten().flatten() {
            let (bytes, written) = measure(&entry.path());
            total = (total.0 + bytes, total.1.max(written));
        }
    }
    total
}

/// When a file below `path` was last written, for the age of a workspace. Folders do not
/// count, and of a `.git` only the log of HEAD does: the sweep's own fetch and judgement
/// write the rest, and drop-build changes folders. What cannot be read counts as new.
pub(crate) fn last_written(path: &Path) -> i64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.mtime();
    }
    if path.ends_with(".git") {
        return fs::symlink_metadata(path.join("logs/HEAD")).map_or(0, |log| log.mtime());
    }
    let Ok(entries) = fs::read_dir(path) else {
        return i64::MAX;
    };
    entries
        .map(|entry| entry.map_or(i64::MAX, |entry| last_written(&entry.path())))
        .max()
        .unwrap_or(0)
}

/// One of our own processes that uses `folder`: its cwd or executable lies inside; with
/// `named`, also one whose `CARGO_TARGET_DIR` or command line names it. An error when
/// the processes cannot be seen.
pub(crate) fn user_of(folder: &Path, named: bool) -> Result<Option<u32>, String> {
    let cannot = |e| format!("cannot see the running processes: {e}");
    let own = fs::metadata("/proc/self").map_err(cannot)?.uid();
    // A process may name the folder as given or with its symlinks resolved.
    let given = absolutize_text(folder);
    let folder = folder.canonicalize().map_err(cannot)?;
    let texts = [&given, &folder].map(|path| path.as_os_str().as_bytes());
    let names = |word: &[u8]| {
        let has = |text: &[u8]| word.windows(text.len()).any(|part| part == text);
        texts.into_iter().any(has)
    };
    for entry in fs::read_dir("/proc").map_err(cannot)?.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
            continue;
        };
        if pid == std::process::id() || !entry.metadata().is_ok_and(|m| m.uid() == own) {
            continue;
        }
        let link = |name: &str| fs::read_link(entry.path().join(name)).ok();
        let cwd = link("cwd");
        let inside = |path: &PathBuf| path.starts_with(&folder);
        let mut uses = cwd.iter().chain(link("exe").iter()).any(inside);
        if named && !uses {
            let words = |name: &str| fs::read(entry.path().join(name)).unwrap_or_default();
            uses = words("cmdline").split(|byte| *byte == 0).any(names);
            let target = words("environ");
            let mut target = target
                .split(|byte| *byte == 0)
                .filter_map(|var| var.strip_prefix(b"CARGO_TARGET_DIR="));
            uses |= target.any(|value| {
                let value = Path::new(std::ffi::OsStr::from_bytes(value));
                let at = cwd.clone().unwrap_or_default().join(value);
                inside(&at.canonicalize().unwrap_or_else(|_| absolutize_text(&at)))
            });
        }
        if uses {
            return Ok(Some(pid));
        }
    }
    Ok(None)
}

/// The folders from `folder` down that say they are build output.
fn tagged(folder: &Path, found: &mut Vec<PathBuf>) {
    if !folder::is_real_dir(folder) {
        return;
    }
    let tags = [".rustc_info.json", "CACHEDIR.TAG"];
    if tags.iter().any(|tag| folder.join(tag).is_file()) {
        found.push(folder.to_path_buf());
        return;
    }
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        tagged(&entry.path(), found);
    }
}

/// The workspace's `target/`, and every tagged folder of its clones that git ignores.
fn outputs(folder: &Path, work: &WorkJson) -> Result<Vec<PathBuf>, String> {
    let mut found = Vec::new();
    let target = folder.join("target");
    if folder::is_real_dir(&target) && has_entries(&target)? {
        found.push(target);
    }
    for clone in &work.clones {
        let git = Git::open(folder, &clone.dir, Instant::now() + LONG)?;
        let ignored = git.run(&[
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
        ])?;
        let dir = folder.join("src").join(&clone.dir);
        for entry in ignored.split_terminator('\0') {
            if let Some(entry) = entry.strip_suffix('/') {
                tagged(&dir.join(entry), &mut found);
            }
        }
    }
    Ok(found)
}

pub(crate) struct Output {
    pub path: PathBuf,
    /// The bytes freed, or why it stays.
    pub dropped: Result<u64, String>,
}

/// Delete the build output of a workspace; the caller holds its lock. With `cutoff`,
/// only what was last written before it.
pub(crate) fn drop_outputs(
    root: &Path,
    folder: &Path,
    work: &WorkJson,
    cutoff: Option<i64>,
    dry_run: bool,
) -> Result<Vec<Output>, String> {
    let mut done = Vec::new();
    for path in outputs(folder, work)? {
        let (bytes, written) = measure(&path);
        if cutoff.is_some_and(|cutoff| written > cutoff) {
            continue;
        }
        let dropped = match user_of(&path, true)? {
            Some(pid) => Err(format!("process {pid} uses it")),
            None if dry_run => Ok(bytes),
            None => folder::delete(root, &path).map(|()| bytes),
        };
        // The workspace keeps its `target/`.
        if path == folder.join("target") {
            let _ = fs::create_dir(&path);
        }
        done.push(Output { path, dropped });
    }
    Ok(done)
}

pub(crate) fn cmd_drop_build(root: &Path, args: &[String]) -> i32 {
    let parsed = match parse_args(args, &[], &[]) {
        Ok(parsed) if parsed.positional.len() <= 1 => parsed,
        Ok(_) => return usage_err("drop-build", "at most one workspace may be named"),
        Err(why) => return usage_err("drop-build", &why),
    };
    let arg = parsed.positional.first().map(String::as_str);
    let name = match resolve(root, "drop-build", arg) {
        Ok(name) => name,
        Err(code) => return code,
    };
    let dir = root.join(&name);
    let dropped = folder::is_real_dir(&dir)
        .then(|| folder::hold(&dir))
        .flatten()
        .ok_or_else(|| format!("no workspace '{name}', or it is in use by another call"))
        .and_then(|_held| {
            let work = folder::read_work_json(&dir)
                .ok_or_else(|| format!("'{name}' holds no complete work.json"))?;
            drop_outputs(root, &dir, &work, None, false)
        });
    match dropped {
        Ok(done) => {
            for Output { path, dropped } in done {
                match dropped {
                    Ok(bytes) => println!("dropped {} ({bytes} bytes)", path.display()),
                    Err(why) => println!("skipped {}: {why}", path.display()),
                }
            }
            0
        }
        Err(why) => {
            eprintln!("cida work drop-build: {why}");
            1
        }
    }
}
