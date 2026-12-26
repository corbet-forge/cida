//! Ledger defects found by an independent read of the engine's core. Each test states the wanted
//! behaviour and failed before its repair.

#[path = "../../testsupport/folders.rs"]
mod testsupport;

use cida::ledger::model::*;
use cida::ledger::store::{load_store, log_path, seq_path};
use cida::ledger::{Abandonment, Ledger};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

const CLASS: cida::ledger::model::SliceClass = cida::ledger::model::SliceClass {
    zone: cida::ledger::model::Zone::Private,
    work_kind: cida::ledger::model::WorkKind::AgenticCoding,
};

static DIRS: AtomicUsize = AtomicUsize::new(0);

fn dir(label: &str) -> PathBuf {
    let n = DIRS.fetch_add(1, Ordering::SeqCst);
    let d = std::env::temp_dir().join(format!("cida-repairs-{}-{label}-{n}", std::process::id()));
    testsupport::gone_with_the_test(&d);
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).expect("temp dir");
    d
}

fn slice(l: &Ledger, repo: &str, after: &[String], base: Option<&str>) -> WorkItem {
    l.add_slice(repo, "t", None, None, after, base, None, CLASS, 1)
        .expect("slice")
}

fn passed(commit: &str) -> Outcome {
    Outcome::Passed {
        commit_id: commit.into(),
        commit_ref: String::new(),
        base_commit: None,
        builder: None,
        builder_maker: Some("a".into()),
        builder_session: None,
        peak_kib: None,
    }
}

fn land(base: &str, tip: &str) -> Outcome {
    Outcome::Land {
        reviewer: "r".into(),
        reviewer_kind: Default::default(),
        reviewer_maker: "b".into(),
        reviewed_base: base.into(),
        reviewed_tip: tip.into(),
        reviewer_session: None,
    }
}

/// Record `outcome` and give the successor it created.
fn next(l: &Ledger, id: &str, outcome: Outcome) -> WorkItem {
    l.record_outcome(id, outcome, 2).expect("outcome").created[0].clone()
}

/// Build, review and check a slice; returns the landing.
fn to_landing(l: &Ledger, slice: &str, base: &str, tip: &str) -> WorkItem {
    let attempt = l.commission_attempt(slice, 2).expect("attempt");
    let review = next(l, &attempt.id, passed(tip));
    let check = next(l, &review.id, land(base, tip));
    next(l, &check.id, Outcome::Green)
}

#[test]
fn compaction_failure_does_not_fail_a_durable_write() {
    let d = dir("compaction-failure");
    let l = Ledger::open(&d).with_compact_threshold(1);
    // A directory where the temporary snapshot goes: compaction cannot create its file.
    fs::create_dir_all(d.join(format!("ledger.snap.json.tmp.{}", std::process::id()))).unwrap();
    let written = l.add_order("o/r", "t", Some("ord-x"), 1);
    assert!(l.get("ord-x").unwrap().is_some(), "the write is durable");
    assert!(
        written.is_ok(),
        "so the caller is not told it failed: {written:?}"
    );
}

#[test]
fn reader_beside_compaction_sees_every_write() {
    let d = dir("reader-beside-compaction");
    let l = Ledger::open(&d).with_compact_threshold(2);
    for _ in 0..200 {
        l.add_order("o/r", "t", None, 1).unwrap();
    }
    let stop = Arc::new(AtomicBool::new(false));
    let (stopped, watched) = (stop.clone(), d.clone());
    let reader = std::thread::spawn(move || {
        let (mut reads, mut back, mut errors, mut last) = (0u64, 0u64, 0u64, 0u64);
        let mut message = String::new();
        while !stopped.load(Ordering::Relaxed) {
            reads += 1;
            match load_store(&watched) {
                Ok(s) => {
                    back += u64::from(s.state.seq < last);
                    last = last.max(s.state.seq);
                }
                Err(e) => {
                    errors += 1;
                    message = e.to_string();
                }
            }
        }
        (reads, back, errors, message)
    });
    for _ in 0..600 {
        l.add_order("o/r", "t", None, 1).unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    let (reads, back, errors, message) = reader.join().unwrap();
    assert_eq!(
        (back, errors),
        (0, 0),
        "of {reads} reads, last error: {message}"
    );
}

#[test]
fn concurrent_writers_lose_no_update() {
    let d = dir("concurrent-writers");
    let writers: Vec<_> = (0..4)
        .map(|_| {
            let d = d.clone();
            std::thread::spawn(move || {
                let l = Ledger::open(d).with_compact_threshold(3);
                for _ in 0..50 {
                    l.add_order("o/r", "t", None, 1).unwrap();
                }
            })
        })
        .collect();
    for w in writers {
        w.join().unwrap();
    }
    assert_eq!(Ledger::open(&d).snapshot().unwrap().items.len(), 200);
}

#[test]
fn records_cut_off_at_a_record_boundary_are_noticed() {
    let d = dir("lost-records");
    let l = Ledger::open(&d);
    l.add_order("o/r", "t", None, 1).unwrap();
    let kept = fs::metadata(log_path(&d)).unwrap().len();
    let s = slice(&l, "o/r", &[], None);
    let log = fs::OpenOptions::new()
        .write(true)
        .open(log_path(&d))
        .unwrap();
    log.set_len(kept).unwrap();

    let read = l.get(&s.id);
    assert!(read.is_err(), "an fsynced item vanished silently: {read:?}");
    let again = l.add_slice("o/other", "t", None, None, &[], None, None, CLASS, 1);
    assert!(
        again.is_err(),
        "its id must not be given out again: {again:?}"
    );
}

#[test]
fn cut_at_every_byte_keeps_a_prefix() {
    let d = dir("cut-every-byte");
    let l = Ledger::open(&d);
    let s = slice(&l, "o/r", &[], Some("b"));
    to_landing(&l, &s.id, "b", "c");
    let raw = fs::read(log_path(&d)).unwrap();
    for n in 0..=raw.len() {
        // A crash while writing: the counter is only as far as the records that are whole.
        let whole = raw[..n].iter().filter(|&&b| b == b'\n').count();
        fs::write(log_path(&d), &raw[..n]).unwrap();
        fs::write(seq_path(&d), format!("{whole}\n")).unwrap();
        let state = load_store(&d).unwrap().state;
        for item in state.items.values() {
            if item.state == ItemState::Terminal {
                assert!(!item.successor_ids.is_empty(), "cut at {n}: {item:?}");
                assert!(item
                    .successor_ids
                    .iter()
                    .all(|id| state.items.contains_key(id)));
            }
        }
        if n % 97 == 0 {
            l.add_order("o/r", "t", None, 1).unwrap();
            load_store(&d).unwrap();
        }
    }
}

#[test]
fn landing_records_only_the_reviewed_commit() {
    let l = Ledger::open(dir("landed-commit"));
    let s = slice(&l, "o/r", &[], Some("b"));
    let landing = to_landing(&l, &s.id, "b", "reviewed");
    let recorded = l.record_outcome(
        &landing.id,
        Outcome::Landed {
            commit_id: "something-else".into(),
        },
        9,
    );
    assert!(recorded.is_err(), "{recorded:?}");
    assert!(l.get(&s.id).unwrap().unwrap().outcome.is_none());
}

#[test]
fn slice_with_open_work_cannot_be_marked_landed() {
    let l = Ledger::open(dir("landed-by-hand"));
    let s = slice(&l, "o/r", &[], Some("b"));
    l.commission_attempt(&s.id, 2).unwrap();
    let recorded = l.record_outcome(
        &s.id,
        Outcome::Landed {
            commit_id: "zzz".into(),
        },
        9,
    );
    assert!(recorded.is_err(), "{recorded:?}");
}

#[test]
fn unknown_builder_maker_cannot_pass_review() {
    let l = Ledger::open(dir("unknown-maker"));
    let s = slice(&l, "o/r", &[], Some("b"));
    let attempt = l.commission_attempt(&s.id, 2).unwrap();
    let review = next(
        &l,
        &attempt.id,
        Outcome::Passed {
            commit_id: "c".into(),
            commit_ref: String::new(),
            base_commit: None,
            builder: Some("x".into()),
            builder_maker: None,
            builder_session: None,
            peak_kib: None,
        },
    );
    let recorded = l.record_outcome(&review.id, land("b", "c"), 3);
    assert!(recorded.is_err(), "independence unknown: {recorded:?}");
}

#[test]
fn abandoned_attempt_leaves_the_slice_startable() {
    let l = Ledger::open(dir("abandoned-attempt"));
    let s = slice(&l, "o/r", &[], Some("b"));
    let first = l.commission_attempt(&s.id, 2).unwrap();
    l.record_outcome(
        &first.id,
        Outcome::Abandoned {
            reason: "x".into(),
            by: "y".into(),
        },
        3,
    )
    .unwrap();
    l.reconcile(4).unwrap();
    let again = l.commission_attempt(&s.id, 5);
    assert!(
        again.is_ok(),
        "ready but can never be started: {again:?}; {}",
        l.why(&s.id, 5).unwrap().summary
    );
}

#[test]
fn replan_order_cannot_finish_while_its_slice_is_whole() {
    let l = Ledger::open(dir("replan-done"));
    let s = slice(&l, "o/r", &[], Some("b"));
    let mut item = l.commission_attempt(&s.id, 2).unwrap();
    for _ in 0..3 {
        item = next(
            &l,
            &item.id,
            Outcome::Failed {
                class: FailureClass::Build,
                reason: "x".into(),
            },
        );
    }
    assert_eq!(item.kind, ItemKind::Order);
    l.set_order_plan_empty(&item.id, true, 5).unwrap();
    let done = l.record_outcome(&item.id, Outcome::Done, 6);
    l.reconcile(7).unwrap();
    assert!(done.is_err(), "done although the slice was never split");
    let commission = l.commission_attempt(&s.id, 8);
    assert!(
        commission.is_err(),
        "the replan is still open: {commission:?}"
    );
}

fn abandoned() -> Outcome {
    Outcome::Abandoned {
        reason: "wrong idea".into(),
        by: "owner".into(),
    }
}

#[test]
fn abandoned_slice_does_not_land() {
    let l = Ledger::open(dir("abandoned-slice"));
    let s = slice(&l, "o/r", &[], Some("b"));
    let landing = to_landing(&l, &s.id, "b", "c");
    l.record_outcome(&s.id, abandoned(), 3).unwrap();
    l.reconcile(4).unwrap();
    let state = l.get(&landing.id).unwrap().unwrap().state;
    assert_ne!(
        state,
        ItemState::Ready,
        "landing of an abandoned slice is still ready"
    );
    assert!(l.acquire_lease(&landing.id, "w", 0, 60, 5).is_err());
}

#[test]
fn abandoned_slice_takes_along_what_follows_its_running_job() {
    let l = Ledger::open(dir("abandoned-running"));
    let s = slice(&l, "o/r", &[], Some("b"));
    let attempt = l.commission_attempt(&s.id, 2).unwrap();
    l.acquire_lease(&attempt.id, "w", 0, 60, 3).unwrap();
    l.record_outcome(&s.id, abandoned(), 3).unwrap();
    let review = next(&l, &attempt.id, passed("c"));
    assert_eq!(review.state, ItemState::Terminal, "{review:?}");
}

#[test]
fn landing_that_succeeded_counts_although_the_slice_was_abandoned_meanwhile() {
    let l = Ledger::open(dir("landed-anyway"));
    let s = slice(&l, "o/r", &[], Some("b"));
    let landing = to_landing(&l, &s.id, "b", "c");
    l.acquire_lease(&landing.id, "w", 0, 60, 3).unwrap();
    l.record_outcome(&s.id, abandoned(), 3).unwrap();
    l.record_outcome(
        &landing.id,
        Outcome::Landed {
            commit_id: "c".into(),
        },
        4,
    )
    .unwrap();
    let outcome = l.get(&s.id).unwrap().unwrap().outcome;
    assert!(
        matches!(outcome, Some(Outcome::Landed { .. })),
        "the commit is on main: {outcome:?}"
    );
}

#[test]
fn held_slice_does_not_land() {
    let l = Ledger::open(dir("held-slice"));
    let s = slice(&l, "o/r", &[], Some("b"));
    let landing = to_landing(&l, &s.id, "b", "c");
    l.hold(&s.id, "stop", Some("owner"), None, 3).unwrap();
    assert!(
        l.acquire_lease(&landing.id, "w", 0, 60, 4).is_err(),
        "landing of a held slice can start"
    );
    assert!(
        l.unhold(&landing.id, 5).is_err(),
        "the slice's hold covers it"
    );
    l.unhold(&s.id, 6).unwrap();
    l.acquire_lease(&landing.id, "w", 0, 60, 7).unwrap();
}

#[test]
fn hold_on_a_running_item_carries_to_its_successor() {
    let l = Ledger::open(dir("held-running"));
    let s = slice(&l, "o/r", &[], Some("b"));
    let attempt = l.commission_attempt(&s.id, 2).unwrap();
    l.acquire_lease(&attempt.id, "w", 0, 60, 3).unwrap();
    l.hold(&attempt.id, "stop", Some("owner"), None, 3).unwrap();
    let review = next(&l, &attempt.id, passed("c"));
    assert_eq!(
        review.state,
        ItemState::Held,
        "hold vanished: {}",
        review.state
    );
}

#[test]
fn hold_on_a_running_item_survives_a_lost_run() {
    let l = Ledger::open(dir("held-lost"));
    let s = slice(&l, "o/r", &[], Some("b"));
    let attempt = l.commission_attempt(&s.id, 2).unwrap();
    l.acquire_lease(&attempt.id, "w", 0, 60, 3).unwrap();
    l.hold(&s.id, "stop", None, None, 4).unwrap();
    l.reconcile(1000).unwrap();
    let after = l.get(&attempt.id).unwrap().unwrap();
    assert_eq!(after.state, ItemState::Held, "{after:?}");
}

#[test]
fn dependents_of_an_abandoned_slice_are_held() {
    let l = Ledger::open(dir("abandoned-prerequisite"));
    let first = slice(&l, "o/lib", &[], None);
    let dependent = slice(&l, "o/app", std::slice::from_ref(&first.id), None);
    l.record_outcome(&first.id, abandoned(), 3).unwrap();
    l.reconcile(4).unwrap();
    let why = l.why(&dependent.id, 5).unwrap();
    assert_eq!(why.state, ItemState::Held, "{}", why.summary);
    assert!(why.summary.contains(&first.id), "{}", why.summary);
    assert!(
        l.unhold(&dependent.id, 6).is_err(),
        "it would only wait for ever"
    );

    let later = slice(&l, "o/app", std::slice::from_ref(&first.id), None);
    assert_eq!(later.state, ItemState::Held, "added after the fact");
}

fn replacement(id: &str, after: Vec<String>) -> NewSliceSpec {
    NewSliceSpec {
        id: Some(id.into()),
        title: "part".into(),
        brief: None,
        prerequisites: after,
    }
}

#[test]
fn supersede_refuses_a_prerequisite_cycle() {
    let l = Ledger::open(dir("supersede-cycle"));
    let big = slice(&l, "o/lib", &[], None);
    let dependent = slice(&l, "o/app", std::slice::from_ref(&big.id), None);
    let superseded =
        l.supersede_slice(&big.id, &[replacement("n1", vec![dependent.id.clone()])], 3);
    assert!(superseded.is_err(), "cycle accepted: {superseded:?}");
    assert!(l.get("n1").unwrap().is_none());
}

#[test]
fn slice_added_after_a_superseded_one_waits_on_its_replacements() {
    let l = Ledger::open(dir("after-superseded"));
    let big = slice(&l, "o/lib", &[], None);
    l.supersede_slice(&big.id, &[replacement("n1", vec![])], 3)
        .unwrap();
    l.record_outcome(
        "n1",
        Outcome::Landed {
            commit_id: "x".into(),
        },
        4,
    )
    .unwrap();
    let dependent = slice(&l, "o/app", std::slice::from_ref(&big.id), None);
    l.reconcile(5).unwrap();
    let why = l.why(&dependent.id, 6).unwrap();
    assert_eq!(why.state, ItemState::Ready, "{}", why.summary);
}

#[test]
fn replacing_a_slice_by_name_moves_its_dependents() {
    let l = Ledger::open(dir("supersede-named"));
    let big = slice(&l, "o/lib", &[], None);
    let dependent = slice(&l, "o/app", std::slice::from_ref(&big.id), None);
    let small = slice(&l, "o/lib", &[], None);
    l.record_outcome(
        &big.id,
        Outcome::Superseded {
            by: vec![small.id.clone()],
        },
        3,
    )
    .unwrap();
    let after = l.get(&dependent.id).unwrap().unwrap();
    assert_eq!(after.prerequisites, vec![small.id.clone()]);
}

/// Go round one repair path until the ledger stops it: the slice must end up held, with the
/// next step parked in its chain.
fn assert_bounded(name: &str, mut round: impl FnMut(&Ledger, &WorkItem, usize) -> WorkItem) {
    let l = Ledger::open(dir(name));
    let s = slice(&l, "o/r", &[], Some("b"));
    let mut current = l.commission_attempt(&s.id, 2).unwrap();
    for i in 0..60 {
        current = round(&l, &current, i);
        if current.state == ItemState::Held {
            let held = l.get(&s.id).unwrap().unwrap();
            assert_eq!(held.state, ItemState::Held, "{name}: the slice is held");
            let reason = held.hold.unwrap().reason;
            assert!(reason.contains("repair bound"), "{name}: {reason}");
            assert!(
                l.acquire_lease(&current.id, "w", 0, 60, 1_000_000).is_err(),
                "{name}: nothing of it starts"
            );
            return;
        }
    }
    panic!("{name}: 60 rounds and no bound; last {}", current.id);
}

fn fix(base: &str, tip: &str) -> Outcome {
    Outcome::Fix {
        reviewer: "r".into(),
        reviewer_kind: Default::default(),
        reviewer_maker: "b".into(),
        reviewed_base: base.into(),
        reviewed_tip: tip.into(),
        feedback: "no".into(),
        reviewer_session: None,
    }
}

#[test]
fn review_fix_rounds_are_bounded() {
    assert_bounded("fix", |l, attempt, i| {
        let tip = format!("c{i}");
        let review = next(l, &attempt.id, passed(&tip));
        next(l, &review.id, fix("b", &tip))
    });
}

#[test]
fn red_check_rounds_are_bounded() {
    assert_bounded("red", |l, attempt, i| {
        let tip = format!("c{i}");
        let review = next(l, &attempt.id, passed(&tip));
        let check = next(l, &review.id, land("b", &tip));
        next(l, &check.id, Outcome::Red { log: "x".into() })
    });
}

fn refused(reason: RefusalReason) -> Outcome {
    Outcome::Refused {
        reason,
        log: "moved".into(),
    }
}

#[test]
fn landing_conflict_rounds_are_bounded() {
    assert_bounded("conflict", |l, attempt, i| {
        let tip = format!("c{i}");
        let review = next(l, &attempt.id, passed(&tip));
        let check = next(l, &review.id, land("b", &tip));
        let landing = next(l, &check.id, Outcome::Green);
        next(l, &landing.id, refused(RefusalReason::Conflict))
    });
}

#[test]
fn transport_retries_are_bounded() {
    assert_bounded("transport", |l, attempt, _| {
        next(
            l,
            &attempt.id,
            Outcome::Failed {
                class: FailureClass::Transport,
                reason: "x".into(),
            },
        )
    });
}

#[test]
fn invalid_reviews_are_bounded() {
    assert_bounded("invalid", |l, item, i| {
        if i == 0 {
            next(l, &item.id, passed("c"))
        } else {
            next(l, &item.id, Outcome::Invalid { reason: "x".into() })
        }
    });
}

#[test]
fn queued_landings_are_bounded() {
    assert_bounded("queued", |l, item, i| {
        if i == 0 {
            let review = next(l, &item.id, passed("c"));
            let check = next(l, &review.id, land("b", "c"));
            next(l, &check.id, Outcome::Green)
        } else {
            next(
                l,
                &item.id,
                Outcome::Queued {
                    queue_ref: "q".into(),
                },
            )
        }
    });
}

#[test]
fn an_executor_that_keeps_giving_up_is_bounded() {
    let l = Ledger::open(dir("abandon-loop"));
    let s = slice(&l, "o/r", &[], Some("b"));
    for _ in 0..60 {
        let Ok(attempt) = l.commission_attempt(&s.id, 2) else {
            assert_eq!(l.get(&s.id).unwrap().unwrap().state, ItemState::Held);
            return;
        };
        l.record_outcome(&attempt.id, abandoned(), 3).unwrap();
    }
    panic!("60 attempts given up and started again");
}

#[test]
fn unholding_a_bound_slice_grants_new_rounds() {
    let l = Ledger::open(dir("new-rounds")).with_repair_bound(1);
    let s = slice(&l, "o/r", &[], Some("b"));
    let attempt = l.commission_attempt(&s.id, 2).unwrap();
    let transport = || Outcome::Failed {
        class: FailureClass::Transport,
        reason: "x".into(),
    };
    let second = next(&l, &attempt.id, transport());
    let third = l.record_outcome(&second.id, transport(), 3).unwrap();
    let bound = third.bound_reached.expect("said once, for the event");
    assert_eq!((bound.slice_id.as_str(), bound.rounds), (s.id.as_str(), 1));
    l.unhold(&s.id, 4).unwrap();
    let fourth = l
        .record_outcome(&third.created[0].id, transport(), 5)
        .unwrap();
    assert!(fourth.bound_reached.is_none(), "{fourth:?}");
}

fn attempt_base(item: &WorkItem) -> (Option<String>, Vec<String>) {
    let ItemDetails::Attempt(a) = &item.details else {
        panic!("{item:?} is no attempt");
    };
    (a.base_commit.clone(), a.required_commits.clone())
}

#[test]
fn attempts_carry_no_old_base_and_name_what_it_must_contain() {
    let l = Ledger::open(dir("fresh-base"));
    let lib = slice(&l, "o/lib", &[], Some("OLD"));
    let same = slice(&l, "o/lib", std::slice::from_ref(&lib.id), Some("OLD"));
    let other = slice(&l, "o/app", std::slice::from_ref(&lib.id), None);
    let landing = to_landing(&l, &lib.id, "OLD", "NEW");
    l.record_outcome(
        &landing.id,
        Outcome::Landed {
            commit_id: "NEW".into(),
        },
        9,
    )
    .unwrap();

    let in_lib = l.commission_attempt(&same.id, 10).unwrap();
    assert_eq!(attempt_base(&in_lib), (None, vec!["NEW".to_string()]));
    let in_app = l.commission_attempt(&other.id, 10).unwrap();
    assert_eq!(
        attempt_base(&in_app),
        (None, Vec::new()),
        "another repository"
    );

    // What follows keeps the demand, and takes no base over either.
    let review = next(&l, &in_lib.id, passed("c1"));
    let repair = next(&l, &review.id, fix("OLD", "c1"));
    assert_eq!(attempt_base(&repair), (None, vec!["NEW".to_string()]));
}

fn build_failed() -> Outcome {
    Outcome::Failed {
        class: FailureClass::Build,
        reason: "does not compile".into(),
    }
}

/// Fail a slice's attempts until the ledger asks for a replan; returns that order.
fn replan_of(l: &Ledger, slice_id: &str) -> WorkItem {
    let mut current = l.commission_attempt(slice_id, 2).unwrap();
    for _ in 0..3 {
        current = next(l, &current.id, build_failed());
    }
    assert_eq!(current.kind, ItemKind::Order, "{current:?}");
    current
}

fn run(args: &[&str]) -> i32 {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    cida::ledger::cli::ledger_main(&args)
}

fn land_slice(l: &Ledger, slice_id: &str, tip: &str) {
    let landing = to_landing(l, slice_id, "EMPTY", tip);
    l.record_outcome(
        &landing.id,
        Outcome::Landed {
            commit_id: tip.into(),
        },
        9,
    )
    .unwrap();
}

#[test]
fn a_replan_is_left_by_superseding_the_slice() {
    let state_dir = dir("replan-exit");
    let l = Ledger::open(state_dir.clone());
    let order = l.add_order("o/lib", "the order", None, 1).unwrap();
    let first = slice(&l, "o/lib", &[], None);
    let big = l
        .add_slice(
            "o/lib",
            "big",
            Some(&order.id),
            None,
            std::slice::from_ref(&first.id),
            None,
            None,
            CLASS,
            1,
        )
        .unwrap();
    land_slice(&l, &first.id, "f1");
    l.reconcile(3).unwrap();
    let replan = replan_of(&l, &big.id);
    l.set_order_plan_empty(&order.id, true, 3).unwrap();

    // The planner (or a person) adds the smaller slices to the replan order and names them.
    let small = |title: &str| {
        l.add_slice(
            "o/lib",
            title,
            Some(&replan.id),
            None,
            &[],
            None,
            None,
            CLASS,
            4,
        )
        .unwrap()
    };
    let (one, two) = (small("one"), small("two"));
    let ledger_dir = state_dir.to_str().unwrap();
    assert_eq!(
        run(&[
            "supersede",
            &big.id,
            "--by",
            &one.id,
            &two.id,
            "--state-dir",
            ledger_dir
        ]),
        0
    );

    let after = |id: &str| l.get(id).unwrap().unwrap();
    assert_eq!(
        after(&big.id).outcome,
        Some(Outcome::Superseded {
            by: vec![one.id.clone(), two.id.clone()]
        })
    );
    assert_eq!(
        after(&replan.id).outcome,
        Some(Outcome::Done),
        "it was answered"
    );
    assert_eq!(
        after(&one.id).prerequisites,
        vec![first.id.clone()],
        "a replacement waits for what the old slice waited for"
    );

    // The order is done when the replacements have landed, not before.
    assert_eq!(after(&order.id).state, ItemState::Ready);
    land_slice(&l, &one.id, "c1");
    assert_eq!(after(&order.id).state, ItemState::Ready);
    land_slice(&l, &two.id, "c2");
    assert_eq!(after(&order.id).outcome, Some(Outcome::Done));
}

#[test]
fn supersede_needs_a_replacement_that_exists() {
    let state_dir = dir("supersede-missing");
    let l = Ledger::open(state_dir.clone());
    let s = slice(&l, "o/lib", &[], None);
    let ledger_dir = state_dir.to_str().unwrap();
    assert_eq!(run(&["supersede", &s.id, "--state-dir", ledger_dir]), 2);
    assert_eq!(
        run(&[
            "supersede",
            &s.id,
            "--by",
            "slc-none",
            "--state-dir",
            ledger_dir
        ]),
        1
    );
    assert_eq!(
        run(&["supersede", &s.id, "--by", &s.id, "--state-dir", ledger_dir]),
        1
    );
    assert_eq!(l.get(&s.id).unwrap().unwrap().state, ItemState::Ready);
}

#[test]
fn an_order_closes_itself_when_its_plan_is_complete_and_all_has_landed() {
    let l = Ledger::open(dir("order-closes"));
    let order = |title: &str| l.add_order("o/lib", title, None, 1).unwrap();
    let under = |o: &WorkItem| {
        l.add_slice("o/lib", "s", Some(&o.id), None, &[], None, None, CLASS, 1)
            .unwrap()
    };
    let outcome = |id: &str| l.get(id).unwrap().unwrap().outcome;

    // Landed first, plan completed afterwards.
    let late = order("late");
    let s = under(&late);
    land_slice(&l, &s.id, "a1");
    assert_eq!(outcome(&late.id), None, "the plan may still grow");
    let closed = l.set_order_plan_empty(&late.id, true, 10).unwrap();
    assert_eq!(closed.outcome, Some(Outcome::Done));

    // Nothing was ever planned: not done.
    let empty = order("empty");
    l.set_order_plan_empty(&empty.id, true, 10).unwrap();
    l.reconcile(11).unwrap();
    assert_eq!(outcome(&empty.id), None);

    // An abandoned slice is for whoever gave the order to judge.
    let dropped = order("dropped");
    let (landed, gone) = (under(&dropped), under(&dropped));
    l.set_order_plan_empty(&dropped.id, true, 10).unwrap();
    l.record_outcome(&gone.id, abandoned(), 11).unwrap();
    land_slice(&l, &landed.id, "a2");
    assert_eq!(outcome(&dropped.id), None);

    // A held order stays until it is released.
    let held = order("held");
    let s = under(&held);
    l.set_order_plan_empty(&held.id, true, 10).unwrap();
    // Only a landing that already runs can still arrive under a held order.
    let landing = to_landing(&l, &s.id, "EMPTY", "a3");
    l.acquire_lease(&landing.id, "h", 0, 60, 10).unwrap();
    l.hold(&held.id, "look first", None, None, 11).unwrap();
    let arrived = Outcome::Landed {
        commit_id: "a3".into(),
    };
    l.record_outcome(&landing.id, arrived, 11).unwrap();
    assert!(matches!(outcome(&s.id), Some(Outcome::Landed { .. })));
    assert_eq!(outcome(&held.id), None);
    assert_eq!(l.unhold(&held.id, 12).unwrap().outcome, Some(Outcome::Done));
}

#[test]
fn a_replan_nobody_works_on_shows_as_waiting_for_a_person() {
    let state_dir = dir("replan-status");
    let l = Ledger::open(state_dir.clone());
    let s = slice(&l, "o/lib", &[], None);
    let replan = replan_of(&l, &s.id);
    let why = l.why(&replan.id, 5).unwrap();
    assert!(
        why.summary.contains("cida ledger supersede"),
        "{}",
        why.summary
    );

    let elsewhere = dir("replan-status-host");
    let status = cida::admit::status::collect_status_with_ledger(
        &Default::default(),
        &elsewhere,
        Some(&state_dir),
        &elsewhere,
        &elsewhere,
        100,
    );
    assert_eq!(
        status.engine.unfinished_by_reason.get("waiting:person"),
        Some(&1)
    );
    assert_eq!(status.engine.oldest_hold.unwrap().item, replan.id);
}

#[test]
fn a_hold_on_a_run_that_gives_up_stays_with_the_slice() {
    let l = Ledger::open(dir("held-gives-up"));
    let s = slice(&l, "o/r", &[], Some("b"));
    let attempt = l.commission_attempt(&s.id, 2).unwrap();
    l.acquire_lease(&attempt.id, "w", 0, 60, 3).unwrap();
    l.hold(&attempt.id, "stop", None, None, 3).unwrap();
    l.record_outcome(&attempt.id, abandoned(), 4).unwrap();
    assert_eq!(l.get(&s.id).unwrap().unwrap().state, ItemState::Held);
    assert!(l.commission_attempt(&s.id, 5).is_err(), "started again");
}

#[test]
fn a_fix_verdict_names_exactly_the_range_that_was_asked_about() {
    let l = Ledger::open(dir("fix-range"));
    let s = slice(&l, "o/r", &[], Some("b"));
    let attempt = l.commission_attempt(&s.id, 2).unwrap();
    let review = next(&l, &attempt.id, passed("c"));
    for (base, tip) in [("b", "other"), ("other", "c"), ("", "")] {
        let refused = l.record_outcome(&review.id, fix(base, tip), 3);
        assert!(
            matches!(refused, Err(LedgerError::ReviewedTipMismatch { .. })),
            "{base}..{tip}: {refused:?}"
        );
    }
    next(&l, &review.id, fix("b", "c"));
}

#[test]
fn a_fix_verdict_recorded_without_a_range_still_loads() {
    // What was written before is what is written now, less the two new fields.
    let mut old = serde_json::to_value(fix("b", "c")).unwrap();
    let fields = old.as_object_mut().unwrap();
    assert!(fields.remove("reviewed_base").is_some());
    assert!(fields.remove("reviewed_tip").is_some());
    let loaded: Outcome = serde_json::from_value(old).unwrap();
    assert_eq!(loaded, fix("", ""));
}

fn classed(l: &Ledger, order: Option<&str>, zone: Zone) -> Result<WorkItem, LedgerError> {
    let class = SliceClass {
        zone,
        work_kind: WorkKind::AgenticCoding,
    };
    l.add_slice("o/lib", "s", order, None, &[], None, None, class, 1)
}

/// Take zone and kind of work out of the stored records, as an older ledger wrote them.
fn forget_classes(state_dir: &std::path::Path) {
    fn strip(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(map) => {
                map.remove("zone");
                map.remove("work_kind");
                map.values_mut().for_each(strip);
            }
            serde_json::Value::Array(list) => list.iter_mut().for_each(strip),
            _ => {}
        }
    }
    let path = cida::ledger::store::snapshot_path(state_dir);
    let mut state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    strip(&mut state);
    std::fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
}

#[test]
fn a_slice_without_zone_or_kind_is_held_and_never_started() {
    let state_dir = dir("unclassified");
    let writer = Ledger::open(state_dir.clone()).with_compact_threshold(1);
    let s = slice(&writer, "o/lib", &[], None);
    forget_classes(&state_dir);

    let l = Ledger::open(state_dir);
    assert!(l.commission_attempt(&s.id, 2).is_err(), "started unasked");
    l.reconcile(3).unwrap();
    let why = l.why(&s.id, 4).unwrap();
    assert_eq!(why.state, ItemState::Held, "{}", why.summary);
    assert!(why.summary.contains("zone"), "{}", why.summary);
    assert!(l.unhold(&s.id, 5).is_err(), "it still says nothing");

    // The way out: the same work, said properly.
    let again = slice(&l, "o/lib", &[], None);
    l.record_outcome(
        &s.id,
        Outcome::Superseded {
            by: vec![again.id.clone()],
        },
        6,
    )
    .unwrap();
    l.commission_attempt(&again.id, 7).unwrap();
}

#[test]
fn work_on_an_unclassified_slice_cannot_be_leased() {
    let state_dir = dir("unclassified-chain");
    let writer = Ledger::open(state_dir.clone()).with_compact_threshold(1);
    let s = slice(&writer, "o/lib", &[], None);
    let attempt = writer.commission_attempt(&s.id, 2).unwrap();
    forget_classes(&state_dir);

    let l = Ledger::open(state_dir);
    assert!(l.acquire_lease(&attempt.id, "w", 0, 60, 3).is_err());
    l.reconcile(4).unwrap();
    assert_eq!(l.get(&attempt.id).unwrap().unwrap().state, ItemState::Held);
}

#[test]
fn the_parts_of_a_slice_are_not_computed_more_widely_than_the_slice() {
    let l = Ledger::open(dir("never-wider"));
    let big = classed(&l, None, Zone::Private).unwrap();
    let replan = replan_of(&l, &big.id);
    let refused = classed(&l, Some(&replan.id), Zone::Public);
    assert!(
        matches!(refused, Err(LedgerError::InvalidInput(_))),
        "{refused:?}"
    );
    classed(&l, Some(&replan.id), Zone::Confidential).unwrap();

    let elsewhere = classed(&l, None, Zone::Public).unwrap();
    let superseded = l.record_outcome(
        &big.id,
        Outcome::Superseded {
            by: vec![elsewhere.id.clone()],
        },
        5,
    );
    assert!(superseded.is_err(), "{superseded:?}");
}

#[test]
fn replacements_named_by_supersede_slice_keep_zone_and_kind() {
    let l = Ledger::open(dir("inherited-class"));
    let big = classed(&l, None, Zone::Confidential).unwrap();
    l.supersede_slice(&big.id, &[replacement("n1", vec![])], 3)
        .unwrap();
    let ItemDetails::Slice(sd) = l.get("n1").unwrap().unwrap().details else {
        panic!("no slice");
    };
    assert_eq!(
        (sd.zone, sd.work_kind),
        (Some(Zone::Confidential), Some(WorkKind::AgenticCoding))
    );
}

#[test]
fn a_new_slice_must_say_its_zone_and_kind_of_work() {
    let state_dir = dir("cli-class");
    let ledger_dir = state_dir.to_str().unwrap().to_string();
    let base = [
        "add-slice",
        "--repo",
        "git.example.org/o/r",
        "--state-dir",
        &ledger_dir,
    ];
    let with = |extra: &[&str]| run(&[&base[..], extra].concat());
    assert_eq!(with(&[]), 2);
    assert_eq!(with(&["--zone", "private"]), 2);
    assert_eq!(with(&["--work-kind", "act"]), 2);
    assert_eq!(with(&["--zone", "open", "--work-kind", "act"]), 2);
    assert_eq!(with(&["--zone", "public", "--work-kind", "act"]), 0);
}

#[test]
fn zone_and_kind_of_work_are_handed_to_the_executor() {
    let l = Ledger::open(dir("class-vars"));
    let s = classed(&l, None, Zone::Confidential).unwrap();
    let attempt = l.commission_attempt(&s.id, 2).unwrap();
    let handed = |item: &WorkItem| {
        let slice = l.get(&s.id).unwrap().unwrap();
        let vars = cida::dispatch::config::template_vars(item, Some(&slice), &dir("vars"));
        let get = |name: &str| {
            let found = vars.iter().find(|(k, _)| *k == name);
            found.unwrap_or_else(|| panic!("no {name}")).1.clone()
        };
        (get("zone"), get("work_kind"))
    };
    let pair = |z: &str, k: &str| (z.to_string(), k.to_string());
    assert_eq!(handed(&attempt), pair("confidential", "agentic-coding"));
    let review = next(&l, &attempt.id, passed("c"));
    assert_eq!(handed(&review), pair("confidential", "code-review"));
}

// The owner's stop on a whole order.

fn part(l: &Ledger, order: &str, repo: &str, after: &[String]) -> WorkItem {
    l.add_slice(
        repo,
        "t",
        Some(order),
        None,
        after,
        Some("b"),
        None,
        CLASS,
        1,
    )
    .expect("part")
}

fn order(l: &Ledger) -> String {
    l.add_order("o/r", "t", None, 1).expect("order").id
}

fn now_at(l: &Ledger, id: &str) -> WorkItem {
    l.get(id).expect("read").expect("item")
}

fn cause(item: &WorkItem) -> Option<HoldCause> {
    item.hold.as_ref().map(|h| h.cause)
}

fn stop(l: &Ledger, id: &str) {
    l.hold(id, "stop", None, None, 3).expect("hold");
}

#[test]
fn holding_an_order_stops_its_slices_and_unhold_brings_back_only_those() {
    let l = Ledger::open(dir("order-hold"));
    let o = order(&l);
    let ready = part(&l, &o, "o/r", &[]);
    let attempted = part(&l, &o, "o/r", &[]);
    let attempt = l.commission_attempt(&attempted.id, 2).unwrap();
    let own = part(&l, &o, "o/r", &[]);
    l.hold(&own.id, "mine", None, None, 2).unwrap();
    let waiting = part(&l, &o, "o/r", std::slice::from_ref(&ready.id));
    let elsewhere = slice(&l, "o/r", &[], None);
    stop(&l, &o);

    for id in [&ready.id, &attempted.id, &waiting.id, &attempt.id] {
        assert_eq!(now_at(&l, id).state, ItemState::Held, "{id}");
    }
    assert!(l.commission_attempt(&ready.id, 3).is_err());
    assert!(l.acquire_lease(&attempt.id, "h", 0, 60, 3).is_err());
    assert_eq!(cause(&now_at(&l, &own.id)), Some(HoldCause::Manual));
    assert_eq!(now_at(&l, &elsewhere.id).state, ItemState::Ready);
    let refused = l.unhold(&ready.id, 4).unwrap_err().to_string();
    assert!(refused.contains(&o), "{refused}");
    assert!(l.unhold(&attempt.id, 4).is_err());
    assert!(l.unhold(&own.id, 4).is_err(), "not past the order's stop");

    l.reconcile(5).unwrap();
    assert_eq!(now_at(&l, &ready.id).state, ItemState::Held);

    l.unhold(&o, 6).unwrap();
    assert_eq!(now_at(&l, &ready.id).state, ItemState::Ready);
    assert_eq!(now_at(&l, &attempted.id).state, ItemState::Waiting);
    assert_eq!(now_at(&l, &attempt.id).state, ItemState::Ready);
    assert_eq!(now_at(&l, &waiting.id).state, ItemState::Waiting);
    let own = now_at(&l, &own.id);
    assert_eq!(
        (own.state, cause(&own)),
        (ItemState::Held, Some(HoldCause::Manual))
    );
}

#[test]
fn what_runs_under_a_held_order_finishes_and_nothing_follows_it() {
    let l = Ledger::open(dir("order-hold-running"));
    let o = order(&l);
    let s = part(&l, &o, "o/r", &[]);
    let attempt = l.commission_attempt(&s.id, 2).unwrap();
    let review = next(&l, &attempt.id, passed("c"));
    l.acquire_lease(&review.id, "h", 0, 60, 2).unwrap();
    stop(&l, &o);
    assert_eq!(now_at(&l, &review.id).state, ItemState::Running);

    let check = next(&l, &review.id, land("b", "c"));
    assert_eq!(check.state, ItemState::Held);
    assert!(l.acquire_lease(&check.id, "h", 0, 60, 3).is_err());

    l.unhold(&o, 4).unwrap();
    assert_eq!(now_at(&l, &check.id).state, ItemState::Ready);
}

#[test]
fn a_slice_added_or_replaced_under_a_held_order_is_born_held() {
    let l = Ledger::open(dir("order-hold-new"));
    let o = order(&l);
    let old = part(&l, &o, "o/r", &[]);
    stop(&l, &o);
    let added = part(&l, &o, "o/r", &[]);
    assert_eq!(
        (added.state, cause(&added)),
        (ItemState::Held, Some(HoldCause::Order))
    );
    let split = l
        .supersede_slice(&old.id, &[replacement("half", vec![])], 4)
        .unwrap();
    assert_eq!(split.created.len(), 1);
    assert_eq!(now_at(&l, "half").state, ItemState::Held);
    l.unhold(&o, 5).unwrap();
    assert_eq!(now_at(&l, "half").state, ItemState::Ready);
    assert_eq!(now_at(&l, &added.id).state, ItemState::Ready);
}

#[test]
fn an_order_hold_reaches_through_replan_orders_and_leaves_their_own_holds() {
    let l = Ledger::open(dir("order-hold-replan"));
    let o = order(&l);
    let big = part(&l, &o, "o/r", &[]);
    let replan = replan_of(&l, &big.id);
    let half = part(&l, &replan.id, "o/r", &[]);
    stop(&l, &o);
    assert_eq!(now_at(&l, &replan.id).state, ItemState::Held);
    assert_eq!(now_at(&l, &half.id).state, ItemState::Held);
    assert!(l.unhold(&replan.id, 4).is_err());

    stop(&l, &replan.id);
    l.unhold(&o, 5).unwrap();
    assert_eq!(now_at(&l, &replan.id).state, ItemState::Held);
    assert_eq!(cause(&now_at(&l, &half.id)), Some(HoldCause::Order));
    l.unhold(&replan.id, 6).unwrap();
    assert_eq!(now_at(&l, &half.id).state, ItemState::Ready);
}

#[test]
fn abandoning_an_order_drops_its_slices() {
    let l = Ledger::open(dir("order-abandon"));
    let o = order(&l);
    let idle = part(&l, &o, "o/r", &[]);
    let idle_attempt = l.commission_attempt(&idle.id, 2).unwrap();
    let busy = part(&l, &o, "o/r", &[]);
    let running = l.commission_attempt(&busy.id, 2).unwrap();
    l.acquire_lease(&running.id, "h", 0, 60, 2).unwrap();
    let big = part(&l, &o, "o/r", &[]);
    let replan = replan_of(&l, &big.id);
    l.acquire_lease(&replan.id, "planner", 0, 60, 2).unwrap();
    let outside = slice(&l, "o/r", std::slice::from_ref(&idle.id), None);

    l.record_outcome(&o, abandoned(), 3).unwrap();

    for id in [&idle.id, &idle_attempt.id, &busy.id, &big.id] {
        let item = now_at(&l, id);
        assert!(
            matches!(item.outcome, Some(Outcome::Abandoned { .. })),
            "{item:?}"
        );
    }
    assert_eq!(now_at(&l, &outside.id).state, ItemState::Held);
    assert_eq!(now_at(&l, &running.id).state, ItemState::Running);
    let review = next(&l, &running.id, passed("c"));
    assert!(
        matches!(
            now_at(&l, &review.id).outcome,
            Some(Outcome::Abandoned { .. })
        ),
        "nothing follows it"
    );
    let added = l.add_slice(
        "o/r",
        "t",
        Some(&replan.id),
        None,
        &[],
        None,
        None,
        CLASS,
        4,
    );
    assert!(added.is_err(), "the planner may not add to it: {added:?}");
}

#[test]
fn a_damaged_complete_last_line_is_not_dropped() {
    for counted in [true, false] {
        let d = dir("damaged-last-line");
        let l = Ledger::open(&d);
        l.add_order("o/r", "t", None, 1).unwrap();
        let kept = fs::metadata(log_path(&d)).unwrap().len() as usize;
        let s = slice(&l, "o/r", &[], None);
        let mut raw = fs::read(log_path(&d)).unwrap();
        let at = raw.len() - 10;
        raw[at] ^= 1;
        fs::write(log_path(&d), &raw).unwrap();
        if !counted {
            // A crash between the record and its counter, or a ledger without one.
            fs::remove_file(seq_path(&d)).unwrap();
        }

        let read = l.get(&s.id).map_err(|e| e.to_string());
        let message = read.expect_err("the event must not vanish");
        assert!(message.contains("line 2"), "{counted}: {message}");
        assert!(message.contains(&format!("(byte {kept})")), "{message}");
        let show = format!("sed -n 2p '{}'", log_path(&d).display());
        assert!(message.contains(&show), "{counted}: {message}");
        assert!(l.add_order("o/r", "t", None, 2).is_err(), "{counted}");
        assert_eq!(fs::read(log_path(&d)).unwrap(), raw, "{counted}: untouched");
        let aside = d.join(format!("ledger.damaged.{kept}"));
        assert_eq!(fs::read(aside).unwrap(), &raw[kept..], "{counted}");
    }
}

#[test]
fn a_clock_jump_does_not_take_a_lease_from_its_living_process() {
    let l = Ledger::open(dir("clock-jump"));
    let s = slice(&l, "o/r", &[], Some("b"));
    let a = l.commission_attempt(&s.id, 2).unwrap();
    l.acquire_lease(&a.id, "w", std::process::id(), 60, 1000)
        .unwrap();
    let report = l.reconcile(1000 + 3600).unwrap();
    assert!(report.is_empty(), "{report:?}");
    assert_eq!(now_at(&l, &a.id).state, ItemState::Running);
    let why = l.why(&a.id, 1000 + 3600).unwrap().summary;
    assert!(why.contains("still runs"), "{why}");

    // A lease that names no process is taken by time, as before.
    l.release_lease(&a.id, "w", 1000).unwrap();
    l.acquire_lease(&a.id, "w", 0, 60, 1000).unwrap();
    assert_eq!(l.reconcile(1061).unwrap().reclaimed_expired, vec![a.id]);
}

#[test]
fn a_landing_that_cannot_reach_its_target_is_retried_without_end_and_told_once() {
    let l = Ledger::open(dir("landing-transport"));
    let s = slice(&l, "o/r", &[], Some("b"));
    let mut landing = to_landing(&l, &s.id, "b", "c");
    let mut told = Vec::new();
    for _ in 0..40 {
        let result = l
            .record_outcome(&landing.id, refused(RefusalReason::Transport), 3)
            .unwrap();
        assert!(result.bound_reached.is_none());
        told.extend(result.notices);
        landing = result.created[0].clone();
        assert_eq!(landing.state, ItemState::Ready);
    }
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0].event, "landing_unreachable");
    assert_eq!(told[0].slice_id, s.id);
    let ItemDetails::Slice(details) = now_at(&l, &s.id).details else {
        panic!("slice");
    };
    assert_eq!(details.repair_rounds, 0, "it costs no model");
}

#[test]
fn a_landing_that_arrives_for_a_superseded_slice_stays_on_its_record() {
    let l = Ledger::open(dir("landed-after-supersede"));
    let s = slice(&l, "o/r", &[], Some("b"));
    let landing = to_landing(&l, &s.id, "b", "reached-main");
    l.acquire_lease(&landing.id, "h", 0, 60, 3).unwrap();
    l.supersede_slice(&s.id, &[replacement("half", vec![])], 4)
        .unwrap();
    let arrived = Outcome::Landed {
        commit_id: "reached-main".into(),
    };
    let result = l.record_outcome(&landing.id, arrived, 5).unwrap();
    assert_eq!(result.notices.len(), 1, "{:?}", result.notices);
    assert_eq!(result.notices[0].event, "landed_after_supersede");

    let old = now_at(&l, &s.id);
    assert!(matches!(old.outcome, Some(Outcome::Superseded { .. })));
    let ItemDetails::Slice(details) = old.details else {
        panic!("slice");
    };
    assert_eq!(details.landed_commit.as_deref(), Some("reached-main"));
    let why = l.why(&s.id, 6).unwrap().summary;
    assert!(why.contains("reached-main"), "{why}");
    assert!(l.reconcile(7).unwrap().is_empty());
}

#[test]
fn only_a_slice_can_be_waited_for() {
    let l = Ledger::open(dir("after-order"));
    let order = l.add_order("o/r", "t", None, 1).unwrap();
    let first = slice(&l, "o/r", &[], Some("b0"));
    let attempt = l.commission_attempt(&first.id, 2).unwrap();
    for wrong in [&order.id, &attempt.id] {
        let added = l.add_slice(
            "o/r",
            "t",
            None,
            None,
            std::slice::from_ref(wrong),
            None,
            None,
            CLASS,
            3,
        );
        assert!(
            matches!(added, Err(LedgerError::InvalidInput(_))),
            "{added:?}"
        );
    }
}

#[test]
fn a_lease_is_handed_over_only_from_a_holder_that_is_gone_and_never_for_a_dropped_slice() {
    let l = Ledger::open(dir("hand-over"));
    let s = slice(&l, "o/r", &[], Some("b0"));
    let attempt = l.commission_attempt(&s.id, 2).unwrap();
    let now = cida::ledger::current_epoch();
    let me = std::process::id();
    l.acquire_lease(&attempt.id, "old:1", me, 600, now).unwrap();
    // Another holder whose process lives keeps its job.
    let taken = l.adopt_lease(&attempt.id, "other:1", "new:1", me, 600, now);
    assert!(
        matches!(taken, Err(LedgerError::LeaseMismatch { .. })),
        "{taken:?}"
    );
    l.hold(&s.id, "wait", None, None, now).unwrap();
    let adopted = l
        .adopt_lease(&attempt.id, "old:1", "new:1", me, 600, now)
        .unwrap();
    assert_eq!(adopted.state, ItemState::Running);
    assert_eq!(adopted.lease.unwrap().holder, "new:1");
    l.record_outcome(
        &s.id,
        Outcome::Abandoned {
            reason: "no".into(),
            by: "owner".into(),
        },
        now,
    )
    .unwrap();
    let dropped = l.adopt_lease(&attempt.id, "new:1", "new:2", me, 600, now);
    assert!(
        matches!(dropped, Err(LedgerError::InvalidTransition(_))),
        "{dropped:?}"
    );
}

/// Land `outcome` on the landing of a freshly built, reviewed and checked slice.
fn replayed(identical: bool) -> Outcome {
    Outcome::Replayed {
        base_commit: "m1".into(),
        commit_id: "c2".into(),
        identical,
    }
}

/// [`to_landing`], with the commit made by the engine's own builder.
fn to_own_landing(l: &Ledger, slice: &str, base: &str, built: Outcome) -> WorkItem {
    let Outcome::Passed { commit_id, .. } = &built else {
        panic!("{built:?}");
    };
    let tip = commit_id.clone();
    let attempt = l.commission_attempt(slice, 2).expect("attempt");
    let result = l.record_built(&attempt.id, built, None, 2).expect("built");
    let review = result.created[0].clone();
    let check = next(l, &review.id, land(base, &tip));
    next(l, &check.id, Outcome::Green)
}

fn may_rewrite(l: &Ledger, slice: &str) -> bool {
    matches!(now_at(l, slice).details, ItemDetails::Slice(sd) if sd.may_rewrite)
}

#[test]
fn a_replay_checks_again_or_reviews_again_and_only_our_commits_are_replayed() {
    let l = Ledger::open(dir("replay"));
    let theirs = slice(&l, "o/r", &[], Some("b0"));
    let landing = to_landing(&l, &theirs.id, "b0", "c1");
    let refused = l.record_outcome(&landing.id, replayed(true), 3);
    assert!(
        matches!(refused, Err(LedgerError::InvalidTransition(_))),
        "{refused:?}"
    );

    let ours = slice(&l, "o/built", &[], Some("b0"));
    let landing = to_own_landing(&l, &ours.id, "b0", passed("c1"));
    let check = next(&l, &landing.id, replayed(true));
    let ItemDetails::Check(details) = &check.details else {
        panic!("{check:?}");
    };
    assert_eq!(
        (details.base_commit.as_deref(), details.commit_id.as_str()),
        (Some("m1"), "c2")
    );
    let was = details.replayed_from.as_ref().unwrap();
    assert_eq!(
        (was.base_commit.as_str(), was.tip_commit.as_str()),
        ("b0", "c1")
    );
    let why = l.why(&check.id, 4).unwrap().summary;
    assert!(
        why.contains("reviewed as c1, replayed as c2, files untouched"),
        "{why}"
    );

    let other = slice(&l, "o/other", &[], Some("b0"));
    let mut built = passed("c1");
    if let Outcome::Passed {
        builder_session, ..
    } = &mut built
    {
        *builder_session = Some("build-9".into());
    }
    let landing = to_own_landing(&l, &other.id, "b0", built);
    let again = next(&l, &landing.id, replayed(false));
    let ItemDetails::Review(details) = &again.details else {
        panic!("{again:?}");
    };
    assert_eq!(
        (details.base_commit.as_str(), details.tip_commit.as_str()),
        ("m1", "c2")
    );
    assert_eq!(details.builder_session.as_deref(), Some("build-9"));
    assert_eq!(details.builder_maker.as_deref(), Some("a"));
}

/// The mark follows who built the commit that is there now, not who began the slice.
#[test]
fn a_commit_recorded_by_hand_takes_the_right_to_rewrite_away() {
    let l = Ledger::open(dir("by-hand"));
    let s = slice(&l, "o/r", &[], Some("b0"));
    let attempt = l.commission_attempt(&s.id, 2).unwrap();
    let review = l
        .record_built(&attempt.id, passed("c1"), None, 2)
        .unwrap()
        .created[0]
        .clone();
    assert!(may_rewrite(&l, &s.id));
    // Our own repair on top of our own commits keeps it.
    let repair = next(&l, &review.id, fix("b0", "c1"));
    let review = l
        .record_built(&repair.id, passed("c2"), None, 2)
        .unwrap()
        .created[0]
        .clone();
    assert!(may_rewrite(&l, &s.id));
    // Somebody else writes the next one, and ours on top of theirs gets the right back no more.
    let repair = next(&l, &review.id, fix("b0", "c2"));
    let review = next(&l, &repair.id, passed("c3"));
    assert!(!may_rewrite(&l, &s.id));
    let repair = next(&l, &review.id, fix("b0", "c3"));
    l.record_built(&repair.id, passed("c4"), None, 2).unwrap();
    assert!(!may_rewrite(&l, &s.id));
}

/// A reviewed commit that is gone is built again from main, and counted.
#[test]
fn a_lost_commit_is_built_again_from_main() {
    let l = Ledger::open(dir("lost-commit"));
    let s = slice(&l, "o/r", &[], Some("b0"));
    let landing = to_own_landing(&l, &s.id, "b0", passed("c1"));
    let refused = Outcome::Refused {
        reason: RefusalReason::Lost,
        log: "gone".into(),
    };
    let attempt = next(&l, &landing.id, refused);
    let ItemDetails::Attempt(details) = &attempt.details else {
        panic!("{attempt:?}");
    };
    assert_eq!(details.start_commit, None);
    assert!(matches!(
        now_at(&l, &s.id).details,
        ItemDetails::Slice(sd) if sd.repair_rounds == 1
    ));
}

#[test]
fn slices_on_the_same_paths_are_not_built_side_by_side() {
    let l = Ledger::open(dir("paths"));
    let on = |path: &str| {
        l.add_slice_on(
            "o/r",
            "t",
            None,
            None,
            &[],
            None,
            None,
            CLASS,
            &[path.to_string()],
            None,
            1,
        )
        .unwrap()
    };
    let (dir_, file, other, unnamed) = (
        on("src/"),
        on("./src/a.rs"),
        on("src-b"),
        slice(&l, "o/r", &[], None),
    );
    l.commission_attempt(&dir_.id, 2).unwrap();
    let why = l.why(&file.id, 2).unwrap().summary;
    assert!(
        why.contains(&format!("waits for slice {}", dir_.id)),
        "{why}"
    );
    let waits = l.commission_attempt(&file.id, 2);
    assert!(
        matches!(&waits, Err(LedgerError::InvalidTransition(why)) if why.contains(&dir_.id)),
        "{waits:?}"
    );
    l.commission_attempt(&other.id, 2).unwrap();
    l.commission_attempt(&unnamed.id, 2).unwrap();
    l.record_outcome(
        &dir_.id,
        Outcome::Abandoned {
            reason: "no".into(),
            by: "owner".into(),
        },
        3,
    )
    .unwrap();
    l.commission_attempt(&file.id, 4).unwrap();
    // A held slice is not being worked: it keeps nobody waiting.
    let next = on("src/a.rs");
    assert!(l.commission_attempt(&next.id, 5).is_err());
    l.hold(&file.id, "look first", None, None, 5).unwrap();
    l.commission_attempt(&next.id, 6).unwrap();
    // Nor is one that waits for a planner to split it.
    let mut work = now_at(&l, &next.id);
    let ItemDetails::Slice(details) = &work.details else {
        panic!("{work:?}");
    };
    work = now_at(&l, details.active_work_id.as_deref().unwrap());
    while work.kind == ItemKind::Attempt {
        let failed = Outcome::Failed {
            class: FailureClass::Build,
            reason: "too big".into(),
        };
        work = self::next(&l, &work.id, failed);
    }
    assert_eq!(work.kind, ItemKind::Order, "{work:?}");
    let after = on("src/a.rs");
    l.commission_attempt(&after.id, 7).unwrap();
}

#[test]
fn one_repair_of_a_red_main_per_repository_and_nobody_inherits_it() {
    let l = Ledger::open(dir("repair-mark"));
    let red = "a".repeat(40);
    let add = |repo: &str, commit: &str, path: &str| {
        l.add_slice_on(
            repo,
            "t",
            None,
            None,
            &[],
            None,
            None,
            CLASS,
            &[path.to_string()],
            Some(commit),
            1,
        )
    };
    for short in ["main", "abc123", &"A".repeat(40), ""] {
        assert!(add("o/r", short, "src").is_err(), "{short}");
    }
    let held = slice(&l, "o/r", &[], None);
    let repair = add("o/r", &red, "src").unwrap();
    let second = add("o/r", &"b".repeat(40), "src");
    assert!(
        matches!(&second, Err(LedgerError::InvalidTransition(why)) if why.contains(&repair.id)),
        "{second:?}"
    );
    add("o/other", &red, "src").unwrap();

    // The repair waits for nobody: what works on its paths cannot land before it.
    let busy = l
        .add_slice_on(
            "o/busy",
            "t",
            None,
            None,
            &[],
            None,
            None,
            CLASS,
            &[String::new()],
            None,
            1,
        )
        .unwrap();
    l.commission_attempt(&busy.id, 2).unwrap();
    let urgent = add("o/busy", &red, "src").unwrap();
    l.commission_attempt(&urgent.id, 2).unwrap();

    // A replacement is an ordinary slice; the replaced repair makes room for a new one.
    l.record_outcome(
        &repair.id,
        Outcome::Superseded {
            by: vec![held.id.clone()],
        },
        3,
    )
    .unwrap();
    assert!(matches!(
        now_at(&l, &held.id).details,
        ItemDetails::Slice(sd) if sd.repairs.is_none()
    ));
    add("o/r", &red, "src").unwrap();
}

/// A planner or a builder that calls the ledger runs inside a job: the mark is not theirs.
#[test]
fn a_job_cannot_mark_a_repair() {
    let d = dir("repair-cli");
    let add = |in_job: bool| {
        let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_cida"));
        c.args([
            "ledger",
            "add-slice",
            "--repo",
            "git.example.org/o/r",
            "--zone",
            "private",
            "--work-kind",
            "agentic-coding",
            "--repairs",
            &"a".repeat(40),
            "--state-dir",
        ])
        .arg(&d)
        .env_remove("CIDA_ITEM_ID");
        if in_job {
            c.env("CIDA_ITEM_ID", "ord-1");
        }
        c.output().expect("cida").status.code()
    };
    assert_eq!(add(true), Some(2));
    assert_eq!(add(false), Some(0));
}

#[test]
fn an_abandoned_order_starts_nothing_more_while_a_job_of_it_still_runs() {
    let d = dir("abandon-order");
    let l = Ledger::open(&d);
    l.add_order("o/r", "t", Some("ord-x"), 1).expect("order");
    let add = || {
        l.add_slice(
            "o/r",
            "t",
            Some("ord-x"),
            None,
            &[],
            Some("b0"),
            None,
            CLASS,
            1,
        )
        .expect("slice")
    };
    let (one, two) = (add(), add());
    let running = l.commission_attempt(&one.id, 2).expect("attempt");
    let idle = l.commission_attempt(&two.id, 2).expect("attempt");
    l.acquire_lease(&running.id, "h", std::process::id(), 600, 2)
        .expect("lease");

    let noted = l
        .request_abandon("ord-x", "not wanted", "owner", 3)
        .expect("abandon");
    assert_eq!(noted, Abandonment::Noted(vec![running.id.clone()]));
    assert_ne!(l.get("ord-x").unwrap().unwrap().state, ItemState::Terminal);
    let refused = l.acquire_lease(&idle.id, "h", std::process::id(), 600, 3);
    assert!(
        refused
            .as_ref()
            .is_err_and(|e| e.to_string().contains("given up")),
        "{refused:?}"
    );

    l.release_lease(&running.id, "h", 4).expect("release");
    let written = l
        .request_abandon("ord-x", "not wanted", "owner", 5)
        .expect("abandon");
    assert!(matches!(written, Abandonment::Written(_)), "{written:?}");
    for item in l.snapshot().unwrap().items.values() {
        assert_eq!(item.state, ItemState::Terminal, "{item:?}");
        assert!(item.abandoning.is_none(), "{item:?}");
    }
}

/// A worker's lease names no process: nothing of cida's runs, so the end is written at once.
#[test]
fn a_workers_lease_is_not_waited_for_when_its_slice_is_given_up() {
    let d = dir("abandon-worker");
    let l = Ledger::open(&d);
    let slice = l
        .add_slice("o/r", "t", None, None, &[], Some("b0"), None, CLASS, 1)
        .expect("slice");
    let taken = l.commission_attempt(&slice.id, 2).expect("attempt");
    l.acquire_lease(&taken.id, "worker", 0, 600, 2)
        .expect("lease");
    let written = l
        .request_abandon(&slice.id, "not wanted", "owner", 3)
        .expect("abandon");
    assert!(matches!(written, Abandonment::Written(_)), "{written:?}");
    let slice = l.get(&slice.id).unwrap().unwrap();
    assert_eq!(slice.state, ItemState::Terminal, "{slice:?}");
}

#[test]
fn a_test_folder_goes_also_when_the_test_fails() {
    let (made, folder) = std::sync::mpsc::channel();
    let failed = std::thread::spawn(move || {
        made.send(dir("guard")).expect("send");
        panic!("a failed assertion");
    })
    .join();
    let folder = folder.recv().expect("folder");
    assert!(failed.is_err());
    assert!(!folder.exists(), "{folder:?}");
}
