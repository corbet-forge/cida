//! `cida::keep`: what of a worker's repository comes into the kept commits, the two commands of
//! our own workers on top of it, `cida take` and `cida hand-in`, and what `cida ledger outcome`
//! takes from a caller; against a local bare repository as the forge.

#[path = "../../testsupport/folders.rs"]
mod testsupport;

#[path = "../src/test_exe.rs"]
mod test_exe;

use cida::keep::{keep, kept_repository, Kept, NotKept, Offer};
use cida::ledger::model::{ItemDetails, ItemKind, ItemState, Outcome, SliceClass, WorkItem};
use cida::ledger::Ledger;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Once;

/// A throwaway signing key and git configuration for the whole test program: nothing of the
/// machine's is read.
fn isolate() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // Shared by every test of this process, so no single test may remove it: it lies
        // with the build, not under the temp directory.
        let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("cida-keep-config");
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
        testsupport::gone_with_the_test(&root);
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

/// A copy of `commit` in the worker's repository with one more header line.
fn with_header(rig: &Rig, commit: &str, header: &str) -> String {
    let raw = git(&rig.worker(), &["cat-file", "commit", commit]);
    let (headers, message) = raw.split_once("\n\n").expect("headers");
    let file = rig.root.join("raw-commit");
    fs::write(&file, format!("{headers}\n{header}\n\n{message}\n")).expect("raw");
    git(
        &rig.worker(),
        &[
            "hash-object",
            "--literally",
            "-w",
            "-t",
            "commit",
            file.to_str().expect("utf-8 path"),
        ],
    )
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
    // Each must be able to run at once, or "nothing ran" would prove nothing.
    test_exe::make_executable(&trap);
    for hook in ["pre-push", "post-index-change", "reference-transaction"] {
        let hook = worker.join(".git/hooks").join(hook);
        fs::copy(&trap, &hook).expect("hook");
        test_exe::make_executable(&hook);
    }
    let trap = trap.to_str().unwrap();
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
    // A header that only begins like a signature is none.
    let fake = with_header(&rig, &unsigned, "gpgsigfoo nothing");
    refused(rig.take(&fake), "is not signed");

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

    /// `cida take` of the private zone, as JSON where it took.
    fn piece(&self, args: &[&str]) -> (i32, serde_json::Value, String) {
        let mut all = vec!["take", "--zone", "private", "--json"];
        all.extend_from_slice(args);
        let (code, out, err) = self.cida(&all);
        let piece = serde_json::from_str(&out).unwrap_or_default();
        (code, piece, err)
    }

    fn hand_in(&self, id: &str, commit: &str, holder: &str) -> (i32, String, String) {
        self.cida(&[
            "hand-in",
            id,
            "--holder",
            holder,
            "--from",
            &self.worker_dir,
            "--commit",
            commit,
            "--builder-maker",
            "maker-a",
        ])
    }

    fn of_kind(&self, kind: ItemKind) -> Vec<WorkItem> {
        let state = self.ledger().snapshot().expect("ledger");
        let items = state.items.into_values();
        items.filter(|item| item.kind == kind).collect()
    }

    fn lease_of(&self, id: &str) -> Option<(String, i64)> {
        let item = self.ledger().get(id).expect("get").expect("item");
        item.lease.map(|lease| (lease.holder, lease.expires_at))
    }
}

#[test]
fn a_worker_takes_a_piece_and_hands_its_commit_in() {
    let rig = Rig::new("take");
    let slice = rig.slice();

    let (code, piece, err) = rig.piece(&["--holder", "agent"]);
    assert_eq!(code, 0, "{err}");
    let attempt = piece["attempt"].as_str().expect("attempt").to_string();
    assert_eq!(piece["slice"], slice.as_str());
    assert_eq!(piece["base"], rig.main().as_str());
    assert_eq!(piece["tier"], "standard");
    assert_eq!(piece["brief"], "add a work file");
    assert_eq!(piece["repository"], "org/repo");
    assert!(piece["start"].is_null(), "{piece}");
    // The builder is told what the engine will run.
    let check = piece["check"].as_str().unwrap_or_default();
    assert!(
        check.contains("runner-suite <your clone> <commit>"),
        "{piece}"
    );
    let item = rig.ledger().get(&attempt).expect("get").expect("attempt");
    let lease = item.lease.expect("lease");
    assert_eq!((lease.holder.as_str(), lease.pid), ("agent", 0));
    assert_eq!(piece["lease_expires_at"], lease.expires_at);
    // Nothing else waits, and what one holds is not given to another.
    assert_eq!(rig.piece(&["--holder", "other"]).0, 3);

    let commit = rig.commit("work");
    let (code, out, err) = rig.hand_in(&slice, &commit, "agent");
    assert_eq!(code, 0, "{err}");
    assert!(out.starts_with(&attempt), "{out}");
    let item = rig.ledger().get(&attempt).expect("get").expect("attempt");
    let Some(Outcome::Passed {
        commit_id,
        commit_ref,
        builder,
        ..
    }) = &item.outcome
    else {
        panic!("{item:?}");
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
    assert_eq!(rig.piece(&["--holder", "agent"]).0, 3);
}

/// The record closes the attempt, so who made it is asked for before anything is taken; a person
/// is named by the holder.
#[test]
fn who_made_it_is_said_at_hand_in() {
    let rig = Rig::new("maker");
    let slice = rig.slice();
    let (code, _, err) = rig.piece(&["--holder", "cida-run-7:1"]);
    assert_eq!(code, 2, "{err}");
    let (code, piece, err) = rig.piece(&["--holder", "agent"]);
    assert_eq!(code, 0, "{err}");
    let attempt = piece["attempt"].as_str().expect("attempt").to_string();
    let held = rig.lease_of(&attempt);
    let commit = rig.commit("work");
    let unnamed = |holder: &str| {
        rig.cida(&[
            "hand-in",
            &slice,
            "--holder",
            holder,
            "--from",
            &rig.worker_dir,
            "--commit",
            &commit,
        ])
    };

    let (code, _, err) = unnamed("agent");
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("say who made it"), "{err}");
    assert_eq!(rig.lease_of(&attempt), held);
    assert!(rig.of_kind(ItemKind::Review).is_empty());

    let (code, _, err) = rig.cida(&["ledger", "release", &attempt, "--holder", "agent"]);
    assert_eq!(code, 0, "{err}");
    let person = "ana@git.example.org";
    let (code, _, err) = rig.piece(&["--holder", person]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = unnamed(person);
    assert_eq!(code, 0, "{err}");
}

/// A ledger that cannot be written is not "nothing waits".
#[test]
fn a_take_says_that_the_ledger_cannot_be_written() {
    use std::os::unix::fs::PermissionsExt;
    let rig = Rig::new("readonly");
    rig.slice();
    let dir = rig.root.join("ledger");
    let locked: Vec<_> = std::fs::read_dir(&dir)
        .expect("ledger dir")
        .map(|entry| entry.expect("entry").path())
        .filter(|path| !path.extension().is_some_and(|end| end == "lock"))
        .collect();
    let mode = |path: &std::path::Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod")
    };
    locked.iter().for_each(|path| mode(path, 0o400));
    mode(&dir, 0o500);
    // Root writes all the same: nothing to see then.
    let root_writes = std::fs::write(dir.join("probe"), "").is_ok();
    let (code, _, err) = rig.cida(&["take", "--holder", "agent", "--zone", "private"]);
    mode(&dir, 0o700);
    locked.iter().for_each(|path| mode(path, 0o600));
    if !root_writes {
        assert_eq!(code, 1, "{err}");
    }
}

#[test]
fn a_piece_is_given_only_for_a_zone_the_taker_names() {
    let rig = Rig::new("zones");
    let slice = rig.slice();
    let (code, _, err) = rig.cida(&["take", "--holder", "agent", "--zone", "public"]);
    assert_eq!(code, 3, "{err}");
    let (code, _, err) = rig.cida(&["take", &slice, "--holder", "agent", "--zone", "public"]);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("of zone 'private'"), "{err}");
    let (code, _, err) = rig.cida(&["take", &slice, "--holder", "agent"]);
    assert_eq!(code, 2, "{err}");
    assert!(rig.of_kind(ItemKind::Attempt).is_empty(), "taken");
}

#[test]
fn only_the_holder_of_a_piece_hands_it_in() {
    let rig = Rig::new("holder-only");
    let slice = rig.slice();
    let commit = rig.commit("work");

    let (code, _, err) = rig.hand_in(&slice, &commit, "agent");
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("take it first"), "{err}");

    let (code, piece, err) = rig.piece(&[&slice, "--holder", "other", "--ttl", "7200"]);
    assert_eq!(code, 0, "{err}");
    let attempt = piece["attempt"].as_str().expect("attempt").to_string();
    let taken = rig.lease_of(&attempt);
    let (code, _, err) = rig.hand_in(&slice, &commit, "agent");
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("is leased by other"), "{err}");
    let (code, _, err) = rig.piece(&[&slice, "--holder", "agent"]);
    assert_eq!(code, 1, "{err}");

    // Held by a person meanwhile: no one begins or goes on, what is built still comes in.
    let (code, _, err) = rig.cida(&["ledger", "hold", &slice, "--reason", "stop"]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = rig.piece(&[&attempt, "--holder", "other"]);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("is held"), "{err}");
    let (code, _, err) = rig.cida(&["ledger", "unhold", &slice]);
    assert_eq!(code, 0, "{err}");

    // Taken again by its holder it is renewed and never shortened.
    let (code, _, err) = rig.piece(&[&attempt, "--holder", "other", "--ttl", "60"]);
    assert_eq!(code, 0, "{err}");
    let again = rig.lease_of(&attempt).expect("lease");
    assert!(again.1 >= taken.expect("lease").1, "{again:?}");

    let (code, _, err) = rig.hand_in(&slice, &commit, "other");
    assert_eq!(code, 0, "{err}");
}

#[test]
fn a_commit_that_is_not_kept_leaves_the_piece_with_its_holder() {
    let rig = Rig::new("not-taken");
    let slice = rig.slice();
    let (code, piece, err) = rig.piece(&["--holder", "agent", "--ttl", "7200"]);
    assert_eq!(code, 0, "{err}");
    let attempt = piece["attempt"].as_str().expect("attempt").to_string();
    let held = rig.lease_of(&attempt);
    fs::write(rig.worker().join("work"), "work").expect("file");
    git(&rig.worker(), &["add", "work"]);
    git(&rig.worker(), &["commit", "-qm", "work", "--no-gpg-sign"]);
    let unsigned = git(&rig.worker(), &["rev-parse", "HEAD"]);

    let (code, _, err) = rig.hand_in(&slice, &unsigned, "agent");
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("is not signed"), "{err}");
    assert_eq!(rig.lease_of(&attempt), held);
    assert!(rig.of_kind(ItemKind::Review).is_empty());

    // A forge that cannot be read says nothing about the commit.
    fs::rename(rig.forge(), rig.root.join("away")).expect("away");
    let (code, _, err) = rig.hand_in(&attempt, &unsigned, "agent");
    assert_eq!(code, 75, "{err}");
    assert_eq!(rig.lease_of(&attempt), held);
}

/// A kept commit, recorded as what a new slice's attempt made; gives the slice, the review that
/// follows, the base and the commit.
fn under_review(rig: &Rig) -> (String, String, String, String) {
    let slice = rig.slice();
    let ledger = rig.ledger();
    let attempt = ledger.commission_attempt(&slice, 1000).expect("attempt");
    let commit = rig.commit("work");
    let kept = rig
        .offer(&commit, |offer| offer.item_id = "att-under-review")
        .expect("kept");
    let passed = Outcome::Passed {
        commit_id: commit.clone(),
        commit_ref: kept.commit_ref,
        base_commit: Some(kept.base_commit.clone()),
        builder: Some("agent".to_string()),
        builder_maker: Some("a".to_string()),
        builder_session: Some("build".to_string()),
        peak_kib: None,
    };
    let recorded = ledger
        .record_outcome(&attempt.id, passed, 1001)
        .expect("passed");
    (
        slice,
        recorded.created[0].id.clone(),
        kept.base_commit,
        commit,
    )
}

/// `ledger outcome <review>`, a LAND of `tip`, with `--holder` where one is given.
fn verdict(rig: &Rig, review: &str, base: &str, tip: &str, holder: Option<&str>) -> (i32, String) {
    let mut args = vec![
        "ledger",
        "outcome",
        review,
        "--outcome",
        "land",
        "--reviewer",
        "judge",
        "--reviewer-maker",
        "b",
        "--session",
        "read",
        "--base",
        base,
        "--tip",
        tip,
    ];
    if let Some(holder) = holder {
        args.extend(["--holder", holder]);
    }
    let (code, _, err) = rig.cida(&args);
    (code, err)
}

#[test]
fn a_verdict_needs_no_name_twice_and_no_range_the_ledger_has() {
    let rig = Rig::new("short-verdict");
    let (_, review, _, _) = under_review(&rig);
    let (code, _, err) = rig.cida(&["ledger", "lease", &review, "--holder", "judge"]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = rig.cida(&[
        "ledger",
        "outcome",
        &review,
        "--outcome",
        "land",
        "--holder",
        "judge",
        "--reviewer-maker",
        "b",
        "--session",
        "read",
    ]);
    assert_eq!(code, 0, "{err}");
}

#[test]
fn a_reader_sees_who_held_an_item_after_the_lease_ended() {
    let rig = Rig::new("last-lease");
    let (_, review, _, _) = under_review(&rig);
    let (code, _, err) = rig.cida(&["ledger", "lease", &review, "--holder", "judge"]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = rig.cida(&["ledger", "release", &review, "--holder", "judge"]);
    assert_eq!(code, 0, "{err}");
    let (code, out, err) = rig.cida(&["ledger", "show", &review, "--json"]);
    assert_eq!(code, 0, "{err}");
    let shown: serde_json::Value = serde_json::from_str(&out).expect("json");
    assert!(shown["lease"].is_null(), "{out}");
    assert_eq!(shown["last_lease"]["holder"], "judge", "{out}");
    assert!(shown["last_lease"]["expires_at"].is_i64(), "{out}");
    let (code, text, err) = rig.cida(&["ledger", "show", &review]);
    assert_eq!(code, 0, "{err}");
    assert!(text.contains("last holder: judge (lease until "), "{text}");
}

#[test]
fn an_outcome_is_taken_only_from_the_holder_of_the_lease() {
    let rig = Rig::new("holder");
    let (_, review, base, commit) = under_review(&rig);

    let (code, err) = verdict(&rig, &review, &base, &commit, None);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("is not leased"), "{err}");

    let (code, _, err) = rig.cida(&["ledger", "lease", &review, "--holder", "judge"]);
    assert_eq!(code, 0, "{err}");
    let item = rig.ledger().get(&review).expect("get").expect("review");
    assert_eq!(item.lease.map(|lease| lease.pid), Some(0));
    for other in [None, Some("somebody")] {
        let (code, err) = verdict(&rig, &review, &base, &commit, other);
        assert_eq!(code, 1, "{err}");
        assert!(err.contains("held by judge"), "{err}");
    }

    let (code, err) = verdict(&rig, &review, &base, &commit, Some("judge"));
    assert_eq!(code, 0, "{err}");
    assert_eq!(rig.of_kind(ItemKind::Check).len(), 1);
}

#[test]
fn a_build_result_is_not_taken_by_ledger_outcome() {
    let rig = Rig::new("no-passed");
    let slice = rig.slice();
    let attempt = rig
        .ledger()
        .commission_attempt(&slice, 1000)
        .expect("attempt");
    let commit = rig.commit("work");
    let (code, _, err) = rig.cida(&["ledger", "lease", &attempt.id, "--holder", "agent"]);
    assert_eq!(code, 0, "{err}");

    let (code, _, err) = rig.cida(&[
        "ledger",
        "outcome",
        &attempt.id,
        "--outcome",
        "passed",
        "--commit",
        &commit,
    ]);
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("cida hand-in"), "{err}");
    assert!(rig.of_kind(ItemKind::Review).is_empty());
}

#[test]
fn an_outcome_names_only_a_commit_that_a_ref_keeps() {
    let rig = Rig::new("kept-only");
    // Never anywhere: the ledger was told so by the engine, the repository was not.
    let slice = rig.slice();
    let ledger = rig.ledger();
    let attempt = ledger.commission_attempt(&slice, 1000).expect("attempt");
    let made_up = "1".repeat(40);
    let passed = Outcome::Passed {
        commit_id: made_up.clone(),
        commit_ref: "refs/cida/attempts/gone".to_string(),
        base_commit: Some(rig.main()),
        builder: Some("agent".to_string()),
        builder_maker: Some("a".to_string()),
        builder_session: Some("build".to_string()),
        peak_kib: None,
    };
    let recorded = ledger
        .record_outcome(&attempt.id, passed, 1001)
        .expect("passed");
    let review = recorded.created[0].id.clone();
    let (code, _, err) = rig.cida(&["ledger", "lease", &review, "--holder", "judge"]);
    assert_eq!(code, 0, "{err}");
    let (code, err) = verdict(&rig, &review, &rig.main(), &made_up, Some("judge"));
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("no ref keeps"), "{err}");

    // A slice recorded as landed by hand: what main holds, and nothing else.
    let other = rig.slice();
    let landed = |commit: &str| {
        let (code, _, err) = rig.cida(&[
            "ledger",
            "outcome",
            &other,
            "--outcome",
            "landed",
            "--commit",
            commit,
        ]);
        (code, err)
    };
    let (code, err) = landed(&made_up);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("main does not hold"), "{err}");
    // Kept by cida and not on main: it has not landed, and what waits for the slice goes on
    // waiting.
    let commit = rig.commit("kept-only");
    rig.take(&commit).expect("kept");
    let (code, err) = landed(&commit);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("main does not hold"), "{err}");
    let item = rig.ledger().get(&other).expect("get").expect("slice");
    assert_ne!(item.state, ItemState::Terminal);
    // A forge that cannot be read says nothing about the commit: try again. A commit it does
    // not hold, above, is an answer.
    let main = rig.main();
    fs::rename(rig.forge(), rig.root.join("away")).expect("away");
    let (code, err) = landed(&main);
    assert_eq!(code, 75, "{err}");
    fs::rename(rig.root.join("away"), rig.forge()).expect("back");
    let (code, err) = landed(&main);
    assert_eq!(code, 0, "{err}");
}

#[test]
fn first_hand_ins_of_a_repository_side_by_side_are_all_kept() {
    let rig = Rig::new("side-by-side");
    let commit = rig.commit("one");
    std::thread::scope(|scope| {
        for n in 0..8 {
            let (rig, commit) = (&rig, &commit);
            scope.spawn(move || {
                let id = format!("att-{n}");
                rig.offer(commit, |offer| offer.item_id = &id)
                    .expect("kept");
            });
        }
    });
    assert_eq!(rig.kept_refs().lines().count(), 8);
}

#[test]
fn a_start_commit_that_is_kept_nowhere_is_refused() {
    let rig = Rig::new("lost-start");
    let commit = rig.commit("one");
    let lost = "0123456789012345678901234567890123456789";
    refused(
        rig.offer(&commit, |offer| offer.start_commit = Some(lost)),
        "is kept nowhere",
    );
}

/// ssh is told never to ask: a worker's repository behind ssh fails instead of waiting for a
/// passphrase.
#[test]
fn ssh_is_never_left_asking() {
    let rig = Rig::new("ssh");
    let slice = rig.slice();
    let (code, _, err) = rig.piece(&["--holder", "agent"]);
    assert_eq!(code, 0, "{err}");
    let bin = rig.root.join("bin");
    let asked = rig.root.join("ssh-arguments");
    fs::create_dir_all(&bin).expect("bin");
    let ssh = bin.join("ssh");
    let stub = format!(
        "#!/bin/sh\necho \"$@\" >> '{}'\nexit 255\n",
        asked.display()
    );
    fs::write(&ssh, stub).expect("ssh");
    test_exe::make_executable(&ssh);
    let path = std::env::var("PATH").expect("PATH");

    // A commit that is not here yet, so that git has to go and ask.
    let commit = "1".repeat(40);
    let out = Command::new(env!("CARGO_BIN_EXE_cida"))
        .args(["hand-in", &slice, "--holder", "agent", "--from"])
        .args(["ssh://example.invalid/work.git", "--commit", &commit])
        .args(["--session", "s1"])
        .env("CIDA_FORGE_URL", &rig.forge_url)
        .env("CIDA_WORK_ROOT", &rig.work_root)
        .env("CIDA_LEDGER_DIR", rig.root.join("ledger"))
        .env("PATH", format!("{}:{path}", bin.display()))
        .env_remove("GIT_SSH")
        .env_remove("GIT_SSH_COMMAND")
        .output()
        .expect("cida");
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let asked = fs::read_to_string(asked).expect("ssh ran");
    assert!(asked.contains("-oBatchMode=yes"), "{asked}");
}

/// The lease is looked at again in the write that records the result: who lost the piece while
/// its commit was fetched records nothing, and whoever holds it now hands theirs in.
#[test]
fn a_piece_lost_while_its_commit_is_fetched_takes_no_result() {
    let rig = Rig::new("lost-lease");
    let slice = rig.slice();
    let (code, piece, err) = rig.piece(&["--holder", "agent"]);
    assert_eq!(code, 0, "{err}");
    let attempt = piece["attempt"].as_str().expect("attempt").to_string();
    let commit = rig.commit("work");

    // A git that passes the piece on to somebody else when the worker's commit is fetched.
    let bin = rig.root.join("bin");
    fs::create_dir_all(&bin).expect("bin");
    let real = Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .expect("sh");
    let real = String::from_utf8_lossy(&real.stdout).trim().to_string();
    let cida = env!("CARGO_BIN_EXE_cida");
    let stub = format!(
        "#!/bin/sh\ncase \"$*\" in *protocol.ext*)\n\
         '{cida}' ledger release {attempt} --holder agent >/dev/null || exit 1\n\
         '{cida}' take {attempt} --holder other --zone private >/dev/null || exit 1\n\
         esac\nexec '{real}' \"$@\"\n"
    );
    fs::write(bin.join("git"), stub).expect("git");
    test_exe::make_executable(&bin.join("git"));
    let path = std::env::var("PATH").expect("PATH");
    let out = Command::new(cida)
        .args(["hand-in", &slice, "--holder", "agent", "--session", "s1"])
        .args(["--from", &rig.worker_dir, "--commit", &commit])
        .env("CIDA_FORGE_URL", &rig.forge_url)
        .env("CIDA_WORK_ROOT", &rig.work_root)
        .env("CIDA_LEDGER_DIR", rig.root.join("ledger"))
        .env("PATH", format!("{}:{path}", bin.display()))
        .output()
        .expect("cida");

    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("held by other"), "{err}");
    assert_eq!(rig.lease_of(&attempt).expect("lease").0, "other");
    assert!(rig.of_kind(ItemKind::Review).is_empty());

    let (code, _, err) = rig.hand_in(&attempt, &commit, "other");
    assert_eq!(code, 0, "{err}");
}

/// `cida take` of the private zone with a git that answers `ls-remote` as `answer` says for
/// each argument list; the repositories it was asked about.
fn take_asking(rig: &Rig, answer: &str) -> (i32, String, String, Vec<String>) {
    let bin = rig.root.join("bin");
    let asked = rig.root.join("asked");
    fs::create_dir_all(&bin).expect("bin");
    let real = Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .expect("sh");
    let real = String::from_utf8_lossy(&real.stdout).trim().to_string();
    let stub = format!(
        "#!/bin/sh\ncase \"$*\" in *ls-remote*)\necho \"$*\" >> '{}'\n{answer}\nesac\n\
         exec '{real}' \"$@\"\n",
        asked.display()
    );
    fs::write(bin.join("git"), stub).expect("git");
    test_exe::make_executable(&bin.join("git"));
    let path = std::env::var("PATH").expect("PATH");
    let out = Command::new(env!("CARGO_BIN_EXE_cida"))
        .args(["take", "--holder", "agent", "--zone", "private"])
        .env("CIDA_FORGE_URL", &rig.forge_url)
        .env("CIDA_WORK_ROOT", &rig.work_root)
        .env("CIDA_LEDGER_DIR", rig.root.join("ledger"))
        .env("PATH", format!("{}:{path}", bin.display()))
        .output()
        .expect("cida");
    let asked = fs::read_to_string(asked).unwrap_or_default();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        asked.lines().map(str::to_string).collect(),
    )
}

/// A forge that hangs costs its time limit once, however many pieces wait. 124 is what the
/// limit of a git command ends with.
#[test]
fn a_forge_that_hangs_is_asked_once() {
    let rig = Rig::new("hangs");
    for _ in 0..3 {
        rig.slice();
    }
    let (code, _, err, asked) = take_asking(&rig, "exit 124");
    assert_eq!(code, 75, "{err}");
    assert!(err.contains("the forge does not answer"), "{err}");
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(rig.of_kind(ItemKind::Attempt).is_empty(), "taken");
}

/// One repository that cannot be read is asked once and holds up no other.
#[test]
fn a_repository_that_cannot_be_read_is_asked_once() {
    let rig = Rig::new("gone");
    let class = SliceClass {
        zone: cida::ledger::model::Zone::Private,
        work_kind: cida::ledger::model::WorkKind::AgenticCoding,
    };
    for at in 0..3 {
        rig.ledger()
            .add_slice(
                "org/gone",
                "add work",
                None,
                Some("add a work file"),
                &[],
                None,
                None,
                class,
                500 + at,
            )
            .expect("slice");
    }
    let gone = "case \"$*\" in *org/gone*) exit 128;; esac";
    let (code, _, err, asked) = take_asking(&rig, gone);
    assert_eq!(code, 75, "{err}");
    assert!(err.contains("cannot read org/gone"), "{err}");
    assert_eq!(asked.len(), 1, "{asked:?}");

    rig.slice();
    fs::remove_file(rig.root.join("asked")).expect("asked");
    let (code, out, err, asked) = take_asking(&rig, gone);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("repository: org/repo"), "{out}");
    assert!(err.contains("its pieces were passed over"), "{err}");
    assert_eq!(asked.len(), 2, "{asked:?}");
}

#[test]
fn the_text_answers_say_what_a_person_needs() {
    let rig = Rig::new("words");
    let slice = rig.slice();
    let take = [
        "take", "--zone", "private", "--holder", "agent", "--ttl", "600",
    ];
    let (code, first, err) = rig.cida(&take);
    assert_eq!(code, 0, "{err}");
    assert!(first.contains(" (10 min left)"), "{first}");
    assert!(
        !first.contains("start:") && !first.contains("requires:"),
        "{first}"
    );
    let mut named = take.to_vec();
    named.insert(1, &slice);
    let (code, again, err) = rig.cida(&named);
    assert_eq!(code, 0, "{err}");
    assert!(again.starts_with("renewed att-"), "{again}");
    assert_eq!(again.lines().count(), 1, "{again}");

    let (_, list, _) = rig.cida(&["ledger", "list"]);
    assert!(
        list.starts_with("id\tkind\tstate\trepository\tresult\n"),
        "{list}"
    );
    let waiting = list
        .lines()
        .find(|line| line.starts_with(&slice))
        .expect("the slice");
    assert!(!waiting.ends_with("\t-"), "{list}");

    let rig = Rig::new("words-review");
    let (_, review, _, commit) = under_review(&rig);
    let (_, list, _) = rig.cida(&["ledger", "list", "--kind", "attempt"]);
    assert!(list.contains("\thanded in"), "{list}");
    // The line that hands a reader the commit does so.
    let (_, shown, _) = rig.cida(&["ledger", "show", &review]);
    let line = shown
        .lines()
        .find_map(|line| line.strip_prefix("read it: "))
        .expect("how to read it");
    let run = std::process::Command::new("sh")
        .args(["-c", line])
        .current_dir(&rig.root)
        .output()
        .expect("sh");
    assert!(run.status.success(), "{line}: {run:?}");
    assert_eq!(git(&rig.root.join("read"), &["rev-parse", "HEAD"]), commit);
}
