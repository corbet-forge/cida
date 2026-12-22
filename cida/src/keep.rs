//! The one way a worker's commit comes into cida. It is fetched by its id into a new repository
//! of cida's own, everything is read from there, and only then is it kept under a ref of its own,
//! where the review, the check and the landing find it. No git command runs inside the worker's
//! repository with that repository's hooks, filters or monitor.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

/// A commit a worker offers, and what the ledger says it has to be.
#[derive(Debug, Clone)]
pub struct Offer<'a> {
    /// `CIDA_WORK_ROOT`: the kept commits are under `keep/`.
    pub work_root: &'a Path,
    /// `<forge host>/<org>/<repo>`, or `<org>/<repo>`.
    pub repo: &'a str,
    /// `CIDA_FORGE_URL`.
    pub forge_url: &'a str,
    /// The repository that holds the commit: a directory or an address git can fetch from.
    pub from: &'a str,
    /// The full commit id.
    pub commit: &'a str,
    /// The attempt the commit is for; it names the ref.
    pub item_id: &'a str,
    /// The commit a repair continues from.
    pub start_commit: Option<&'a str>,
    /// Whether the commits up to `start_commit` are ones cida may rewrite.
    pub may_rewrite: bool,
    /// What main has to hold before work for this slice counts.
    pub required_commits: &'a [String],
}

/// A commit that is kept now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    pub commit_id: String,
    pub commit_ref: String,
    /// What it was taken on top of: main as it is, or `EMPTY` where there is none.
    pub base_commit: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotKept {
    /// This commit is not taken.
    Refused(String),
    /// Nothing is said about the commit: the forge or the kept commits could not be asked, or
    /// main is not there yet.
    Unreachable(String),
}

impl std::fmt::Display for NotKept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NotKept::Refused(why) | NotKept::Unreachable(why) => f.write_str(why),
        }
    }
}

use NotKept::{Refused, Unreachable};

/// The directory of clones, logs and kept commits, chosen as the executors choose it.
pub fn default_work_root() -> PathBuf {
    let set = |key: &str| std::env::var_os(key).filter(|v| !v.is_empty());
    if let Some(dir) = set("CIDA_WORK_ROOT") {
        return dir.into();
    }
    set("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(set("HOME").unwrap_or_default()).join(".local/state"))
        .join("cida/work")
}

/// `<org>/<repo>` of a repository as the ledger names it, if it is on the forge of `forge_url`.
/// A forge that is a directory has no host to compare.
pub(crate) fn on_forge<'a>(repo: &'a str, forge_url: &str) -> Result<&'a str, NotKept> {
    let parts: Vec<&str> = repo.split('/').collect();
    let plain = |s: &&str| !s.is_empty() && **s != *"." && **s != *".." && !s.starts_with('-');
    if !(2..=3).contains(&parts.len()) || !parts.iter().all(plain) {
        return Err(Refused(format!(
            "'{repo}' is not <forge host>/<org>/<repo>"
        )));
    }
    if parts.len() == 2 {
        return Ok(repo);
    }
    match crate::ledger::forge_host(forge_url) {
        Some(ours) if ours != parts[0] => Err(Refused(format!(
            "{repo} is not on the forge of CIDA_FORGE_URL ({ours})"
        ))),
        _ => Ok(&repo[parts[0].len() + 1..]),
    }
}

/// The bare repository that keeps every built commit of `<org>/<repo>` under `refs/cida/`.
pub fn kept_repository(work_root: &Path, name: &str) -> PathBuf {
    work_root.join("keep").join(format!("{name}.git"))
}

/// Whether `commit` exists and a ref keeps it: one of cida's kept refs, or else the forge's
/// main.
pub fn is_kept(
    work_root: &Path,
    repo: &str,
    forge_url: Option<&str>,
    commit: &str,
) -> Result<bool, NotKept> {
    full_id(commit)?;
    let name = on_forge(repo, forge_url.unwrap_or_default())?;
    let kept = kept_repository(work_root, name);
    if kept.is_dir() {
        let refs = git(&kept)
            .args(["for-each-ref", "--count=1", "--contains", commit, "refs/"])
            .output()
            .map_err(|e| Unreachable(format!("cannot start git: {e}")))?;
        // It fails on a commit that is not there.
        if refs.status.success() && !refs.stdout.is_empty() {
            return Ok(true);
        }
    }
    match forge_url {
        Some(forge_url) => on_main(work_root, repo, forge_url, commit),
        None => Ok(false),
    }
}

/// Whether the forge's main holds `commit`. A commit that is only kept does not count.
pub fn on_main(
    work_root: &Path,
    repo: &str,
    forge_url: &str,
    commit: &str,
) -> Result<bool, NotKept> {
    full_id(commit)?;
    let name = on_forge(repo, forge_url)?;
    let url = format!("{}/{name}.git", forge_url.trim_end_matches('/'));
    let own = Own::new(work_root, "kept")?;
    said(
        remote_git(&own.0)
            .args(["fetch", "-q", "--no-tags", "--"])
            .arg(&url)
            .arg("+refs/heads/*:refs/remotes/origin/*"),
    )
    .map_err(|e| Unreachable(format!("cannot read {name} from the forge: {e}")))?;
    Ok(commit_of(&own.0, "refs/remotes/origin/main")
        .is_some_and(|main| is_ancestor(&own.0, commit, &main).unwrap_or(false)))
}

fn full_id(commit: &str) -> Result<(), NotKept> {
    if matches!(commit.len(), 40 | 64) && commit.bytes().all(|b| b"0123456789abcdef".contains(&b)) {
        return Ok(());
    }
    Err(Refused(format!("'{commit}' is not a full commit id")))
}

/// `<org>/<repo>` of a repository on the forge, and the commit its main is at, or `EMPTY`.
pub fn main_of(work_root: &Path, repo: &str, forge_url: &str) -> Result<(String, String), NotKept> {
    let name = on_forge(repo, forge_url)?;
    let url = format!("{}/{name}.git", forge_url.trim_end_matches('/'));
    fs::create_dir_all(work_root)
        .map_err(|e| Unreachable(format!("cannot make {}: {e}", work_root.display())))?;
    let found = said(remote_git(work_root).args(["ls-remote", "--", &url, "refs/heads/main"]))
        .map_err(|e| Unreachable(format!("cannot read {name} from the forge: {e}")))?;
    let main = found.split_whitespace().next().unwrap_or("EMPTY");
    Ok((name.to_string(), main.to_string()))
}

/// How long one git command may take. A hand-in holds its piece for longer than the commands it
/// sends over the network together.
const GIT_LIMIT_SECS: u32 = 300;

/// How the complaint of a command ends that was stopped at its time limit.
pub(crate) const STOPPED: &str = "git did not finish in time and was stopped";

/// `program` under a time limit, at whose end it and what it started are stopped.
fn limited(secs: u32, program: &str) -> Command {
    let mut command = Command::new("timeout");
    command.args(["--kill-after=10", &secs.to_string(), program]);
    command.stdin(Stdio::null());
    command
}

/// Git that takes no repository from the caller's environment and never asks a terminal.
fn git(dir: &Path) -> Command {
    let mut command = limited(GIT_LIMIT_SECS, "git");
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_NAMESPACE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        command.env_remove(key);
    }
    command.env("GIT_TERMINAL_PROMPT", "0");
    command.arg("-C").arg(dir);
    command
}

/// [`git`] for a command that may go over the network. Where ssh is not set up in a way of its
/// own, it is told never to ask: a key or a host that needs an answer fails.
fn remote_git(dir: &Path) -> Command {
    let mut command = git(dir);
    let set = |key: &str| std::env::var_os(key).is_some_and(|value| !value.is_empty());
    let configured = said(git(dir).args(["config", "--get", "core.sshCommand"])).is_ok();
    if !set("GIT_SSH_COMMAND") && !set("GIT_SSH") && !configured {
        command.env("GIT_SSH_COMMAND", "ssh -oBatchMode=yes");
    }
    command
}

/// What the command printed, or the end of what it complained.
fn said(command: &mut Command) -> Result<String, String> {
    let out = command
        .output()
        .map_err(|e| format!("cannot start git: {e}"))?;
    // What `timeout` says when the limit struck.
    if matches!(out.status.code(), Some(124 | 137)) {
        return Err(STOPPED.to_string());
    }
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    let complaint = String::from_utf8_lossy(&out.stderr);
    let lines: Vec<&str> = complaint.trim().lines().collect();
    Err(lines[lines.len().saturating_sub(5)..].join("\n"))
}

/// The commit a ref names, if the ref is there.
pub(crate) fn commit_of(dir: &Path, name: &str) -> Option<String> {
    said(git(dir).args(["rev-parse", "-q", "--verify", &format!("{name}^{{commit}}")])).ok()
}

fn is_ancestor(dir: &Path, old: &str, new: &str) -> Result<bool, NotKept> {
    let status = git(dir)
        .args(["merge-base", "--is-ancestor", old, new])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| Unreachable(format!("cannot start git: {e}")))?;
    match status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(Unreachable(format!("cannot compare {old} with {new}"))),
    }
}

/// Tells apart what hand-ins of one process make side by side.
static NEXT: AtomicUsize = AtomicUsize::new(0);

/// The kept repository, made if it is not there: aside first and then moved into place, so that
/// two hand-ins at once never see half a repository.
fn keep_repository(work_root: &Path, name: &str) -> Result<PathBuf, NotKept> {
    let path = kept_repository(work_root, name);
    if path.is_dir() {
        return Ok(path);
    }
    let cannot = |why: String| Unreachable(format!("cannot make {}: {why}", path.display()));
    let parent = path.parent().ok_or_else(|| cannot("no parent".into()))?;
    fs::create_dir_all(parent).map_err(|e| cannot(e.to_string()))?;
    let n = NEXT.fetch_add(1, Ordering::SeqCst);
    let aside = PathBuf::from(format!("{}.new.{}.{n}", path.display(), std::process::id()));
    said(git(parent).args(["init", "-q", "--bare"]).arg(&aside)).map_err(cannot)?;
    if fs::rename(&aside, &path).is_err() {
        let _ = fs::remove_dir_all(&aside);
    }
    if path.is_dir() {
        Ok(path)
    } else {
        Err(cannot("it is not there".into()))
    }
}

/// A repository of cida's own for one hand-in, removed with it.
struct Own(PathBuf);

impl Own {
    fn new(work_root: &Path, item_id: &str) -> Result<Own, NotKept> {
        let cannot = |why: String| Unreachable(format!("cannot make a repository: {why}"));
        let parent = work_root.join("handin");
        fs::create_dir_all(&parent).map_err(|e| cannot(e.to_string()))?;
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir = parent.join(format!("{item_id}.{}.{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let own = Own(dir);
        said(git(&parent).args(["init", "-q"]).arg(&own.0)).map_err(cannot)?;
        Ok(own)
    }
}

impl Drop for Own {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Take the offered commit if it is what the ledger asks for, and keep it.
///
/// It has to build on main as it is now, bring something new, keep what was there before unless
/// that may be rewritten, and every new commit has to carry a signature that is not a bad one.
pub fn keep(offer: &Offer) -> Result<Kept, NotKept> {
    let commit = offer.commit;
    full_id(commit)?;
    if offer.from.is_empty() || offer.from.starts_with('-') {
        return Err(Refused(format!("'{}' is not a repository", offer.from)));
    }
    let name = on_forge(offer.repo, offer.forge_url)?;
    let url = format!("{}/{name}.git", offer.forge_url.trim_end_matches('/'));
    let kept = keep_repository(offer.work_root, name)?;
    let own = Own::new(offer.work_root, offer.item_id)?;
    let own = own.0.as_path();
    said(
        git(own)
            .args(["fetch", "-q", "--no-tags"])
            .arg(&kept)
            .arg("+refs/cida/*:refs/cida/*"),
    )
    .map_err(|e| Unreachable(format!("cannot read the kept commits: {e}")))?;
    said(
        remote_git(own)
            .args(["fetch", "-q", "--no-tags", "--"])
            .arg(&url)
            .arg("+refs/heads/*:refs/remotes/origin/*"),
    )
    .map_err(|e| Unreachable(format!("cannot read {name} from the forge: {e}")))?;
    let main = commit_of(own, "refs/remotes/origin/main");
    for required in offer.required_commits {
        // A commit that is not even known here is not on main either.
        if !main
            .as_ref()
            .is_some_and(|main| is_ancestor(own, required, main).unwrap_or(false))
        {
            return Err(Unreachable(format!(
                "main does not contain the required commit {required} yet"
            )));
        }
    }

    // The worker's repository is only read, by id. A relative directory is relative to the
    // caller, not to cida's own repository.
    let local = fs::canonicalize(offer.from).ok().filter(|p| p.is_dir());
    let mut fetch = remote_git(own);
    if local.is_some() || offer.from.starts_with("file:") {
        fetch
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null");
    }
    fetch
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "protocol.ext.allow=never",
        ])
        .args(["fetch", "-q", "--no-tags", "--no-recurse-submodules", "--"]);
    match &local {
        Some(dir) => fetch.arg(dir),
        None => fetch.arg(offer.from),
    };
    said(fetch.arg(commit)).map_err(|e| {
        Refused(format!(
            "cannot read commit {commit} from {}: {e}",
            offer.from
        ))
    })?;
    if said(git(own).args(["cat-file", "-t", commit])).as_deref() != Ok("commit") {
        return Err(Refused(format!("{commit} is not a commit")));
    }

    if let Some(start) = offer.start_commit {
        // All that is kept and all the forge holds is here: what is not was kept nowhere.
        if said(git(own).args(["cat-file", "-e", &format!("{start}^{{commit}}")])).is_err() {
            return Err(Refused(format!("the start commit {start} is kept nowhere")));
        }
        let new = said(git(own).args(["rev-list", "--count", &format!("{start}..{commit}")]))
            .map_err(|e| Unreachable(format!("cannot list {start}..{commit}: {e}")))?;
        if new == "0" {
            return Err(Refused(format!("no new commit on top of {start}")));
        }
        if !offer.may_rewrite && !is_ancestor(own, start, commit)? {
            return Err(Refused(format!(
                "{commit} rewrites {start}, which is not ours to rewrite"
            )));
        }
    }
    let range = match &main {
        Some(main) => {
            if !is_ancestor(own, main, commit)? {
                return Err(Refused(format!(
                    "{commit} does not build on main ({main}): rebase it"
                )));
            }
            format!("{main}..{commit}")
        }
        None => commit.to_string(),
    };
    let new = said(git(own).args(["rev-list", &range]))
        .map_err(|e| Unreachable(format!("cannot list {range}: {e}")))?;
    if new.is_empty() {
        return Err(Refused(format!("nothing new: main holds {commit} already")));
    }
    for one in new.lines() {
        let raw = said(git(own).args(["cat-file", "commit", one]))
            .map_err(|e| Unreachable(format!("cannot read {one}: {e}")))?;
        let header = raw.split("\n\n").next().unwrap_or_default();
        let signature =
            |line: &str| line.starts_with("gpgsig ") || line.starts_with("gpgsig-sha256 ");
        if !header.lines().any(signature) {
            return Err(Refused(format!("commit {one} is not signed")));
        }
        if said(git(own).args(["log", "-1", "--format=%G?", one])).as_deref() == Ok("B") {
            return Err(Refused(format!("commit {one} has a bad signature")));
        }
    }

    // A new name for every attempt and commit: nothing kept is ever overwritten.
    let commit_ref = format!("refs/cida/attempts/{}-{}", offer.item_id, &commit[..16]);
    said(
        git(own)
            .args(["push", "-q"])
            .arg(&kept)
            .arg(format!("{commit}:{commit_ref}")),
    )
    .map_err(|e| Unreachable(format!("could not keep commit {commit}: {e}")))?;
    if commit_of(&kept, &commit_ref).as_deref() != Some(commit) {
        return Err(Unreachable(format!("no ref keeps commit {commit}")));
    }
    Ok(Kept {
        commit_id: commit.to_string(),
        commit_ref,
        base_commit: main.unwrap_or_else(|| "EMPTY".to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::{limited, said};
    use std::time::{Duration, Instant};

    #[test]
    fn a_command_that_does_not_end_is_stopped_with_what_it_started() {
        let started = Instant::now();
        // The shell's child holds the output open: it has to be stopped too.
        let why = said(limited(1, "sh").args(["-c", "sleep 30; true"])).expect_err("stopped");
        assert!(why.contains("did not finish in time"), "{why}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }
}
