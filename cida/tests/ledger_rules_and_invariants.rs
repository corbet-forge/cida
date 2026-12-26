//! Unit/integration tests for every row of `SUCCESSOR_TABLE`, order-completion invariants,
//! cross-repository prerequisites, lease renewal/expiry/dead-PID reconciliation, and
//! WAL + compacted snapshot durability.

#[path = "../../testsupport/folders.rs"]
mod testsupport;

use cida::ledger::model::{
    FailureClass, ItemDetails, ItemKind, ItemState, LedgerError, NewSliceSpec, Outcome,
    RefusalReason, SourceTier, WhyReason,
};
use cida::ledger::rules::{lookup_rule, RuleTrigger, SUCCESSOR_TABLE};
use cida::ledger::store::{load_store, log_path, snapshot_path};
use cida::ledger::Ledger;
use std::collections::HashSet;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const CLASS: cida::ledger::model::SliceClass = cida::ledger::model::SliceClass {
    zone: cida::ledger::model::Zone::Private,
    work_kind: cida::ledger::model::WorkKind::AgenticCoding,
};

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!(
        "cida-ledger-test-{label}-{}-{n}",
        std::process::id()
    ));
    testsupport::gone_with_the_test(&p);
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).expect("create temp dir");
    p
}

fn make_fake_proc(dir: &Path, boot_id: &str, live_pids: &[(u32, char, u64)]) -> PathBuf {
    let proc_root = dir.join("proc");
    fs::create_dir_all(proc_root.join("sys/kernel/random")).expect("proc sys");
    fs::write(
        proc_root.join("sys/kernel/random/boot_id"),
        format!("{boot_id}\n"),
    )
    .expect("boot");
    for &(pid, state, starttime) in live_pids {
        let pdir = proc_root.join(pid.to_string());
        fs::create_dir_all(&pdir).expect("pid dir");
        // Fields 1..22: pid (comm) state f4..f21 starttime
        let mut fields = vec!["0"; 18];
        let mut line = format!("{pid} (worker) {state}");
        for f in fields.drain(..) {
            line.push(' ');
            line.push_str(f);
        }
        line.push(' ');
        line.push_str(&starttime.to_string());
        line.push('\n');
        fs::write(pdir.join("stat"), line).expect("stat");
    }
    proc_root
}

/// Helper: create an order + ready slice + commissioned attempt, returning (order_id, slice_id, attempt_id).
fn setup_attempt(ledger: &Ledger, base: &str) -> (String, String, String) {
    let ord = ledger
        .add_order("corbet-forge/cida", "test order", None, 100)
        .expect("order");
    let slc = ledger
        .add_slice(
            "corbet-forge/cida",
            "slice one",
            Some(&ord.id),
            Some("brief.md"),
            &[],
            Some(base),
            None,
            CLASS,
            101,
        )
        .expect("slice");
    let att = ledger.commission_attempt(&slc.id, 102).expect("attempt");
    (ord.id, slc.id, att.id)
}

/// Helper: advance an attempt to a ready Review.
fn setup_review(ledger: &Ledger, base: &str, tip: &str, maker: &str) -> (String, String, String) {
    let (ord, slc, att) = setup_attempt(ledger, base);
    let res = ledger
        .record_outcome(
            &att,
            Outcome::Passed {
                builder_session: None,
                base_commit: None,
                commit_id: tip.to_string(),
                commit_ref: format!("refs/cida/attempts/{att}"),
                builder: Some("builder-a".to_string()),
                builder_maker: Some(maker.to_string()),
                peak_kib: Some(2048),
            },
            103,
        )
        .expect("attempt passed");
    assert_eq!(res.rule_id, "attempt-passed");
    assert_eq!(res.created.len(), 1);
    (ord, slc, res.created[0].id.clone())
}

/// Helper: advance through Review::Land to a ready Check.
fn setup_check(ledger: &Ledger, base: &str, tip: &str) -> (String, String, String) {
    let (ord, slc, rev) = setup_review(ledger, base, tip, "maker-a");
    let res = ledger
        .record_outcome(
            &rev,
            Outcome::Land {
                reviewer_session: None,
                reviewer: "reviewer-b".to_string(),
                reviewer_kind: Default::default(),
                reviewer_maker: "maker-b".to_string(),
                reviewed_base: base.to_string(),
                reviewed_tip: tip.to_string(),
            },
            104,
        )
        .expect("review land");
    assert_eq!(res.rule_id, "review-land");
    assert_eq!(res.created.len(), 1);
    (ord, slc, res.created[0].id.clone())
}

/// Helper: advance through Check::Green to a ready Landing.
fn setup_landing(ledger: &Ledger, base: &str, tip: &str) -> (String, String, String) {
    let (ord, slc, chk) = setup_check(ledger, base, tip);
    let res = ledger
        .record_outcome(&chk, Outcome::Green, 105)
        .expect("check green");
    assert_eq!(res.rule_id, "check-green");
    assert_eq!(res.created.len(), 1);
    (ord, slc, res.created[0].id.clone())
}

#[test]
fn successor_table_is_complete_unique_and_has_no_orphan_outcomes() {
    assert_eq!(
        SUCCESSOR_TABLE.len(),
        RuleTrigger::ALL.len(),
        "every RuleTrigger must have exactly one row in SUCCESSOR_TABLE"
    );

    let mut seen_ids = HashSet::new();
    let mut seen_triggers = HashSet::new();
    for row in SUCCESSOR_TABLE {
        assert!(seen_ids.insert(row.id), "duplicate rule id: {}", row.id);
        assert!(
            seen_triggers.insert(row.trigger),
            "duplicate trigger: {:?}",
            row.trigger
        );
        assert_eq!(lookup_rule(row.kind, row.trigger), Some(row));

        let is_landed_done_or_abandoned = matches!(
            row.trigger,
            RuleTrigger::OrderDone
                | RuleTrigger::OrderAbandoned
                | RuleTrigger::SliceLanded
                | RuleTrigger::SliceAbandoned
                | RuleTrigger::AttemptAbandoned
                | RuleTrigger::ReviewAbandoned
                | RuleTrigger::CheckAbandoned
                | RuleTrigger::LandingLanded
                | RuleTrigger::LandingAbandoned
        );
        if is_landed_done_or_abandoned {
            assert!(
                !row.action.creates_successor(),
                "terminal row {} should not create a successor item",
                row.id
            );
        } else {
            assert!(
                row.action.creates_successor(),
                "non-landed/non-abandoned row {} MUST name a successor",
                row.id
            );
            assert!(
                row.action.successor_kind().is_some(),
                "row {} must specify a successor kind",
                row.id
            );
        }
    }

    for &t in RuleTrigger::ALL {
        assert!(
            seen_triggers.contains(&t),
            "trigger {:?} missing from SUCCESSOR_TABLE",
            t
        );
    }
}

#[test]
fn every_row_of_successor_table_executes_atomically_and_persists() {
    let mut covered: HashSet<&'static str> = HashSet::new();

    // 1. order-done
    {
        let dir = temp_dir("row-order-done");
        let ledger = Ledger::open(&dir);
        let ord = ledger
            .add_order("corbet-forge/cida", "done order", None, 10)
            .unwrap();
        ledger.set_order_plan_empty(&ord.id, true, 11).unwrap();
        let res = ledger.record_outcome(&ord.id, Outcome::Done, 12).unwrap();
        assert_eq!(res.rule_id, "order-done");
        assert!(res.created.is_empty());
        assert_eq!(
            Ledger::open(&dir).get(&ord.id).unwrap().unwrap().state,
            ItemState::Terminal
        );
        covered.insert(res.rule_id);
    }

    // 2. order-abandoned (plus validation of empty reason/by)
    {
        let dir = temp_dir("row-order-abandoned");
        let ledger = Ledger::open(&dir);
        let ord = ledger
            .add_order("corbet-forge/cida", "abandoned order", None, 10)
            .unwrap();
        assert!(ledger
            .record_outcome(
                &ord.id,
                Outcome::Abandoned {
                    reason: "".into(),
                    by: "owner".into(),
                },
                11,
            )
            .is_err());
        assert!(ledger
            .record_outcome(
                &ord.id,
                Outcome::Abandoned {
                    reason: "obsolete".into(),
                    by: "   ".into(),
                },
                11,
            )
            .is_err());
        let res = ledger
            .record_outcome(
                &ord.id,
                Outcome::Abandoned {
                    reason: "obsolete".into(),
                    by: "owner".into(),
                },
                12,
            )
            .unwrap();
        assert_eq!(res.rule_id, "order-abandoned");
        assert!(res.created.is_empty());
        covered.insert(res.rule_id);
    }

    // 3. slice-landed (releases cross-repo dependent slice)
    {
        let dir = temp_dir("row-slice-landed");
        let ledger = Ledger::open(&dir);
        let s1 = ledger
            .add_slice(
                "corbet-forge/cidl",
                "lib slice",
                None,
                None,
                &[],
                None,
                None,
                CLASS,
                10,
            )
            .unwrap();
        let s2 = ledger
            .add_slice(
                "corbet-forge/cida",
                "consumer slice",
                None,
                None,
                std::slice::from_ref(&s1.id),
                None,
                None,
                CLASS,
                11,
            )
            .unwrap();
        assert_eq!(s2.state, ItemState::Waiting);
        let res = ledger
            .record_outcome(
                &s1.id,
                Outcome::Landed {
                    commit_id: "aaaa1111".into(),
                },
                12,
            )
            .unwrap();
        assert_eq!(res.rule_id, "slice-landed");
        assert_eq!(res.released, vec![s2.id.clone()]);
        assert_eq!(
            Ledger::open(&dir).get(&s2.id).unwrap().unwrap().state,
            ItemState::Ready
        );
        covered.insert(res.rule_id);
    }

    // 4. slice-superseded (creates named smaller slices & rewrites dependents)
    {
        let dir = temp_dir("row-slice-superseded");
        let ledger = Ledger::open(&dir);
        let ord = ledger
            .add_order("corbet-forge/cida", "big order", None, 10)
            .unwrap();
        let big = ledger
            .add_slice(
                "corbet-forge/cida",
                "too big",
                Some(&ord.id),
                None,
                &[],
                None,
                None,
                CLASS,
                11,
            )
            .unwrap();
        let dep = ledger
            .add_slice(
                "corbet-forge/cidq",
                "downstream",
                None,
                None,
                std::slice::from_ref(&big.id),
                None,
                None,
                CLASS,
                12,
            )
            .unwrap();
        let res = ledger
            .supersede_slice(
                &big.id,
                &[
                    NewSliceSpec {
                        id: Some("slc-small-a".into()),
                        title: "part A".into(),
                        brief: None,
                        prerequisites: vec![],
                    },
                    NewSliceSpec {
                        id: Some("slc-small-b".into()),
                        title: "part B".into(),
                        brief: None,
                        prerequisites: vec!["slc-small-a".into()],
                    },
                ],
                13,
            )
            .unwrap();
        assert_eq!(res.rule_id, "slice-superseded");
        assert_eq!(res.created.len(), 2);
        let reloaded = Ledger::open(&dir);
        let dep_after = reloaded.get(&dep.id).unwrap().unwrap();
        assert_eq!(
            dep_after.prerequisites,
            vec!["slc-small-a".to_string(), "slc-small-b".to_string()]
        );
        covered.insert(res.rule_id);
    }

    // 5. slice-abandoned
    {
        let dir = temp_dir("row-slice-abandoned");
        let ledger = Ledger::open(&dir);
        let s = ledger
            .add_slice(
                "corbet-forge/cida",
                "drop me",
                None,
                None,
                &[],
                None,
                None,
                CLASS,
                10,
            )
            .unwrap();
        let res = ledger
            .record_outcome(
                &s.id,
                Outcome::Abandoned {
                    reason: "duplicate".into(),
                    by: "lead".into(),
                },
                11,
            )
            .unwrap();
        assert_eq!(res.rule_id, "slice-abandoned");
        assert!(res.created.is_empty());
        covered.insert(res.rule_id);
    }

    // 6. attempt-passed -> Review of exact base..tip with immutable commit ref
    {
        let dir = temp_dir("row-attempt-passed");
        let ledger = Ledger::open(&dir);
        let (_ord, _slc, att) = setup_attempt(&ledger, "base0001");
        let res = ledger
            .record_outcome(
                &att,
                Outcome::Passed {
                    builder_session: None,
                    base_commit: None,
                    commit_id: "tip0002".into(),
                    commit_ref: String::new(), // auto-populated immutable ref
                    builder: Some("b1".into()),
                    builder_maker: Some("maker-a".into()),
                    peak_kib: Some(1024),
                },
                110,
            )
            .unwrap();
        assert_eq!(res.rule_id, "attempt-passed");
        assert_eq!(res.created.len(), 1);
        let rev = &res.created[0];
        assert_eq!(rev.kind, ItemKind::Review);
        match &rev.details {
            ItemDetails::Review(rd) => {
                assert_eq!(rd.base_commit, "base0001");
                assert_eq!(rd.tip_commit, "tip0002");
                assert_eq!(
                    rd.commit_ref.as_deref(),
                    Some(format!("refs/cida/attempts/{att}").as_str())
                );
                assert_eq!(rd.builder_maker.as_deref(), Some("maker-a"));
            }
            _ => panic!("expected review details"),
        }
        covered.insert(res.rule_id);
    }

    // 7. attempt-failed-transport -> same attempt again, streak unchanged
    {
        let dir = temp_dir("row-attempt-transport");
        let ledger = Ledger::open(&dir);
        let (_ord, _slc, att) = setup_attempt(&ledger, "base0001");
        let res = ledger
            .record_outcome(
                &att,
                Outcome::Failed {
                    class: FailureClass::Transport,
                    reason: "503 upstream".into(),
                },
                110,
            )
            .unwrap();
        assert_eq!(res.rule_id, "attempt-failed-transport");
        assert_eq!(res.created.len(), 1);
        match &res.created[0].details {
            ItemDetails::Attempt(ad) => {
                assert_eq!(ad.failure_streak, 0);
                assert_eq!(ad.source_tier, SourceTier::Standard);
                assert_eq!(ad.attempt_number, 2);
            }
            _ => panic!("expected attempt"),
        }
        covered.insert(res.rule_id);
    }

    // 8, 9, 10. attempt-failed-build-1 -> retry; build-2 -> stronger source; build-3 -> replan order
    {
        let dir = temp_dir("row-attempt-build-1-2-3");
        let ledger = Ledger::open(&dir);
        let (ord, slc, att1) = setup_attempt(&ledger, "base0001");
        ledger.set_order_plan_empty(&ord, true, 105).unwrap();

        let r1 = ledger
            .record_outcome(
                &att1,
                Outcome::Failed {
                    class: FailureClass::Build,
                    reason: "compile error".into(),
                },
                110,
            )
            .unwrap();
        assert_eq!(r1.rule_id, "attempt-failed-build-1");
        let att2 = &r1.created[0];
        assert_eq!(att2.kind, ItemKind::Attempt);
        match &att2.details {
            ItemDetails::Attempt(ad) => {
                assert_eq!(ad.failure_streak, 1);
                assert_eq!(ad.source_tier, SourceTier::Standard);
            }
            _ => panic!("expected attempt"),
        }
        covered.insert(r1.rule_id);

        let r2 = ledger
            .record_outcome(
                &att2.id,
                Outcome::Failed {
                    class: FailureClass::Build,
                    reason: "still failing".into(),
                },
                111,
            )
            .unwrap();
        assert_eq!(r2.rule_id, "attempt-failed-build-2");
        let att3 = &r2.created[0];
        assert_eq!(att3.kind, ItemKind::Attempt);
        match &att3.details {
            ItemDetails::Attempt(ad) => {
                assert_eq!(ad.failure_streak, 2);
                assert_eq!(ad.source_tier, SourceTier::Stronger);
            }
            _ => panic!("expected stronger attempt"),
        }
        covered.insert(r2.rule_id);

        let r3 = ledger
            .record_outcome(
                &att3.id,
                Outcome::Failed {
                    class: FailureClass::Build,
                    reason: "third failure".into(),
                },
                112,
            )
            .unwrap();
        assert_eq!(r3.rule_id, "attempt-failed-build-3");
        let replan = &r3.created[0];
        assert_eq!(replan.kind, ItemKind::Order);
        match &replan.details {
            ItemDetails::Order(od) => {
                assert_eq!(od.replan_of.as_deref(), Some(slc.as_str()));
                assert!(!od.plan_empty);
            }
            _ => panic!("expected replan order"),
        }
        // Owning order's plan_empty must be reset to false.
        let reloaded_ord = Ledger::open(&dir).get(&ord).unwrap().unwrap();
        match reloaded_ord.details {
            ItemDetails::Order(od) => assert!(!od.plan_empty),
            _ => panic!("expected order"),
        }
        covered.insert(r3.rule_id);
    }

    // 11, 12, 13. attempt-timed-out-1 -> retry; timed-out-2 -> stronger; timed-out-3 -> replan
    {
        let dir = temp_dir("row-attempt-timeout-1-2-3");
        let ledger = Ledger::open(&dir);
        let (_ord, slc, att1) = setup_attempt(&ledger, "base0001");
        let r1 = ledger
            .record_outcome(
                &att1,
                Outcome::TimedOut {
                    reason: "2400s".into(),
                },
                110,
            )
            .unwrap();
        assert_eq!(r1.rule_id, "attempt-timed-out-1");
        covered.insert(r1.rule_id);

        let r2 = ledger
            .record_outcome(
                &r1.created[0].id,
                Outcome::TimedOut {
                    reason: "2400s".into(),
                },
                111,
            )
            .unwrap();
        assert_eq!(r2.rule_id, "attempt-timed-out-2");
        match &r2.created[0].details {
            ItemDetails::Attempt(ad) => assert_eq!(ad.source_tier, SourceTier::Stronger),
            _ => panic!("expected stronger attempt"),
        }
        covered.insert(r2.rule_id);

        let r3 = ledger
            .record_outcome(
                &r2.created[0].id,
                Outcome::TimedOut {
                    reason: "2400s".into(),
                },
                112,
            )
            .unwrap();
        assert_eq!(r3.rule_id, "attempt-timed-out-3");
        assert_eq!(r3.created[0].kind, ItemKind::Order);
        match &r3.created[0].details {
            ItemDetails::Order(od) => assert_eq!(od.replan_of.as_deref(), Some(slc.as_str())),
            _ => panic!("expected replan order"),
        }
        covered.insert(r3.rule_id);
    }

    // 14. attempt-abandoned
    {
        let dir = temp_dir("row-attempt-abandoned");
        let ledger = Ledger::open(&dir);
        let (_ord, _slc, att) = setup_attempt(&ledger, "base0001");
        let res = ledger
            .record_outcome(
                &att,
                Outcome::Abandoned {
                    reason: "cancelled".into(),
                    by: "owner".into(),
                },
                110,
            )
            .unwrap();
        assert_eq!(res.rule_id, "attempt-abandoned");
        assert!(res.created.is_empty());
        covered.insert(res.rule_id);
    }

    // 15. review-land (plus same-maker & wrong-tip rejection)
    {
        let dir = temp_dir("row-review-land");
        let ledger = Ledger::open(&dir);
        let (_ord, _slc, rev) = setup_review(&ledger, "base1", "tip1", "maker-a");
        // Same maker MUST be refused.
        let err = ledger
            .record_outcome(
                &rev,
                Outcome::Land {
                    reviewer_session: None,
                    reviewer: "rev-a".into(),
                    reviewer_kind: Default::default(),
                    reviewer_maker: "maker-a".into(),
                    reviewed_base: "base1".into(),
                    reviewed_tip: "tip1".into(),
                },
                110,
            )
            .unwrap_err();
        assert!(matches!(err, LedgerError::SameMakerReview { .. }));
        // Wrong tip MUST be refused.
        let err = ledger
            .record_outcome(
                &rev,
                Outcome::Land {
                    reviewer_session: None,
                    reviewer: "rev-b".into(),
                    reviewer_kind: Default::default(),
                    reviewer_maker: "maker-b".into(),
                    reviewed_base: "base1".into(),
                    reviewed_tip: "wrongtip".into(),
                },
                110,
            )
            .unwrap_err();
        assert!(matches!(err, LedgerError::ReviewedTipMismatch { .. }));
        // Independent maker on exact base..tip succeeds -> Check.
        let res = ledger
            .record_outcome(
                &rev,
                Outcome::Land {
                    reviewer_session: None,
                    reviewer: "rev-b".into(),
                    reviewer_kind: Default::default(),
                    reviewer_maker: "maker-b".into(),
                    reviewed_base: "base1".into(),
                    reviewed_tip: "tip1".into(),
                },
                111,
            )
            .unwrap();
        assert_eq!(res.rule_id, "review-land");
        assert_eq!(res.created[0].kind, ItemKind::Check);
        match &res.created[0].details {
            ItemDetails::Check(cd) => {
                assert_eq!(cd.commit_id, "tip1");
                assert_eq!(cd.review_id.as_deref(), Some(rev.as_str()));
            }
            _ => panic!("expected check"),
        }
        covered.insert(res.rule_id);
    }

    // 16. review-fix -> repair attempt with review attached -> then a NEW review of the new tip
    {
        let dir = temp_dir("row-review-fix");
        let ledger = Ledger::open(&dir);
        let (_ord, _slc, rev1) = setup_review(&ledger, "base1", "tip1", "maker-a");
        let res = ledger
            .record_outcome(
                &rev1,
                Outcome::Fix {
                    reviewer_session: None,
                    reviewer: "rev-b".into(),
                    reviewer_kind: Default::default(),
                    reviewer_maker: "maker-b".into(),
                    reviewed_base: "base1".into(),
                    reviewed_tip: "tip1".into(),
                    feedback: "handle empty input".into(),
                },
                110,
            )
            .unwrap();
        assert_eq!(res.rule_id, "review-fix");
        let repair_att = &res.created[0];
        assert_eq!(repair_att.kind, ItemKind::Attempt);
        match &repair_att.details {
            ItemDetails::Attempt(ad) => {
                let attached = ad.attached_review.as_deref().unwrap_or("");
                assert!(attached.contains(&rev1));
                assert!(attached.contains("handle empty input"));
            }
            _ => panic!("expected repair attempt"),
        }
        // When repair attempt passes with tip2, a BRAND NEW review of base1..tip2 is created.
        let passed = ledger
            .record_outcome(
                &repair_att.id,
                Outcome::Passed {
                    builder_session: None,
                    base_commit: None,
                    commit_id: "tip2".into(),
                    commit_ref: format!("refs/cida/attempts/{}", repair_att.id),
                    builder: Some("b2".into()),
                    builder_maker: Some("maker-a".into()),
                    peak_kib: None,
                },
                111,
            )
            .unwrap();
        let rev2 = &passed.created[0];
        assert_eq!(rev2.kind, ItemKind::Review);
        assert_ne!(rev2.id, rev1);
        match &rev2.details {
            ItemDetails::Review(rd) => {
                assert_eq!(rd.base_commit, "base1");
                assert_eq!(rd.tip_commit, "tip2");
            }
            _ => panic!("expected new review"),
        }
        covered.insert(res.rule_id);
    }

    // 17. review-invalid -> fresh review on same base..tip
    {
        let dir = temp_dir("row-review-invalid");
        let ledger = Ledger::open(&dir);
        let (_ord, _slc, rev1) = setup_review(&ledger, "base1", "tip1", "maker-a");
        let res = ledger
            .record_outcome(
                &rev1,
                Outcome::Invalid {
                    reason: "unparseable verdict".into(),
                },
                110,
            )
            .unwrap();
        assert_eq!(res.rule_id, "review-invalid");
        let rev2 = &res.created[0];
        assert_eq!(rev2.kind, ItemKind::Review);
        assert_ne!(rev2.id, rev1);
        match &rev2.details {
            ItemDetails::Review(rd) => {
                assert_eq!(rd.base_commit, "base1");
                assert_eq!(rd.tip_commit, "tip1");
            }
            _ => panic!("expected review"),
        }
        covered.insert(res.rule_id);
    }

    // 18. review-abandoned
    {
        let dir = temp_dir("row-review-abandoned");
        let ledger = Ledger::open(&dir);
        let (_ord, _slc, rev) = setup_review(&ledger, "base1", "tip1", "maker-a");
        let res = ledger
            .record_outcome(
                &rev,
                Outcome::Abandoned {
                    reason: "superseded".into(),
                    by: "lead".into(),
                },
                110,
            )
            .unwrap();
        assert_eq!(res.rule_id, "review-abandoned");
        covered.insert(res.rule_id);
    }

    // 19. check-green -> Landing
    {
        let dir = temp_dir("row-check-green");
        let ledger = Ledger::open(&dir);
        let (_ord, _slc, chk) = setup_check(&ledger, "base1", "tip1");
        let res = ledger.record_outcome(&chk, Outcome::Green, 110).unwrap();
        assert_eq!(res.rule_id, "check-green");
        assert_eq!(res.created[0].kind, ItemKind::Landing);
        match &res.created[0].details {
            ItemDetails::Landing(ld) => {
                assert_eq!(ld.commit_id, "tip1");
                assert_eq!(ld.check_id.as_deref(), Some(chk.as_str()));
            }
            _ => panic!("expected landing"),
        }
        covered.insert(res.rule_id);
    }

    // 20. check-red -> repair attempt with log attached
    {
        let dir = temp_dir("row-check-red");
        let ledger = Ledger::open(&dir);
        let (_ord, _slc, chk) = setup_check(&ledger, "base1", "tip1");
        let res = ledger
            .record_outcome(
                &chk,
                Outcome::Red {
                    log: "test foo failed at line 42".into(),
                },
                110,
            )
            .unwrap();
        assert_eq!(res.rule_id, "check-red");
        assert_eq!(res.created[0].kind, ItemKind::Attempt);
        match &res.created[0].details {
            ItemDetails::Attempt(ad) => {
                assert_eq!(
                    ad.attached_log.as_deref(),
                    Some("test foo failed at line 42")
                );
            }
            _ => panic!("expected repair attempt"),
        }
        covered.insert(res.rule_id);
    }

    // 21. check-abandoned
    {
        let dir = temp_dir("row-check-abandoned");
        let ledger = Ledger::open(&dir);
        let (_ord, _slc, chk) = setup_check(&ledger, "base1", "tip1");
        let res = ledger
            .record_outcome(
                &chk,
                Outcome::Abandoned {
                    reason: "cancelled".into(),
                    by: "owner".into(),
                },
                110,
            )
            .unwrap();
        assert_eq!(res.rule_id, "check-abandoned");
        covered.insert(res.rule_id);
    }

    // 22. landing-landed -> marks owning slice landed & releases dependent slice
    {
        let dir = temp_dir("row-landing-landed");
        let ledger = Ledger::open(&dir);
        let (_ord, slc, lnd) = setup_landing(&ledger, "base1", "tip1");
        let dep = ledger
            .add_slice(
                "corbet-forge/cidq",
                "waits on cida",
                None,
                None,
                std::slice::from_ref(&slc),
                None,
                None,
                CLASS,
                106,
            )
            .unwrap();
        assert_eq!(dep.state, ItemState::Waiting);
        let res = ledger
            .record_outcome(
                &lnd,
                Outcome::Landed {
                    commit_id: "tip1".into(),
                },
                110,
            )
            .unwrap();
        assert_eq!(res.rule_id, "landing-landed");
        assert_eq!(res.landed_slice.as_deref(), Some(slc.as_str()));
        assert_eq!(res.released, vec![dep.id.clone()]);
        let reloaded = Ledger::open(&dir);
        assert_eq!(
            reloaded.get(&slc).unwrap().unwrap().state,
            ItemState::Terminal
        );
        assert_eq!(
            reloaded.get(&dep.id).unwrap().unwrap().state,
            ItemState::Ready
        );
        covered.insert(res.rule_id);
    }

    // 23. landing-queued -> follow-up landing carrying queue_ref
    {
        let dir = temp_dir("row-landing-queued");
        let ledger = Ledger::open(&dir);
        let (_ord, _slc, lnd) = setup_landing(&ledger, "base1", "tip1");
        let res = ledger
            .record_outcome(
                &lnd,
                Outcome::Queued {
                    queue_ref: "queue/auto/slice-1".into(),
                },
                110,
            )
            .unwrap();
        assert_eq!(res.rule_id, "landing-queued");
        assert_eq!(res.created[0].kind, ItemKind::Landing);
        match &res.created[0].details {
            ItemDetails::Landing(ld) => {
                assert_eq!(ld.queue_ref.as_deref(), Some("queue/auto/slice-1"));
                assert_eq!(ld.commit_id, "tip1");
            }
            _ => panic!("expected queued follow-up landing"),
        }
        covered.insert(res.rule_id);
    }

    // 24..28. landing-refused-* (every RefusalReason)
    for (reason, expected_rule, expected_kind, expect_seed) in [
        (
            RefusalReason::Transport,
            "landing-refused-transport",
            ItemKind::Landing,
            false,
        ),
        (
            RefusalReason::Conflict,
            "landing-refused-conflict",
            ItemKind::Attempt,
            false,
        ),
        (
            RefusalReason::CheckFailed,
            "landing-refused-check-failed",
            ItemKind::Attempt,
            false,
        ),
        (
            RefusalReason::Policy,
            "landing-refused-policy",
            ItemKind::Attempt,
            false,
        ),
        (
            RefusalReason::EmptyRepo,
            "landing-refused-empty-repo",
            ItemKind::Attempt,
            true,
        ),
    ] {
        let dir = temp_dir(&format!("row-{expected_rule}"));
        let ledger = Ledger::open(&dir);
        let (_ord, _slc, lnd) = setup_landing(&ledger, "base1", "tip1");
        let res = ledger
            .record_outcome(
                &lnd,
                Outcome::Refused {
                    reason,
                    log: format!("refusal detail for {expected_rule}"),
                },
                110,
            )
            .unwrap();
        assert_eq!(res.rule_id, expected_rule);
        assert_eq!(res.created.len(), 1);
        assert_eq!(res.created[0].kind, expected_kind);
        if expect_seed {
            match &res.created[0].details {
                ItemDetails::Attempt(ad) => assert!(ad.seed_empty_repo),
                _ => panic!("expected seed attempt"),
            }
        }
        covered.insert(res.rule_id);
    }

    // 29. landing-abandoned
    {
        let dir = temp_dir("row-landing-abandoned");
        let ledger = Ledger::open(&dir);
        let (_ord, _slc, lnd) = setup_landing(&ledger, "base1", "tip1");
        let res = ledger
            .record_outcome(
                &lnd,
                Outcome::Abandoned {
                    reason: "withdrawn".into(),
                    by: "owner".into(),
                },
                110,
            )
            .unwrap();
        assert_eq!(res.rule_id, "landing-abandoned");
        covered.insert(res.rule_id);
    }

    // 30 to 33. replayed on a moved main, by the check before it runs or by the landing
    // -> check again, or review again if it changed
    for (at_check, identical, rule, kind) in [
        (false, true, "landing-replayed", ItemKind::Check),
        (false, false, "landing-replayed-changed", ItemKind::Review),
        (true, true, "check-replayed", ItemKind::Check),
        (true, false, "check-replayed-changed", ItemKind::Review),
    ] {
        let dir = temp_dir(&format!("row-{rule}"));
        let ledger = Ledger::open(&dir);
        let (_ord, _slc, att) = setup_attempt(&ledger, "base1");
        let built = Outcome::Passed {
            builder_session: None,
            base_commit: None,
            commit_id: "tip1".into(),
            commit_ref: format!("refs/cida/attempts/{att}"),
            builder: Some("builder-a".into()),
            builder_maker: Some("maker-a".into()),
            peak_kib: None,
        };
        let res = ledger.record_built(&att, built, None, 103).unwrap();
        let land = Outcome::Land {
            reviewer_session: None,
            reviewer: "reviewer-b".into(),
            reviewer_kind: Default::default(),
            reviewer_maker: "maker-b".into(),
            reviewed_base: "base1".into(),
            reviewed_tip: "tip1".into(),
        };
        let res = ledger
            .record_outcome(&res.created[0].id, land, 104)
            .unwrap();
        let res = if at_check {
            res
        } else {
            ledger
                .record_outcome(&res.created[0].id, Outcome::Green, 105)
                .unwrap()
        };
        let moved = res.created[0].id.clone();
        let res = ledger
            .record_outcome(
                &moved,
                Outcome::Replayed {
                    base_commit: "base2".into(),
                    commit_id: "tip2".into(),
                    identical,
                },
                110,
            )
            .unwrap();
        assert_eq!(res.rule_id, rule);
        assert_eq!(res.created[0].kind, kind);
        covered.insert(res.rule_id);
    }

    // 32. landing refused because the reviewed commit is gone -> attempt from main
    {
        let dir = temp_dir("row-landing-refused-lost");
        let ledger = Ledger::open(&dir);
        let (_ord, _slc, lnd) = setup_landing(&ledger, "base1", "tip1");
        let refused = Outcome::Refused {
            reason: RefusalReason::Lost,
            log: "gone".into(),
        };
        let res = ledger.record_outcome(&lnd, refused, 110).unwrap();
        assert_eq!(res.rule_id, "landing-refused-lost");
        assert_eq!(res.created[0].kind, ItemKind::Attempt);
        covered.insert(res.rule_id);
    }

    // Verify EVERY SINGLE ROW of SUCCESSOR_TABLE was executed above.
    for row in SUCCESSOR_TABLE {
        assert!(
            covered.contains(row.id),
            "row '{}' in SUCCESSOR_TABLE was not exercised by test!",
            row.id
        );
    }
    assert_eq!(covered.len(), SUCCESSOR_TABLE.len());
}

#[test]
fn order_with_one_unlanded_slice_cannot_become_done() {
    let dir = temp_dir("order-invariant");
    let ledger = Ledger::open(&dir);

    let ord = ledger
        .add_order("corbet-forge/cida", "feature order", None, 10)
        .unwrap();
    let s1 = ledger
        .add_slice(
            "corbet-forge/cida",
            "slice 1",
            Some(&ord.id),
            None,
            &[],
            None,
            None,
            CLASS,
            11,
        )
        .unwrap();
    let s2 = ledger
        .add_slice(
            "corbet-forge/cida",
            "slice 2",
            Some(&ord.id),
            None,
            &[],
            None,
            None,
            CLASS,
            12,
        )
        .unwrap();

    // Even if planner says plan_empty=true, unlanded slices block Done.
    ledger.set_order_plan_empty(&ord.id, true, 13).unwrap();
    let err = ledger
        .record_outcome(&ord.id, Outcome::Done, 14)
        .unwrap_err();
    match err {
        LedgerError::OrderNotComplete {
            plan_empty,
            unlanded_slices,
            ..
        } => {
            assert!(plan_empty);
            assert_eq!(unlanded_slices.len(), 2);
        }
        other => panic!("expected OrderNotComplete, got {other:?}"),
    }

    // Land slice 1; slice 2 is STILL unlanded -> order MUST STILL be refused.
    ledger
        .record_outcome(
            &s1.id,
            Outcome::Landed {
                commit_id: "aaa111".into(),
            },
            15,
        )
        .unwrap();
    let err = ledger
        .record_outcome(&ord.id, Outcome::Done, 16)
        .unwrap_err();
    match err {
        LedgerError::OrderNotComplete {
            plan_empty,
            unlanded_slices,
            ..
        } => {
            assert!(plan_empty);
            assert_eq!(unlanded_slices, vec![s2.id.clone()]);
        }
        other => panic!("expected OrderNotComplete with s2, got {other:?}"),
    }

    // Superseding slice 2 into s2a and s2b still blocks Done until BOTH replacements resolve.
    ledger
        .supersede_slice(
            &s2.id,
            &[
                NewSliceSpec {
                    id: Some("slc-2a".into()),
                    title: "2a".into(),
                    brief: None,
                    prerequisites: vec![],
                },
                NewSliceSpec {
                    id: Some("slc-2b".into()),
                    title: "2b".into(),
                    brief: None,
                    prerequisites: vec![],
                },
            ],
            17,
        )
        .unwrap();
    assert!(matches!(
        ledger.record_outcome(&ord.id, Outcome::Done, 18),
        Err(LedgerError::OrderNotComplete { .. })
    ));

    // Land slc-2a, abandon slc-2b with reason + actor -> now order CAN become Done.
    ledger
        .record_outcome(
            "slc-2a",
            Outcome::Landed {
                commit_id: "bbb222".into(),
            },
            19,
        )
        .unwrap();
    assert!(matches!(
        ledger.record_outcome(&ord.id, Outcome::Done, 20),
        Err(LedgerError::OrderNotComplete { .. })
    ));

    ledger
        .record_outcome(
            "slc-2b",
            Outcome::Abandoned {
                reason: "no longer needed".into(),
                by: "owner".into(),
            },
            21,
        )
        .unwrap();

    // If plan_empty is false, still refused even with all slices resolved.
    ledger.set_order_plan_empty(&ord.id, false, 22).unwrap();
    assert!(matches!(
        ledger.record_outcome(&ord.id, Outcome::Done, 23),
        Err(LedgerError::OrderNotComplete {
            plan_empty: false,
            ..
        })
    ));

    // With plan_empty=true and all slices landed/abandoned, Done succeeds.
    ledger.set_order_plan_empty(&ord.id, true, 24).unwrap();
    let done = ledger.record_outcome(&ord.id, Outcome::Done, 25).unwrap();
    assert_eq!(done.item.state, ItemState::Terminal);
    assert_eq!(done.item.outcome, Some(Outcome::Done));
}

#[test]
fn diamond_cross_repo_prerequisites_and_why() {
    let dir = temp_dir("cross-repo-prereqs");
    let ledger = Ledger::open(&dir);

    let a = ledger
        .add_slice(
            "corbet-forge/cidl",
            "types",
            None,
            None,
            &[],
            None,
            None,
            CLASS,
            10,
        )
        .unwrap();
    let b = ledger
        .add_slice(
            "corbet-forge/cidc",
            "client",
            None,
            None,
            &[],
            None,
            None,
            CLASS,
            11,
        )
        .unwrap();
    let c = ledger
        .add_slice(
            "corbet-forge/cida",
            "consumer",
            None,
            None,
            &[a.id.clone(), b.id.clone()],
            None,
            None,
            CLASS,
            12,
        )
        .unwrap();
    assert_eq!(c.state, ItemState::Waiting);

    let why1 = ledger.why(&c.id, 13).unwrap();
    match why1.reason {
        WhyReason::WaitingOnPrerequisites { unmet } => assert_eq!(unmet.len(), 2),
        other => panic!("expected WaitingOnPrerequisites, got {other:?}"),
    }

    // Landing A alone leaves C waiting on B.
    ledger
        .record_outcome(
            &a.id,
            Outcome::Landed {
                commit_id: "aaa".into(),
            },
            14,
        )
        .unwrap();
    assert_eq!(
        ledger.get(&c.id).unwrap().unwrap().state,
        ItemState::Waiting
    );
    let why2 = ledger.why(&c.id, 15).unwrap();
    match why2.reason {
        WhyReason::WaitingOnPrerequisites { unmet } => {
            assert_eq!(unmet.len(), 1);
            assert_eq!(unmet[0].id, b.id);
        }
        other => panic!("expected WaitingOnPrerequisites(b), got {other:?}"),
    }

    // Landing B releases C to Ready.
    let res = ledger
        .record_outcome(
            &b.id,
            Outcome::Landed {
                commit_id: "bbb".into(),
            },
            16,
        )
        .unwrap();
    assert_eq!(res.released, vec![c.id.clone()]);
    assert_eq!(ledger.get(&c.id).unwrap().unwrap().state, ItemState::Ready);
}

#[test]
fn leases_renew_expire_and_reconcile_dead_or_rebooted_processes() {
    let dir = temp_dir("leases");
    let proc_root = make_fake_proc(&dir, "boot-1", &[(1001, 'S', 500), (1002, 'S', 600)]);
    let ledger = Ledger::with_proc_root(dir.join("store"), &proc_root);

    let s1 = ledger
        .add_slice(
            "corbet-forge/cida",
            "s1",
            None,
            None,
            &[],
            None,
            None,
            CLASS,
            100,
        )
        .unwrap();
    let s2 = ledger
        .add_slice(
            "corbet-forge/cida",
            "s2",
            None,
            None,
            &[],
            None,
            None,
            CLASS,
            100,
        )
        .unwrap();

    // Acquire leases on both slices.
    ledger
        .acquire_lease(&s1.id, "worker-1", 1001, 60, 100)
        .unwrap();
    ledger
        .acquire_lease(&s2.id, "worker-2", 1002, 60, 100)
        .unwrap();

    // Competing lease refused.
    assert!(matches!(
        ledger.acquire_lease(&s1.id, "worker-other", 1003, 60, 110),
        Err(LedgerError::AlreadyLeased { .. })
    ));

    // Renew s1 extends expiry to 220; wrong holder refused.
    assert!(matches!(
        ledger.renew_lease(&s1.id, "wrong", 60, 120),
        Err(LedgerError::LeaseMismatch { .. })
    ));
    ledger.renew_lease(&s1.id, "worker-1", 100, 120).unwrap();

    // At t=130 both alive and unexpired -> reconcile changes nothing.
    let rep0 = ledger.reconcile(130).unwrap();
    assert!(rep0.is_empty());

    // Kill process 1002 (remove /proc/1002) -> dead-PID lease reclaimed even before expiry!
    fs::remove_dir_all(proc_root.join("1002")).unwrap();
    let rep1 = ledger.reconcile(135).unwrap();
    assert_eq!(rep1.reclaimed_dead_pid, vec![s2.id.clone()]);
    assert_eq!(ledger.get(&s2.id).unwrap().unwrap().state, ItemState::Ready);
    assert_eq!(
        ledger.get(&s1.id).unwrap().unwrap().state,
        ItemState::Running
    );

    // At t=220 s1's lease expires, but its process still runs: time alone does not take it.
    assert!(ledger.reconcile(220).unwrap().is_empty());
    // With the process gone as well, the expired lease is reclaimed to Ready.
    let stat = fs::read(proc_root.join("1001/stat")).unwrap();
    fs::remove_dir_all(proc_root.join("1001")).unwrap();
    let rep2 = ledger.reconcile(221).unwrap();
    assert_eq!(rep2.reclaimed_expired, vec![s1.id.clone()]);
    assert_eq!(ledger.get(&s1.id).unwrap().unwrap().state, ItemState::Ready);
    fs::create_dir_all(proc_root.join("1001")).unwrap();
    fs::write(proc_root.join("1001/stat"), stat).unwrap();

    // Re-acquire s1 under boot-1, then simulate a reboot (boot-2) -> reclaimed on startup!
    ledger
        .acquire_lease(&s1.id, "worker-1", 1001, 600, 230)
        .unwrap();
    fs::write(proc_root.join("sys/kernel/random/boot_id"), "boot-2\n").unwrap();
    let rep3 = ledger.reconcile(240).unwrap();
    assert_eq!(rep3.reclaimed_dead_pid, vec![s1.id.clone()]);
    assert_eq!(ledger.get(&s1.id).unwrap().unwrap().state, ItemState::Ready);
}

#[test]
fn compaction_and_truncated_wal_tail_recovery() {
    let dir = temp_dir("compaction-wal");
    let ledger = Ledger::open(&dir).with_compact_threshold(3);

    let ord = ledger
        .add_order("corbet-forge/cida", "compact me", None, 10)
        .unwrap();
    let s1 = ledger
        .add_slice(
            "corbet-forge/cida",
            "s1",
            Some(&ord.id),
            None,
            &[],
            None,
            None,
            CLASS,
            11,
        )
        .unwrap();
    let s2 = ledger
        .add_slice(
            "corbet-forge/cida",
            "s2",
            Some(&ord.id),
            None,
            &[],
            None,
            None,
            CLASS,
            12,
        )
        .unwrap();

    // Threshold 3 triggered compaction: snapshot exists and log is truncated.
    assert!(snapshot_path(&dir).exists());
    assert_eq!(fs::metadata(log_path(&dir)).unwrap().len(), 0);

    // Append one more transaction, then simulate a mid-write crash partial line at EOF.
    let s3 = ledger
        .add_slice(
            "corbet-forge/cida",
            "s3",
            Some(&ord.id),
            None,
            &[],
            None,
            None,
            CLASS,
            13,
        )
        .unwrap();
    {
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(log_path(&dir))
            .unwrap();
        f.write_all(b"deadbeef\t{\"seq\":999,\"patch\":truncated")
            .unwrap();
        f.sync_all().unwrap();
    }

    // Lock-free load ignores the partial trailing line and preserves all 4 committed items.
    let loaded = load_store(&dir).unwrap();
    assert!(loaded.repair_truncate_to.is_some());
    assert!(loaded.state.items.contains_key(&ord.id));
    assert!(loaded.state.items.contains_key(&s1.id));
    assert!(loaded.state.items.contains_key(&s2.id));
    assert!(loaded.state.items.contains_key(&s3.id));

    // Next write repairs the truncated tail cleanly and persists s4.
    let s4 = ledger
        .add_slice(
            "corbet-forge/cida",
            "s4",
            Some(&ord.id),
            None,
            &[],
            None,
            None,
            CLASS,
            14,
        )
        .unwrap();
    let reloaded = Ledger::open(&dir);
    assert!(reloaded.get(&s4.id).unwrap().is_some());
    assert!(load_store(&dir).unwrap().repair_truncate_to.is_none());
}

/// A repair attempt starts from the tip that was reviewed or checked, and a base resolved by
/// the executor (no slice base, or a rebase onto a moved branch) is what the review covers.
#[test]
fn repair_attempt_keeps_start_commit_and_review_uses_resolved_base() {
    let dir = temp_dir("start-commit");
    let ledger = Ledger::open(&dir);
    let (_, _, rev) = setup_review(&ledger, "base0", "tip1", "maker-a");
    let res = ledger
        .record_outcome(
            &rev,
            Outcome::Fix {
                reviewer_session: None,
                reviewer: "reviewer-b".to_string(),
                reviewer_kind: Default::default(),
                reviewer_maker: "maker-b".to_string(),
                reviewed_base: "base0".to_string(),
                reviewed_tip: "tip1".to_string(),
                feedback: "please fix".to_string(),
            },
            104,
        )
        .expect("fix");
    let repair = res.created[0].clone();
    let ItemDetails::Attempt(ad) = &repair.details else {
        panic!("expected attempt");
    };
    assert_eq!(ad.start_commit.as_deref(), Some("tip1"));
    // No fixed base is carried over: the repair is built on main as it is when it starts.
    assert_eq!(ad.base_commit, None);

    // A transport retry keeps the starting point.
    let res = ledger
        .record_outcome(
            &repair.id,
            Outcome::Failed {
                class: FailureClass::Transport,
                reason: "quota".to_string(),
            },
            105,
        )
        .expect("transport");
    let retry = res.created[0].clone();
    let ItemDetails::Attempt(ad) = &retry.details else {
        panic!("expected attempt");
    };
    assert_eq!(ad.start_commit.as_deref(), Some("tip1"));

    let res = ledger
        .record_outcome(
            &retry.id,
            Outcome::Passed {
                builder_session: None,
                commit_id: "tip2".to_string(),
                commit_ref: String::new(),
                base_commit: Some("main2".to_string()),
                builder: None,
                builder_maker: Some("maker-a".to_string()),
                peak_kib: None,
            },
            106,
        )
        .expect("passed");
    let ItemDetails::Review(rd) = &res.created[0].details else {
        panic!("expected review");
    };
    assert_eq!(
        (rd.base_commit.as_str(), rd.tip_commit.as_str()),
        ("main2", "tip2")
    );
}

/// Pass the attempt of a fresh slice in `order` and return the review it creates.
fn review_in_order(ledger: &Ledger, order: &str, builder_session: Option<&str>) -> String {
    let slice = ledger
        .add_slice(
            "corbet-forge/cida",
            "s",
            Some(order),
            None,
            &[],
            Some("base1"),
            None,
            CLASS,
            101,
        )
        .expect("slice");
    let att = ledger.commission_attempt(&slice.id, 102).expect("attempt");
    let res = ledger
        .record_outcome(
            &att.id,
            Outcome::Passed {
                commit_id: "tip1".into(),
                commit_ref: String::new(),
                base_commit: None,
                builder: Some("builder".into()),
                builder_maker: Some("maker-a".into()),
                builder_session: builder_session.map(str::to_string),
                peak_kib: None,
            },
            103,
        )
        .expect("passed");
    res.created[0].id.clone()
}

fn verdict(maker: &str, session: Option<&str>, fix: bool) -> Outcome {
    if fix {
        Outcome::Fix {
            reviewer: "r".into(),
            reviewer_kind: Default::default(),
            reviewer_maker: maker.into(),
            reviewed_base: "base1".into(),
            reviewed_tip: "tip1".into(),
            feedback: "no".into(),
            reviewer_session: session.map(str::to_string),
        }
    } else {
        Outcome::Land {
            reviewer: "r".into(),
            reviewer_kind: Default::default(),
            reviewer_maker: maker.into(),
            reviewed_base: "base1".into(),
            reviewed_tip: "tip1".into(),
            reviewer_session: session.map(str::to_string),
        }
    }
}

/// `None` means accepted; otherwise which refusal.
fn refusal(result: Result<cida::ledger::OutcomeResult, LedgerError>) -> Option<&'static str> {
    match result {
        Ok(_) => None,
        Err(LedgerError::SameSessionReview { .. }) => Some("session"),
        Err(LedgerError::SameMakerReview { .. }) => Some("maker"),
        Err(other) => panic!("unexpected: {other}"),
    }
}

#[test]
fn review_independence_is_judged_by_session_and_maker() {
    let dir = temp_dir("independence");
    let ledger = Ledger::open(&dir);
    let order = ledger
        .add_order("corbet-forge/cida", "o", None, 100)
        .expect("order")
        .id;
    let (a, b) = (Some("session-a"), Some("session-b"));
    for (builder, maker, reviewer, expected) in [
        (a, "maker-a", b, None),
        (a, "maker-b", b, None),
        (a, "maker-a", a, Some("session")),
        (a, "maker-b", a, Some("session")),
        (None, "maker-a", b, Some("maker")),
        (a, "maker-a", None, Some("maker")),
        (None, "maker-a", None, Some("maker")),
        (a, "maker-a", Some(" "), Some("maker")),
        (None, "maker-b", None, None),
    ] {
        for fix in [false, true] {
            let review = review_in_order(&ledger, &order, builder);
            let got = refusal(ledger.record_outcome(&review, verdict(maker, reviewer, fix), 110));
            assert_eq!(got, expected, "{builder:?} {maker} {reviewer:?} fix={fix}");
        }
    }
}

#[test]
fn an_order_may_demand_another_maker_also_after_a_replan() {
    let dir = temp_dir("strict");
    let ledger = Ledger::open(&dir);
    let order = ledger
        .add_order("corbet-forge/cida", "critical", None, 100)
        .expect("order")
        .id;
    ledger
        .set_order_require_other_maker(&order, true, 100)
        .expect("set");
    let (a, b) = (Some("session-a"), Some("session-b"));
    let review = review_in_order(&ledger, &order, a);
    for fix in [false, true] {
        let got = refusal(ledger.record_outcome(&review, verdict("maker-a", b, fix), 110));
        assert_eq!(got, Some("maker"));
    }
    let got = refusal(ledger.record_outcome(&review, verdict("maker-b", b, false), 111));
    assert_eq!(got, None);

    // Three failed builds make a replan order; slices planned under it stay critical.
    let slice = ledger
        .add_slice(
            "corbet-forge/cida",
            "hard",
            Some(&order),
            None,
            &[],
            None,
            None,
            CLASS,
            120,
        )
        .expect("slice");
    let mut attempt = ledger.commission_attempt(&slice.id, 121).expect("att").id;
    let mut replan = None;
    for _ in 0..3 {
        let res = ledger
            .record_outcome(
                &attempt,
                Outcome::Failed {
                    class: FailureClass::Build,
                    reason: "x".into(),
                },
                122,
            )
            .expect("failed");
        attempt = res.created[0].id.clone();
        replan = Some(res.created[0].clone());
    }
    let replan = replan.expect("replan");
    assert_eq!(replan.kind, ItemKind::Order);
    let review = review_in_order(&ledger, &replan.id, a);
    let got = refusal(ledger.record_outcome(&review, verdict("maker-a", b, false), 130));
    assert_eq!(got, Some("maker"));
}

/// Two ledgers never give the same id: what runs jobs would answer a second ledger's `att-0003`
/// with the first one's job. A ledger keeps its random part, and a given name stays as given.
#[test]
fn every_ledger_has_its_own_part_in_every_id() {
    let add = |dir: &Path, id: Option<&str>| {
        Ledger::open(dir)
            .add_order("o/r", "work", id, 100)
            .expect("order")
            .id
    };
    let (one, other) = (temp_dir("tag-one"), temp_dir("tag-other"));
    let (first, second) = (add(&one, None), add(&one, None));
    let elsewhere = add(&other, None);
    let parts: Vec<&str> = first.split('-').collect();
    assert_eq!((parts.len(), parts[0], parts[2]), (3, "ord", "0001"));
    assert!(parts[1].len() == 6 && parts[1].bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(second, format!("ord-{}-0002", parts[1]));
    assert_ne!(first, elsewhere);
    assert_eq!(add(&one, Some("ord-mine")), "ord-mine");
}

/// Who asked for an order is in it, and in the order that replans one of its slices.
#[test]
fn a_replan_order_is_asked_for_by_whoever_asked_for_the_order() {
    let dir = temp_dir("asked-by");
    let l = Ledger::open(&dir);
    let asker = "ada@git.example.org";
    assert!(l
        .add_order_asked_by("o/r", "work", None, Some("Ada"), 100)
        .is_err());
    let order = l
        .add_order_asked_by("o/r", "work", None, Some(asker), 100)
        .expect("order");
    let slice = l
        .add_slice(
            "o/r",
            "s",
            Some(&order.id),
            None,
            &[],
            None,
            None,
            CLASS,
            101,
        )
        .expect("slice");
    let mut attempt = l.commission_attempt(&slice.id, 102).expect("attempt");
    for at in [103, 104, 105] {
        let failed = Outcome::Failed {
            class: FailureClass::Build,
            reason: format!("broke at {at}"),
        };
        attempt = l
            .record_outcome(&attempt.id, failed, at)
            .expect("outcome")
            .created
            .remove(0);
    }
    let ItemDetails::Order(replan) = attempt.details else {
        panic!("not a replan order: {attempt:?}");
    };
    assert_eq!(replan.requested_by.as_deref(), Some(asker));
}

/// A person's verdict needs no maker. They are spelled out, and never the builder.
#[test]
fn a_person_judges_without_a_maker_and_never_their_own_work() {
    use cida::ledger::model::ReviewerKind;
    let land = |reviewer: &str, maker: &str| Outcome::Land {
        reviewer: reviewer.to_string(),
        reviewer_kind: ReviewerKind::Person,
        reviewer_maker: maker.to_string(),
        reviewed_base: "b0".to_string(),
        reviewed_tip: "c1".to_string(),
        reviewer_session: None,
    };
    let review_of = |label: &str, builder: Option<&str>| {
        let dir = temp_dir(label);
        let l = Ledger::open(&dir);
        let (order, _slice, attempt) = setup_attempt(&l, "b0");
        l.set_order_require_other_maker(&order, true, 102)
            .expect("critical");
        let passed = Outcome::Passed {
            commit_id: "c1".to_string(),
            commit_ref: String::new(),
            base_commit: None,
            builder: builder.map(str::to_string),
            builder_maker: None,
            builder_session: None,
            peak_kib: None,
        };
        let review = l
            .record_outcome(&attempt, passed, 103)
            .expect("passed")
            .created
            .remove(0);
        (l, review.id)
    };

    let (l, review) = review_of("person-own", Some("ada@git.example.org"));
    for refused in [
        land("ada@git.example.org", ""),
        land("Bob", ""),
        land("bob@git.example.org", "anthropic"),
    ] {
        assert!(
            l.record_outcome(&review, refused.clone(), 104).is_err(),
            "{refused:?}"
        );
    }
    let done = l
        .record_outcome(&review, land("bob@git.example.org", ""), 104)
        .expect("another person");
    assert_eq!(done.created[0].kind, ItemKind::Check);
    let ItemDetails::Review(judged) = l.get(&review).unwrap().unwrap().details else {
        panic!("not a review");
    };
    assert_eq!(judged.reviewer.as_deref(), Some("bob@git.example.org"));
    assert_eq!(judged.reviewer_maker, None);

    // Where nobody says who built, nobody can be told apart from the builder.
    let (l, review) = review_of("person-unknown", None);
    assert!(l
        .record_outcome(&review, land("bob@git.example.org", ""), 104)
        .is_err());
}

/// A lease taken without a process (`ledger lease` without --pid, `cida take`) ends with its time
/// and with nothing else: not with the command that took it, and not with a reboot.
#[test]
fn a_lease_without_a_process_lives_by_renewal_only() {
    let dir = temp_dir("lease-no-process");
    let proc_root = make_fake_proc(&dir, "boot-1", &[]);
    let ledger = Ledger::with_proc_root(dir.join("store"), &proc_root);
    let slice = ledger
        .add_slice(
            "corbet-forge/cida",
            "s",
            None,
            None,
            &[],
            None,
            None,
            CLASS,
            100,
        )
        .unwrap();
    ledger
        .acquire_lease(&slice.id, "worker", 0, 60, 100)
        .unwrap();

    fs::write(proc_root.join("sys/kernel/random/boot_id"), "boot-2\n").unwrap();
    assert!(ledger.reconcile(130).unwrap().is_empty());
    ledger.renew_lease(&slice.id, "worker", 60, 150).unwrap();
    assert!(ledger.reconcile(200).unwrap().is_empty());

    let report = ledger.reconcile(211).unwrap();
    assert_eq!(report.reclaimed_expired, vec![slice.id.clone()]);
}
