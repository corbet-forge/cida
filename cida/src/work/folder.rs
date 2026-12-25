//! The folders in the workspace root: their names, their `work.json`, the two locks and
//! the deletion. A lock is a kernel lock and leaves no state: `<root>/.lock` (never
//! unlinked) guards the short steps that create or rename a name in the root; a lock on
//! a workspace folder itself says that one call is closing it.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};

use super::judge::is_full_id;

pub(crate) const OPENING: &str = ".opening-";
pub(crate) const CLOSING: &str = ".closing-";
pub(crate) const DELETING: &str = ".deleting-";

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct WorkJson {
    pub name: String,
    pub repository: String,
    pub owner: String,
    pub task: String,
    pub opened_at: String,
    pub opened_at_epoch: i64,
    pub base_commit: String,
}

/// The `work.json` of a folder, only when it is a plain file and complete.
pub(crate) fn read_work_json(dir: &Path) -> Option<WorkJson> {
    let file = dir.join("work.json");
    if !fs::symlink_metadata(&file).ok()?.is_file() {
        return None;
    }
    let work: WorkJson = serde_json::from_str(&fs::read_to_string(&file).ok()?).ok()?;
    let complete =
        !work.repository.is_empty() && !work.owner.is_empty() && is_full_id(&work.base_commit);
    complete.then_some(work)
}

/// A letter or digit first, so that no name is one of the control names of the root.
pub(crate) fn valid_name(name: &str) -> bool {
    name.starts_with(char::is_alphanumeric)
        && !name.contains(['/', '\\'])
        && !name.contains("..")
        && !name.contains(char::is_control)
        && name != "closed.log"
}

/// Something is at this path, also a symlink that leads nowhere.
pub(crate) fn lexists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

pub(crate) fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

fn nofollow(options: &mut OpenOptions, path: &Path) -> io::Result<File> {
    options
        .custom_flags(OFlags::NOFOLLOW.bits() as i32)
        .open(path)
}

/// Wait for the lock of the root. Never held over a clone, a fetch or a delete.
pub(crate) fn lock_root(root: &Path) -> io::Result<File> {
    let file = nofollow(
        OpenOptions::new().write(true).create(true),
        &root.join(".lock"),
    )?;
    file.lock()?;
    Ok(file)
}

/// Rename a folder to a name that nothing has, under the lock of the root.
pub(crate) fn rename_to_free(root: &Path, from: &Path, to: &Path) -> Result<(), String> {
    let _lock = lock_root(root).map_err(|e| format!("cannot lock {}: {e}", root.display()))?;
    if lexists(to) {
        return Err(format!("{} is already there", to.display()));
    }
    fs::rename(from, to).map_err(|e| format!("cannot rename to {}: {e}", to.display()))
}

/// Lock a workspace folder without waiting. `None` when another call has it, or when
/// the path no longer names the folder that was locked.
pub(crate) fn hold(dir: &Path) -> Option<File> {
    let file = nofollow(OpenOptions::new().read(true), dir).ok()?;
    file.try_lock().ok()?;
    let (held, named) = (file.metadata().ok()?, fs::symlink_metadata(dir).ok()?);
    (named.is_dir() && held.ino() == named.ino() && held.dev() == named.dev()).then_some(file)
}

/// Refuse a folder that reaches onto another mount. Symlinks are not followed.
pub(crate) fn one_device(dir: &Path, device: u64) -> Result<(), String> {
    let cannot = |e: io::Error| format!("cannot read {}: {e}", dir.display());
    let meta = fs::symlink_metadata(dir).map_err(cannot)?;
    if meta.dev() != device {
        return Err(format!(
            "{} is on another mount; refusing to delete",
            dir.display()
        ));
    }
    if meta.is_dir() {
        for entry in fs::read_dir(dir).map_err(cannot)? {
            one_device(&entry.map_err(cannot)?.path(), device)?;
        }
    }
    Ok(())
}

/// Delete one folder of the root: nothing on another mount, no symlink followed.
pub(crate) fn delete(root: &Path, dir: &Path) -> Result<(), String> {
    let device = fs::metadata(root)
        .map_err(|e| format!("cannot read {}: {e}", root.display()))?
        .dev();
    one_device(dir, device)?;
    fs::remove_dir_all(dir).map_err(|e| format!("cannot delete {}: {e}", dir.display()))
}

/// One line of `closed.log`: time, name, repository, owner, tip, verdict. `work` is
/// `None` when an interrupted delete had removed `work.json` already.
pub(crate) fn log_closed(
    root: &Path,
    name: &str,
    work: Option<&WorkJson>,
    tip: &str,
    verdict: &str,
) {
    let time = crate::admit::peaks::format_iso8601_utc(crate::ledger::current_epoch());
    let repository = work.map_or("-", |work| &work.repository);
    let owner = work.map_or("-", |work| &work.owner);
    let line = [&time, name, repository, owner, tip, verdict]
        .map(|field| field.replace(char::is_control, " "))
        .join("\t");
    let path = root.join("closed.log");
    let written = nofollow(OpenOptions::new().append(true).create(true), &path)
        .and_then(|mut file| io::Write::write_all(&mut file, format!("{line}\n").as_bytes()));
    if let Err(e) = written {
        eprintln!(
            "cida work: cannot write {}: {e}; not logged: {line}",
            path.display()
        );
    }
}
