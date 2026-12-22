//! `cida::keep`: what of a worker's repository comes into the kept commits, and the two commands
//! of our own workers on top of it, `cida brief` and `cida hand-in`, against a local bare
//! repository as the forge.

use cida::keep::{keep, kept_repository, Kept, NotKept, Offer};
use cida::ledger::model::{ItemDetails, ItemKind, ItemState, Outcome, SliceClass, WorkItem};
use cida::ledger::Ledger;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Once;

/// A throwaway signing key and git configuration for the whole test program: nothing of the
/// machine's is read.
fn isolate() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let dir = std::env::temp_dir().join(format!("cida-keep-config-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("dir");
        let key = dir.join("signing_key");
        if !key.exists() {
            let ok = Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(&key)
                .status()
                .expect("ssh-keygen")
                .success();
            assert!(ok, "ssh-keygen failed");
        }
        let config = dir.join("gitconfig");
        fs::write(
            &config,
            format!(
                "[user]\n name = test\n email = test@example.invalid\n signingkey = {}\n\
                 [gpg]\n format = ssh\n[commit]\n gpgsign = true\n[init]\n defaultBranch = main\n",
                key.display()
            ),
        )
        .expect("gitconfig");
        std::env::set_var("GIT_CONFIG_GLOBAL", &config);
        std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
    });
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct Rig {
    root: PathBuf,
    work_root: PathBuf,
    forge_url: String,
    worker_dir: String,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Rig {
    /// A forge with one commit on main, and a worker's clone of it.
    fn new(name: &str) -> Rig {
        isolate();
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let root =
            std::env::temp_dir().join(format!("cida-keep-test-{}-{name}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("forge/org/repo.git")).expect("forge");
        let rig = Rig {
            work_root: root.join("work"),
            forge_url: root.join("forge").display().to_string(),
            worker_dir: root.join("worker").display().to_string(),
            root,
        };
        git(&rig.forge(), &["init", "-q", "--bare"]);
        git(
            &rig.root,
            &[
                "clone",
                "-q",
                rig.forge().to_str().unwrap(),
                rig.worker().to_str().unwrap(),
            ],
        );
        rig.commit("README");
        git(&rig.worker(), &["push", "-q", "origin", "HEAD:main"]);
        rig
    }

    fn forge(&self) -> PathBuf {
        self.root.join("forge/org/repo.git")
    }

    fn worker(&self) -> PathBuf {
        self.root.join("worker")
    }

    /// A signed commit in the worker's clone that adds `file`.
    fn commit(&self, file: &str) -> String {
        fs::write(self.worker().join(file), file).expect("file");
        git(&self.worker(), &["add", file]);
        git(&self.worker(), &["commit", "-qm", file]);
        git(&self.worker(), &["rev-parse", "HEAD"])
    }

    fn main(&self) -> String {
        git(&self.forge(), &["rev-parse", "main"])
    }

    fn offer<'a>(
        &'a self,
        commit: &'a str,
        change: impl FnOnce(&mut Offer<'a>),
    ) -> Result<Kept, NotKept> {
        let mut offer = Offer {
            work_root: &self.work_root,
            repo: "org/repo",
            forge_url: &self.forge_url,
            from: &self.worker_dir,
            commit,
            item_id: "att-1",
            start_commit: None,
            may_rewrite: false,
            required_commits: &[],
        };
        change(&mut offer);
        keep(&offer)
    }

    fn take(&self, commit: &str) -> Result<Kept, NotKept> {
        self.offer(commit, |_| {})
    }

    fn kept_refs(&self) -> String {
        git(
            &kept_repository(&self.root.join("work"), "org/repo"),
            &["for-each-ref", "--format=%(refname)", "refs/cida"],
        )
    }
}

#[track_caller]
fn refused(result: Result<Kept, NotKept>, words: &str) {
    match result {
        Err(NotKept::Refused(why)) if why.contains(words) => {}
        other => panic!("not refused with '{words}': {other:?}"),
    }
}

#[test]
fn a_commit_on_main_is_kept_under_a_ref_of_its_own() {
    let rig = Rig::new("kept");
    let first = rig.commit("one");
    // The worker went on: the offered commit is no longer the tip of anything.
    rig.commit("two");
    let kept = rig.take(&first).expect("kept");
    assert_eq!(
        kept,
        Kept {
            commit_id: first.clone(),
            commit_ref: format!("refs/cida/attempts/att-1-{}", &first[..16]),
            base_commit: rig.main(),
        }
    );
    assert_eq!(rig.kept_refs(), kept.commit_ref);
    // Handed in again, it is the same answer; nothing of the hand-ins stays behind.
    assert_eq!(rig.take(&first), Ok(kept));
    let left = fs::read_dir(rig.root.join("work/handin")).expect("handin");
    assert_eq!(left.count(), 0);
}

#[test]
fn a_repository_without_a_main_gives_its_first_commit() {
    let rig = Rig::new("empty");
    git(&rig.forge(), &["update-ref", "-d", "refs/heads/main"]);
    let tip = rig.commit("one");
    assert_eq!(rig.take(&tip).expect("kept").base_commit, "EMPTY");
}

#[test]
fn nothing_the_workers_repository_names_is_run() {
    let rig = Rig::new("planted");
    let tip = rig.commit("one");
    let worker = rig.worker();
    let marker = rig.root.join("planted-ran");
    let trap = worker.join(".git/trap.sh");
    fs::write(
        &trap,
        format!("#!/bin/sh\ntouch '{}'\ncat\n", marker.display()),
    )
    .expect("trap");
    fs::set_permissions(&trap, fs::Permissions::from_mode(0o755)).expect("chmod");
    let trap = trap.to_str().unwrap();
    for hook in ["pre-push", "post-index-change", "reference-transaction"] {
        fs::copy(trap, worker.join(".git/hooks").join(hook)).expect("hook");
    }
    for (key, value) in [
        ("core.fsmonitor", trap.to_string()),
        ("core.hooksPath", ".git/hooks".to_string()),
        ("uploadpack.packObjectsHook", trap.to_string()),
        ("credential.helper", format!("!{trap}")),
        ("filter.trap.clean", trap.to_string()),
        ("filter.trap.smudge", trap.to_string()),
    ] {
        git(&worker, &["config", key, &value]);
    }
    fs::write(worker.join(".git/info/attributes"), "* filter=trap\n").expect("attributes");
    // Setting the hooks up ran them in the worker's own git: only what comes now counts.
    let _ = fs::remove_file(&marker);

    rig.take(&tip).expect("kept");
    assert!(!marker.exists(), "the worker's settings were obeyed");
}

#[test]
fn only_a_new_signed_commit_on_main_is_taken() {
    let rig = Rig::new("refusals");
    let base = rig.main();
    refused(rig.take(&base), "nothing new");
    refused(rig.take(&base[..12]), "not a full commit id");
    refused(
        rig.take("0123456789012345678901234567890123456789"),
        "cannot read commit",
    );
    let tip = rig.commit("one");
    refused(
        rig.offer(&tip, |o| o.from = "--upload-pack=x"),
        "not a repository",
    );
    refused(
        rig.offer(&tip, |o| o.repo = "../repo"),
        "is not <forge host>",
    );

    git(
        &rig.worker(),
        &["commit", "-q", "--amend", "--no-gpg-sign", "-m", "unsigned"],
    );
    let unsigned = git(&rig.worker(), &["rev-parse", "HEAD"]);
    refused(rig.take(&unsigned), "is not signed");

    // Somebody else landed meanwhile: what was built on the old main is not taken.
    git(&rig.worker(), &["reset", "-q", "--hard", &base]);
    let ours = rig.commit("ours");
    git(&rig.worker(), &["reset", "-q", "--hard", &base]);
    rig.commit("theirs");
    git(&rig.worker(), &["push", "-q", "origin", "HEAD:main"]);
    refused(rig.take(&ours), "does not build on main");
    assert_eq!(rig.kept_refs(), "");
}

#[test]
fn what_was_there_before_is_rewritten_only_where_it_may_be() {
    let rig = Rig::new("repair");
    let start = rig.commit("one");
    rig.take(&start).expect("kept");
    refused(
        rig.offer(&start, |o| o.start_commit = Some(&start)),
        "no new commit on top",
    );
    let on_top = rig.commit("two");
    rig.offer(&on_top, |o| o.start_commit = Some(&start))
        .expect("a repair on top");

    git(&rig.worker(), &["reset", "-q", "--hard", &start]);
    git(
        &rig.worker(),
        &["commit", "-q", "--amend", "-m", "rewritten"],
    );
    let rewritten = git(&rig.worker(), &["rev-parse", "HEAD"]);
    refused(
        rig.offer(&rewritten, |o| o.start_commit = Some(&start)),
        "not ours to rewrite",
    );
    rig.offer(&rewritten, |o| {
        o.start_commit = Some(&start);
        o.may_rewrite = true;
    })
    .expect("ours to rewrite");
}

#[test]
fn main_and_the_forge_are_asked_first() {
    let rig = Rig::new("asked");
    let tip = rig.commit("one");
    let missing = vec![tip.clone()];
    assert!(matches!(
        rig.offer(&tip, |o| o.required_commits = &missing),
        Err(NotKept::Unreachable(why)) if why.contains("required commit")
    ));
    assert!(matches!(
        rig.offer(&tip, |o| o.forge_url = "/nowhere"),
        Err(NotKept::Unreachable(why)) if why.contains("from the forge")
    ));
    refused(
        rig.offer(&tip, |o| {
            o.repo = "git.example.org/org/repo";
            o.forge_url = "http://127.0.0.1:9";
        }),
        "is not on the forge",
    );
}

/// The commands of our own workers, on a ledger of the rig's own.
impl Rig {
    fn ledger(&self) -> Ledger {
        Ledger::open(self.root.join("ledger"))
    }

    fn slice(&self) -> String {
        let class = SliceClass {
            zone: cida::ledger::model::Zone::Private,
            work_kind: cida::ledger::model::WorkKind::AgenticCoding,
        };
        let added = self.ledger().add_slice(
            "org/repo",
            "add work",
            None,
            Some("add a work file"),
            &[],
            None,
            None,
            class,
            1000,
        );
        added.expect("slice").id
    }

    fn cida(&self, args: &[&str]) -> (i32, String, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_cida"))
            .args(args)
            .env("CIDA_FORGE_URL", &self.forge_url)
            .env("CIDA_WORK_ROOT", &self.work_root)
            .env("CIDA_LEDGER_DIR", self.root.join("ledger"))
            .output()
            .expect("cida");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    fn hand_in(&self, id: &str, commit: &str, builder: &str) -> (i32, String, String) {
        self.cida(&[
            "hand-in",
            id,
            "--from",
            &self.worker_dir,
            "--commit",
            commit,
            "--builder",
            builder,
        ])
    }

    fn of_kind(&self, kind: ItemKind) -> Vec<WorkItem> {
        let state = self.ledger().snapshot().expect("ledger");
        let items = state.items.into_values();
        items.filter(|item| item.kind == kind).collect()
    }
}

#[test]
fn a_worker_gets_its_brief_and_hands_its_commit_in() {
    let rig = Rig::new("hand-in");
    let slice = rig.slice();

    let (code, out, err) = rig.cida(&["brief", &slice, "--json"]);
    assert_eq!(code, 0, "{err}");
    let brief: serde_json::Value = serde_json::from_str(&out).expect("json");
    assert_eq!(brief["base"], rig.main().as_str());
    assert_eq!(brief["tier"], "standard");
    assert_eq!(brief["brief"], "add a work file");
    assert_eq!(brief["repository"], "org/repo");
    assert!(brief["attempt"].is_null() && brief["start"].is_null());
    assert!(rig.of_kind(ItemKind::Attempt).is_empty(), "brief wrote");

    let commit = rig.commit("work");
    let (code, out, err) = rig.hand_in(&slice, &commit, "agent");
    assert_eq!(code, 0, "{err}");
    let attempt = rig.of_kind(ItemKind::Attempt).remove(0);
    assert!(out.starts_with(&attempt.id), "{out}");
    let Some(Outcome::Passed {
        commit_id,
        commit_ref,
        builder,
        ..
    }) = &attempt.outcome
    else {
        panic!("{attempt:?}");
    };
    assert_eq!((commit_id, builder.as_deref()), (&commit, Some("agent")));
    assert!(rig.kept_refs().contains(commit_ref.as_str()));
    // Recorded as our own worker's: a moved main may have it replayed.
    let item = rig.ledger().get(&slice).expect("get").expect("slice");
    assert!(matches!(&item.details, ItemDetails::Slice(sd) if sd.may_rewrite));
    assert_eq!(rig.of_kind(ItemKind::Review)[0].state, ItemState::Ready);

    // Nothing waits for a worker now.
    let (code, _, err) = rig.hand_in(&slice, &commit, "agent");
    assert_eq!(code, 1);
    assert!(err.contains("waits for no worker: review"), "{err}");
}

#[test]
fn a_commit_that_is_not_kept_leaves_the_attempt_waiting() {
    let rig = Rig::new("not-taken");
    let slice = rig.slice();
    fs::write(rig.worker().join("work"), "work").expect("file");
    git(&rig.worker(), &["add", "work"]);
    git(&rig.worker(), &["commit", "-qm", "work", "--no-gpg-sign"]);
    let unsigned = git(&rig.worker(), &["rev-parse", "HEAD"]);

    let (code, _, err) = rig.hand_in(&slice, &unsigned, "agent");
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("is not signed"), "{err}");
    let attempt = rig.of_kind(ItemKind::Attempt).remove(0);
    assert_eq!(attempt.state, ItemState::Ready, "{attempt:?}");
    assert!(attempt.lease.is_none() && attempt.outcome.is_none());

    // A forge that cannot be read says nothing about the commit.
    fs::rename(rig.forge(), rig.root.join("away")).expect("away");
    let (code, _, err) = rig.hand_in(&attempt.id, &unsigned, "agent");
    assert_eq!(code, 75, "{err}");
    let again = rig.of_kind(ItemKind::Attempt).remove(0);
    assert_eq!(again.state, ItemState::Ready);
}

#[test]
fn a_taken_attempt_is_held_and_left_to_its_holder() {
    let rig = Rig::new("taken");
    let slice = rig.slice();
    let commit = rig.commit("work");
    let (code, out, err) = rig.cida(&["ledger", "start-slice", &slice]);
    assert_eq!(code, 0, "{err}");
    let attempt = out.split_whitespace().next().expect("id").to_string();

    // The command that takes it is gone at once; the lease stays.
    let (code, _, err) = rig.cida(&["ledger", "lease", &attempt, "--holder", "other"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(rig.cida(&["ledger", "reconcile"]).0, 0);
    let (code, _, err) = rig.hand_in(&slice, &commit, "agent");
    assert_eq!(code, 1);
    assert!(err.contains("is leased by other"), "{err}");

    let (code, _, err) = rig.hand_in(&slice, &commit, "other");
    assert_eq!(code, 0, "{err}");
}
