//! The one judgement, for close, leftovers, sweep, list and remind: does a workspace
//! still hold work that is not on the main branch its clones came from?
//!
//! No git command runs in a clone before the workspace folder, `src/`, the clone and its
//! `.git` are real directories and git's top level is exactly the clone. Every git call
//! fails closed. A tip is on main as an ancestor, or when merging it into main gives
//! main's tree (squash, rebase, merge), or when `git cherry` marks every commit that is
//! not on main `-` (it never marks a merge).

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::folder::{is_real_dir, read_work_json, WorkJson};

/// The limit for a clone, a fetch and a whole judgement.
pub(crate) const LONG: Duration = Duration::from_secs(300);
const MAIN: &str = "refs/remotes/origin/main";

pub(crate) fn is_full_id(s: &str) -> bool {
    s.len() == 40
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Absolute by text alone: `.` and `..` are folded, no symlink is resolved.
pub(crate) fn absolutize_text(path: &Path) -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let mut out = PathBuf::from("/");
    for part in cwd.join(path).components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(name) => out.push(name),
            _ => {}
        }
    }
    out
}

/// Git in one folder: time-limited, without repository hooks, filters or monitor, never
/// asking a terminal, and never looking for a repository above `ceiling`.
pub(crate) struct Git {
    dir: PathBuf,
    ceiling: PathBuf,
    deadline: Instant,
}

impl Git {
    pub fn new(dir: &Path, ceiling: &Path, deadline: Instant) -> Git {
        Git {
            dir: absolutize_text(dir),
            ceiling: absolutize_text(ceiling),
            deadline,
        }
    }

    /// The git of the clone `src/<name>/`, after the checks that make it safe to run.
    pub fn open(folder: &Path, name: &str, deadline: Instant) -> Result<Git, String> {
        let src = folder.join("src");
        let dir = src.join(name);
        for (path, what) in [
            (folder, "the workspace folder".to_string()),
            (&src, "src/".to_string()),
            (&dir, format!("src/{name}")),
            (&dir.join(".git"), format!("src/{name}/.git")),
        ] {
            if !is_real_dir(path) {
                return Err(format!("{what} is not a real directory"));
            }
        }
        if read_work_json(folder).is_none() {
            return Err("work.json is missing, a symlink or incomplete".to_string());
        }
        let git = Git::new(&dir, folder, deadline);
        let top = git.run(&["rev-parse", "--show-toplevel"])?;
        let expected = fs::canonicalize(&dir).map_err(|e| format!("cannot read {name}: {e}"))?;
        if Path::new(&top) != expected {
            return Err(format!("git takes '{top}' as the top level of src/{name}"));
        }
        let common = git.run(&["rev-parse", "--git-common-dir"])?;
        if fs::canonicalize(dir.join(&common)).ok() != Some(expected.join(".git")) {
            return Err(format!(
                "git keeps src/{name} in '{common}', not in its .git"
            ));
        }
        Ok(git)
    }

    /// Exit code, output and the end of the complaint. A time limit that ran out is an
    /// error. `timeout` reads 0 as no limit, so so little time counts as none.
    fn run_code(&self, args: &[&str]) -> Result<(i32, String, String), String> {
        let question = format!("git {}", args[0]);
        let late = || format!("{question}: timed out");
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left <= Duration::from_millis(1) {
            return Err(late());
        }
        let mut command = Command::new("timeout");
        command
            .args(["--kill-after=0.5", &format!("{:.3}", left.as_secs_f64())])
            .args(["git", "-C"])
            .arg(&self.dir);
        for setting in [
            "core.hooksPath=/dev/null",
            "core.fsmonitor=false",
            "core.attributesFile=/dev/null",
            "protocol.ext.allow=never",
            "protocol.file.allow=always",
        ] {
            command.args(["-c", setting]);
        }
        for key in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_INDEX_FILE",
            "GIT_NAMESPACE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_REPLACE_REF_BASE",
            "GIT_GRAFT_FILE",
        ] {
            command.env_remove(key);
        }
        let out = command
            .args(args)
            .env("GIT_CEILING_DIRECTORIES", &self.ceiling)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            // The empty tree: no attributes, so no filter of the repository runs.
            .env(
                "GIT_ATTR_SOURCE",
                "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
            )
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("{question}: cannot start git: {e}"))?;
        if matches!(out.status.code(), Some(124 | 137)) {
            return Err(late());
        }
        let stdout =
            String::from_utf8(out.stdout).map_err(|_| format!("{question}: unreadable output"))?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        let lines: Vec<&str> = stderr.trim().lines().collect();
        let tail = lines[lines.len().saturating_sub(5)..].join("\n");
        let code = out.status.code().unwrap_or(-1);
        let complaint = format!("{question}: git failed (exit {code}): {tail}");
        Ok((code, stdout.trim_end_matches('\n').to_string(), complaint))
    }

    pub fn run(&self, args: &[&str]) -> Result<String, String> {
        match self.run_code(args)? {
            (0, stdout, _) => Ok(stdout),
            (_, _, complaint) => Err(complaint),
        }
    }

    /// A question that git answers with exit 0 or 1.
    fn answer(&self, args: &[&str]) -> Result<(bool, String), String> {
        match self.run_code(args)? {
            (code @ (0 | 1), stdout, _) => Ok((code == 0, stdout)),
            (_, _, complaint) => Err(complaint),
        }
    }

    /// The full object id that `what` names.
    pub fn id(&self, what: &str) -> Result<String, String> {
        let out = self.run(&["rev-parse", "-q", "--verify", what])?;
        if !is_full_id(&out) {
            return Err(format!("git rev-parse {what}: unreadable output '{out}'"));
        }
        Ok(out)
    }

    /// Fetch main from where the workspace was opened, whatever the clone says, and
    /// ask there for the tags: one `<id>\t<ref>` line each.
    pub fn fetch(&self, repository: &str) -> Result<String, String> {
        let main = format!("+refs/heads/main:{MAIN}");
        self.run(&["fetch", "-q", "--no-tags", "--", repository, &main])?;
        let tags = self.run(&["ls-remote", "--refs", "--tags", "--", repository])?;
        let readable = |line: &str| {
            let fields = line.split_once('\t');
            fields.is_some_and(|(id, name)| is_full_id(id) && name.starts_with("refs/tags/"))
        };
        if !tags.lines().all(readable) {
            return Err("git ls-remote: unreadable output".to_string());
        }
        Ok(tags)
    }

    /// The commits of `tip` that are not proved to be on main; none when all of it is.
    fn not_on_main(&self, main: &str, tree: &str, tip: &str) -> Result<Vec<String>, String> {
        if self.answer(&["merge-base", "--is-ancestor", tip, main])?.0 {
            return Ok(Vec::new());
        }
        // Merging proves a tip only when the tip changes something: commits that cancel
        // each other out merge to main's tree without being there.
        let (related, base) = self.answer(&["merge-base", main, tip])?;
        let tree_of = |commit: &str| self.id(&format!("{commit}^{{tree}}"));
        if related && tree_of(tip)? != tree_of(&base)? {
            let (clean, merged) = self.answer(&["merge-tree", "--write-tree", main, tip])?;
            if clean && merged.lines().next() == Some(tree) {
                return Ok(Vec::new());
            }
        }
        let mine = self.run(&["rev-list", &format!("{main}..{tip}")])?;
        let cherry = self.run(&["cherry", main, tip])?;
        let same: BTreeSet<&str> = cherry
            .lines()
            .filter_map(|line| line.strip_prefix("- "))
            .collect();
        let all_there = mine.lines().all(|commit| same.contains(commit));
        let left = (!all_there).then(|| mine.lines().map(str::to_string).collect());
        Ok(left.unwrap_or_default())
    }

    /// Where work can lie that neither `status` nor the refs show: reasons to stay.
    fn unproved(&self) -> Result<Vec<String>, String> {
        let mut reasons = Vec::new();
        let trees = self.run(&["worktree", "list", "--porcelain"])?;
        if trees.lines().filter(|l| l.starts_with("worktree ")).count() > 1 {
            reasons.push("has linked worktrees".to_string());
        }
        // Each entry: tag, mode, id, stage, a tab and the path.
        let index = self.run(&["ls-files", "-v", "--stage", "-z"])?;
        let mut submodules = has_entries(&self.dir.join(".git/modules"))?;
        let mut hidden = false;
        for entry in index.split_terminator('\0') {
            let bad = || format!("git ls-files: unreadable output '{entry}'");
            let (info, path) = entry.split_once('\t').ok_or_else(bad)?;
            let (tag, rest) = info.split_once(' ').ok_or_else(bad)?;
            hidden |= tag == "S" || tag.starts_with(char::is_lowercase);
            if rest.starts_with("160000 ") {
                submodules |= has_entries(&self.dir.join(path))?;
            }
        }
        if submodules {
            reasons.push("has submodules".to_string());
        }
        if hidden {
            reasons.push("has files hidden from git status".to_string());
        }
        Ok(reasons)
    }

    /// Add what this clone still holds to `state`, under the clone's name. `tags` are
    /// those of its repository: a tag that is there with the same object is not work.
    /// Without them, no tag is looked at.
    fn judge(&self, clone: &str, tags: Option<&str>, state: &mut State) -> Result<(), String> {
        let theirs: Option<BTreeSet<&str>> = tags.map(|tags| tags.lines().collect());
        let status = [
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ];
        let dirty = self.run(&status)?;
        let dirty = dirty.lines().map(|line| format!("{clone}: {line}"));
        state.dirty.extend(dirty);
        let mut stash = self.run(&["stash", "list"])?.lines().count();
        let head = self.id("HEAD^{commit}")?;
        for reason in self.unproved()? {
            state.unproved.push(format!("{clone}: {reason}"));
        }
        let main = self.id(&format!("{MAIN}^{{commit}}"))?;
        let tree = self.id(&format!("{MAIN}^{{tree}}"))?;
        let format =
            "--format=%(refname)\t%(objectname)\t%(objecttype)\t%(*objectname)\t%(*objecttype)";
        let refs = self.run(&["for-each-ref", format])?;
        let mut tips = Vec::new();
        for line in refs.split('\n').filter(|line| !line.is_empty()) {
            let bad = || format!("git for-each-ref: unreadable output '{line}'");
            let fields: Vec<&str> = line.split('\t').collect();
            let [name, id, kind, peeled, peeled_kind] = fields[..] else {
                return Err(bad());
            };
            if name.starts_with("refs/remotes/") {
                continue;
            }
            // `stash list` reads the log of this ref, which may be gone.
            if name == "refs/stash" {
                stash = stash.max(1);
                continue;
            }
            let not_work = match &theirs {
                Some(theirs) => theirs.contains(format!("{id}\t{name}").as_str()),
                None => name.starts_with("refs/tags/"),
            };
            if not_work {
                continue;
            }
            let id = match (kind, peeled_kind) {
                ("commit", _) => id,
                ("tag", "commit") => peeled,
                // Origin may carry a tag on a file or a tree; that holds no commit.
                _ if name.starts_with("refs/tags/") => continue,
                _ => {
                    state
                        .unproved
                        .push(format!("{clone}: {name} names no commit"));
                    continue;
                }
            };
            if !is_full_id(id) {
                return Err(bad());
            }
            tips.push((name, id));
        }
        // HEAD's commit is always judged, whatever HEAD names.
        if tips.iter().all(|(_, id)| *id != head) {
            tips.push(("HEAD", &head));
        }
        for (name, id) in tips {
            let found = self.not_on_main(&main, &tree, id);
            let found = found.map_err(|e| format!("{clone}: {name}: {e}"))?;
            if !found.is_empty() {
                state.open.push((format!("{clone}: {name}"), found.len()));
                state.commits.extend(found);
            }
        }
        state.stash += stash;
        state.tips.push(head);
        Ok(())
    }
}

/// The names in a folder.
fn names(folder: &Path) -> Result<Vec<String>, String> {
    let cannot = |e| format!("cannot read {}: {e}", folder.display());
    let entries = fs::read_dir(folder).map_err(cannot)?;
    entries
        .map(|entry| {
            Ok(entry
                .map_err(cannot)?
                .file_name()
                .to_string_lossy()
                .into_owned())
        })
        .collect()
}

/// Judge a whole workspace with the `origin/main` its clones have: one clone that is not
/// proved keeps all of it, and so does anything that belongs to no clone. `tags` holds
/// each repository's answer to `fetch`, in the order of `work.json`. `list` and `remind`
/// do not ask and pass `None`: they leave the tags to `close`.
pub(crate) fn judge(
    folder: &Path,
    work: &WorkJson,
    tags: Option<&[String]>,
    deadline: Instant,
) -> Result<State, String> {
    let mut state = State::default();
    for name in names(folder)? {
        if !["src", "tmp", "target", "keep", "work.json"].contains(&name.as_str()) {
            state.unproved.push(format!("holds {name} beside src/"));
        }
    }
    if has_entries(&folder.join("keep"))? {
        let how = "keep/ is not empty (move it out, or --give-up)";
        state.unproved.push(how.to_string());
    }
    for name in names(&folder.join("src"))? {
        if work.clones.iter().all(|clone| clone.dir != name) {
            let why = format!("holds src/{name}, no clone of work.json");
            state.unproved.push(why);
        }
    }
    for (at, clone) in work.clones.iter().enumerate() {
        let tags = tags.map(|tags| tags.get(at).map_or("", String::as_str));
        Git::open(folder, &clone.dir, deadline)?.judge(&clone.dir, tags, &mut state)?;
    }
    Ok(state)
}

/// A folder with something in it; one that is not there is empty.
pub(crate) fn has_entries(dir: &Path) -> Result<bool, String> {
    match fs::read_dir(dir) {
        Ok(mut entries) => Ok(entries.next().is_some()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("cannot read {}: {e}", dir.display())),
    }
}

#[derive(Default)]
pub(crate) struct State {
    pub dirty: Vec<String>,
    pub stash: usize,
    /// The refs that hold commits which are not on `origin/main`, and how many.
    pub open: Vec<(String, usize)>,
    /// Those commits, each counted once.
    commits: BTreeSet<String>,
    /// HEAD of each clone, in the order of `work.json`.
    pub tips: Vec<String>,
    pub unproved: Vec<String>,
}

impl State {
    pub fn is_clear(&self) -> bool {
        self.dirty.is_empty() && self.stash == 0 && self.open.is_empty() && self.unproved.is_empty()
    }

    pub fn word(&self) -> String {
        if !self.dirty.is_empty() {
            "uncommitted changes".to_string()
        } else if !self.commits.is_empty() {
            format!("{} commits not on main", self.commits.len())
        } else if self.stash > 0 {
            "stash".to_string()
        } else if let Some(reason) = self.unproved.first() {
            reason.clone()
        } else {
            "landed".to_string()
        }
    }
}
