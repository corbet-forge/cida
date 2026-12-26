//! Real-process crash tests (SIGKILL between outcome and successor, SIGKILL after atomic
//! commit, real dead-PID lease reclamation) and end-to-end `cida ledger` CLI tests.

#[path = "../../testsupport/folders.rs"]
mod testsupport;

use cida::ledger::model::{ItemKind, ItemState, Outcome};
use cida::ledger::Ledger;
use std::fs;
use std::io::{BufRead as _, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const CLASS: cida::ledger::model::SliceClass = cida::ledger::model::SliceClass {
    zone: cida::ledger::model::Zone::Private,
    work_kind: cida::ledger::model::WorkKind::AgenticCoding,
};

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!(
        "cida-ledger-crash-cli-{label}-{}-{n}",
        std::process::id()
    ));
    testsupport::gone_with_the_test(&p);
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).expect("create temp dir");
    p
}

fn cida_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_cida"))
}

/// Child helper invoked via `std::env::current_exe()` in crash tests.
/// When invoked normally by `cargo test` without `CIDA_TEST_CRASH_MODE`, it returns immediately.
#[test]
fn crash_child_helper() {
    let Ok(mode) = std::env::var("CIDA_TEST_CRASH_MODE") else {
        return;
    };
    let dir = PathBuf::from(std::env::var("CIDA_TEST_CRASH_DIR").expect("dir"));
    let item_id = std::env::var("CIDA_TEST_CRASH_ITEM").expect("item");
    let ledger = Ledger::open(&dir);

    let outcome = Outcome::Passed {
        builder_session: None,
        base_commit: None,
        commit_id: "c0ffee1234".to_string(),
        commit_ref: format!("refs/cida/attempts/{item_id}"),
        builder: Some("builder-crash".to_string()),
        builder_maker: Some("maker-a".to_string()),
        peak_kib: Some(4096),
    };

    match mode.as_str() {
        "split-between-outcome-and-successor" => {
            // Persist ONLY the outcome (simulating a crash window between outcome and successor),
            // signal the parent, then block until the parent sends SIGKILL.
            ledger
                .persist_outcome_only_for_crash_test(&item_id, outcome, 200)
                .expect("persist outcome");
            println!("READY_TO_KILL");
            std::thread::sleep(Duration::from_secs(60));
        }
        "after-atomic-commit" => {
            // Persist outcome + successor atomically, signal parent, then block until SIGKILL
            // before returning to the caller.
            ledger
                .record_outcome(&item_id, outcome, 200)
                .expect("atomic record_outcome");
            println!("READY_TO_KILL");
            std::thread::sleep(Duration::from_secs(60));
        }
        other => panic!("unknown CIDA_TEST_CRASH_MODE: {other}"),
    }
}

fn spawn_and_kill_child(mode: &str, dir: &PathBuf, item_id: &str) {
    let exe = std::env::current_exe().expect("current exe");
    let mut child = Command::new(exe)
        .args(["--exact", "crash_child_helper", "--nocapture"])
        .env("CIDA_TEST_CRASH_MODE", mode)
        .env("CIDA_TEST_CRASH_DIR", dir)
        .env("CIDA_TEST_CRASH_ITEM", item_id)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn crash child");

    let stdout = child.stdout.take().expect("stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let mut ready = false;
    while reader.read_line(&mut line).expect("read child line") > 0 {
        if line.trim() == "READY_TO_KILL" {
            ready = true;
            break;
        }
        line.clear();
    }
    assert!(ready, "crash child exited before READY_TO_KILL");

    // Hard SIGKILL of the child process.
    child.kill().expect("SIGKILL child");
    let status = child.wait().expect("wait child");
    assert!(!status.success(), "killed child must not exit 0");
}

#[test]
fn crash_between_outcome_and_successor_recovers_exactly_one_successor() {
    let dir = temp_dir("sigkill-between");
    let ledger = Ledger::open(&dir);
    let ord = ledger
        .add_order("corbet-forge/cida", "crash order", None, 100)
        .unwrap();
    let slc = ledger
        .add_slice(
            "corbet-forge/cida",
            "crash slice",
            Some(&ord.id),
            None,
            &[],
            Some("base0000"),
            None,
            CLASS,
            101,
        )
        .unwrap();
    let att = ledger.commission_attempt(&slc.id, 102).unwrap();

    // Kill real child process right between recording the outcome and creating its successor.
    spawn_and_kill_child("split-between-outcome-and-successor", &dir, &att.id);

    // Restart: open fresh handle, reconcile, verify EXACTLY ONE Review successor exists.
    let restarted = Ledger::open(&dir);
    let rep = restarted.reconcile(205).unwrap();
    assert_eq!(rep.created_missing_successors.len(), 1);

    let reviews = restarted
        .list(None, Some(ItemKind::Review), None, None)
        .unwrap();
    assert_eq!(reviews.len(), 1, "must have exactly one successor review");
    assert_eq!(reviews[0].parent_id.as_deref(), Some(att.id.as_str()));

    // Running reconcile again is idempotent: STILL exactly one successor.
    let rep2 = restarted.reconcile(206).unwrap();
    assert!(rep2.is_empty());
    assert_eq!(
        restarted
            .list(None, Some(ItemKind::Review), None, None)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn crash_after_atomic_commit_and_caller_retry_keeps_exactly_one_successor() {
    let dir = temp_dir("sigkill-atomic");
    let ledger = Ledger::open(&dir);
    let slc = ledger
        .add_slice(
            "corbet-forge/cida",
            "atomic slice",
            None,
            None,
            &[],
            Some("base0000"),
            None,
            CLASS,
            101,
        )
        .unwrap();
    let att = ledger.commission_attempt(&slc.id, 102).unwrap();

    spawn_and_kill_child("after-atomic-commit", &dir, &att.id);

    // Restart: outcome + successor already exist atomically.
    let restarted = Ledger::open(&dir);
    assert!(restarted.reconcile(205).unwrap().is_empty());

    // Simulating a caller retrying the exact same record_outcome after the crash is idempotent.
    let retry = restarted
        .record_outcome(
            &att.id,
            Outcome::Passed {
                builder_session: None,
                base_commit: None,
                commit_id: "c0ffee1234".to_string(),
                commit_ref: format!("refs/cida/attempts/{}", att.id),
                builder: Some("builder-crash".to_string()),
                builder_maker: Some("maker-a".to_string()),
                peak_kib: Some(4096),
            },
            206,
        )
        .unwrap();
    assert_eq!(retry.created.len(), 1);
    assert_eq!(
        restarted
            .list(None, Some(ItemKind::Review), None, None)
            .unwrap()
            .len(),
        1,
        "caller retry must never duplicate the successor"
    );
}

#[test]
fn reconcile_reclaims_lease_of_real_sigkilled_os_process() {
    let dir = temp_dir("real-pid-reconcile");
    let ledger = Ledger::open(&dir);
    let slc = ledger
        .add_slice(
            "corbet-forge/cida",
            "live pid slice",
            None,
            None,
            &[],
            None,
            None,
            CLASS,
            100,
        )
        .unwrap();

    let mut sleeper = Command::new("sleep")
        .arg("60")
        .spawn()
        .expect("spawn sleep");
    let pid = sleeper.id();

    ledger
        .acquire_lease(&slc.id, "real-worker", pid, 3600, 100)
        .unwrap();

    // While sleeper is alive, reconcile keeps it Running.
    assert!(ledger.reconcile(110).unwrap().is_empty());
    assert_eq!(
        ledger.get(&slc.id).unwrap().unwrap().state,
        ItemState::Running
    );

    // SIGKILL sleeper and reap it; now reconcile returns the slice to Ready.
    sleeper.kill().expect("kill sleep");
    let _ = sleeper.wait();

    let rep = ledger.reconcile(115).unwrap();
    assert_eq!(rep.reclaimed_dead_pid, vec![slc.id.clone()]);
    assert_eq!(
        ledger.get(&slc.id).unwrap().unwrap().state,
        ItemState::Ready
    );
}

/// A commit on main of the repository `name` of a forge in `forge`.
fn landed_commit(forge: &std::path::Path, name: &str) -> String {
    let repository = forge.join(format!("{name}.git"));
    std::fs::create_dir_all(&repository).expect("repository");
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&repository)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    git(&["init", "-q", "--bare"]);
    let tree = git(&["hash-object", "-w", "-t", "tree", "/dev/null"]);
    let commit = git(&["commit-tree", &tree, "-m", name]);
    git(&["update-ref", "refs/heads/main", &commit]);
    commit
}

#[test]
fn cli_add_order_add_slice_show_list_why_and_order_guard() {
    let dir = temp_dir("cli-e2e");
    let bin = cida_bin();
    // What is recorded as landed by hand has to be on the forge's main.
    let work_root = dir.join("work");
    let forge = dir.join("forge");
    let landed_lib = landed_commit(&forge, "corbet-forge/cidl");
    let landed_core = landed_commit(&forge, "corbet-forge/cida");

    let run = |args: &[&str]| {
        Command::new(&bin)
            .arg("ledger")
            .args(args)
            .env("CIDA_LEDGER_DIR", &dir)
            .env("CIDA_WORK_ROOT", &work_root)
            .env("CIDA_FORGE_URL", "https://git.example.org")
            .env("GIT_CONFIG_COUNT", "1")
            .env(
                "GIT_CONFIG_KEY_0",
                format!("url.{}/.insteadOf", forge.display()),
            )
            .env("GIT_CONFIG_VALUE_0", "https://git.example.org/")
            .output()
            .expect("run cida ledger")
    };

    // An order names who asked for it, spelled out.
    for asked in [&[][..], &["--requested-by", "Ada@git.example.org"][..]] {
        let out = run(&[&["add-order", "--repo", "corbet-forge/cida"][..], asked].concat());
        assert_eq!(out.status.code(), Some(2), "{out:?}");
    }

    // add-order
    let out = run(&[
        "add-order",
        "--repo",
        "corbet-forge/cida",
        "--requested-by",
        "ada@git.example.org",
        "--title",
        "engine core",
        "--id",
        "ord-1",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout)
        .contains("ord-1 order ready git.example.org/corbet-forge/cida"));
    let out = run(&["show", "ord-1"]);
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("requested_by: ada@git.example.org"),
        "{out:?}"
    );

    // add-slice (prereq in another repo)
    let out = run(&[
        "add-slice",
        "--zone",
        "private",
        "--work-kind",
        "agentic-coding",
        "--repo",
        "corbet-forge/cidl",
        "--title",
        "shared types",
        "--id",
        "slc-lib",
    ]);
    assert!(out.status.success());

    // add-slice depending on slc-lib, belonging to ord-1
    let out = run(&[
        "add-slice",
        "--zone",
        "private",
        "--work-kind",
        "agentic-coding",
        "--repo",
        "corbet-forge/cida",
        "--order",
        "ord-1",
        "--title",
        "ledger core",
        "--after",
        "slc-lib",
        "--id",
        "slc-core",
    ]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("slc-core slice waiting"));

    // list --state waiting shows slc-core
    let out = run(&["list", "--state", "waiting"]);
    assert!(out.status.success());
    let list_waiting = String::from_utf8_lossy(&out.stdout);
    assert!(list_waiting.contains("slc-core"));
    // slc-lib is named as what slc-core waits for, but it has no line of its own.
    assert!(!list_waiting.lines().any(|line| line.starts_with("slc-lib")));

    // why slc-core names prerequisite slc-lib
    let out = run(&["why", "slc-core"]);
    assert!(out.status.success());
    let why_text = String::from_utf8_lossy(&out.stdout);
    assert!(why_text.contains("waiting on prerequisites"));
    assert!(why_text.contains("slc-lib"));

    // lease slc-lib -> why slc-lib names lease holder
    let out = run(&[
        "lease",
        "slc-lib",
        "--holder",
        "builder-7",
        "--pid",
        &std::process::id().to_string(),
        "--ttl",
        "600",
    ]);
    assert!(out.status.success());
    let out = run(&["why", "slc-lib"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("builder-7"));

    // hold slc-core -> why slc-core names hold reason
    let out = run(&[
        "hold",
        "slc-core",
        "--reason",
        "waiting on owner decision",
        "--owner",
        "lead",
    ]);
    assert!(out.status.success());
    let out = run(&["why", "slc-core"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("waiting on owner decision"));
    let out = run(&["unhold", "slc-core"]);
    assert!(out.status.success());

    // show --json returns valid JSON with expected fields
    let out = run(&["show", "slc-core", "--json"]);
    assert!(out.status.success());
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid JSON from show");
    assert_eq!(doc["id"], "slc-core");
    assert_eq!(doc["state"], "waiting");

    // Mark ord-1 plan_empty=true, then try outcome done -> MUST FAIL while slc-core is unlanded!
    let out = run(&["plan-empty", "ord-1"]);
    assert!(out.status.success());
    let out = run(&["outcome", "ord-1", "--outcome", "done"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot become done"));

    // Land slc-lib -> slc-core becomes ready!
    let out = run(&[
        "outcome",
        "slc-lib",
        "--outcome",
        "landed",
        "--commit",
        &landed_lib,
        "--holder",
        "builder-7",
    ]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("released=slc-core"));

    // Land slc-core -> now ord-1 CAN become done!
    let out = run(&[
        "outcome",
        "slc-core",
        "--outcome",
        "landed",
        "--commit",
        &landed_core,
    ]);
    assert!(out.status.success());
    let out = run(&["outcome", "ord-1", "--outcome", "done"]);
    assert!(out.status.success());

    // rules prints markdown table
    let out = run(&["rules"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("attempt-failed-transport"));
}

#[test]
fn every_ledger_subcommand_answers_help() {
    for sub in [
        "add-order",
        "add-slice",
        "show",
        "list",
        "why",
        "reconcile",
        "rules",
        "start-slice",
        "lease",
        "renew",
        "release",
        "hold",
        "unhold",
        "plan-empty",
        "supersede",
        "outcome",
    ] {
        let run = Command::new(cida_bin())
            .args(["ledger", sub, "--help"])
            .output()
            .expect("run cida");
        let said = String::from_utf8_lossy(&run.stdout);
        assert_eq!(run.status.code(), Some(0), "{sub}: {run:?}");
        assert!(
            said.starts_with(&format!("usage: cida ledger {sub} ")),
            "{sub}: {said}"
        );
    }
}
