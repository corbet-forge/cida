//! Since when the factory has stood still: the one reading the owner's alert needs.

use crate::ledger::model::{
    HoldCause, ItemDetails, ItemKind, ItemState, Outcome, RefusalReason, WorkItem,
};
use crate::ledger::store::LedgerState;

/// The unix second since which work has been waiting with nothing moving, or 0 when nothing waits
/// or something runs under a live lease.
///
/// It is the later of the last end of a job (attempt, review, check or landing: it landed or
/// failed) and the oldest change of a waiting item, so work added to an idle factory starts its
/// own clock. A start is covered by the live lease. A landing that could not reach the target is
/// retried without end: that is not movement, and its retries wait since the first refusal.
pub fn waiting_since(state: &LedgerState, now: i64) -> i64 {
    let mut oldest: Option<i64> = None;
    let mut last_end = 0;
    for item in state.items.values() {
        if item.state == ItemState::Running && live_lease(item, now) {
            return 0;
        }
        let job = matches!(
            item.kind,
            ItemKind::Attempt | ItemKind::Review | ItemKind::Check | ItemKind::Landing
        );
        if job && item.state == ItemState::Terminal && !unreached(item) {
            last_end = last_end.max(item.updated_at);
        }
        if waits(item) {
            let since = first_refused(state, item).unwrap_or(item.updated_at);
            oldest = Some(oldest.map_or(since, |t| t.min(since)));
        }
    }
    oldest.map_or(0, |t| t.max(last_end))
}

/// A landing refused because the target could not be reached, or was not ready for it.
fn unreached(item: &WorkItem) -> bool {
    item.kind == ItemKind::Landing
        && matches!(
            item.outcome,
            Some(Outcome::Refused {
                reason: RefusalReason::Transport,
                ..
            })
        )
}

/// When the first of the unreached landings before this one ended, if it retries one.
fn first_refused(state: &LedgerState, item: &WorkItem) -> Option<i64> {
    let mut first = None;
    let mut at = item;
    while let Some(parent) = at.parent_id.as_ref().and_then(|id| state.items.get(id)) {
        if !unreached(parent) {
            break;
        }
        first = Some(parent.updated_at);
        at = parent;
    }
    first
}

fn live_lease(item: &WorkItem, now: i64) -> bool {
    item.lease.as_ref().is_some_and(|l| l.expires_at > now)
}

/// Whether the item could only move by being started or by a person. Called for a `Running` item
/// only once its lease is known to have run out.
fn waits(item: &WorkItem) -> bool {
    match item.state {
        ItemState::Ready => match &item.details {
            // An order whose slices exist only holds them together.
            ItemDetails::Order(order) => order.commissioned_slices.is_empty(),
            _ => true,
        },
        ItemState::Running => true,
        // The engine's own holds wait for a person. A hold a person put is their decision, and a
        // hold taken over from a slice or an order is counted there.
        ItemState::Held => item.hold.as_ref().is_some_and(|hold| match hold.cause {
            HoldCause::Manual => hold.owner.as_deref().is_some_and(|o| o.starts_with("cida")),
            HoldCause::Slice | HoldCause::Order => false,
            HoldCause::RepairBound | HoldCause::AbandonedPrerequisite | HoldCause::Unclassified => {
                true
            }
        }),
        ItemState::Waiting | ItemState::Terminal => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::model::{FailureClass, SliceClass, WorkKind, Zone};
    use crate::ledger::Ledger;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    fn ledger() -> Ledger {
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("cida-stall-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        Ledger::open(dir)
    }

    fn since(l: &Ledger, now: i64) -> i64 {
        waiting_since(&l.snapshot().expect("snapshot"), now)
    }

    fn slice(l: &Ledger, order: Option<&str>, now: i64) -> WorkItem {
        let class = SliceClass {
            zone: Zone::Public,
            work_kind: WorkKind::AgenticCoding,
        };
        l.add_slice("o/r", "s", order, None, &[], None, None, class, now)
            .expect("slice")
    }

    #[test]
    fn an_unplanned_order_waits_and_a_planned_one_only_holds_its_slices() {
        let l = ledger();
        assert_eq!(since(&l, 50), 0);
        let order = l.add_order("o/r", "work", None, 100).expect("order");
        assert_eq!(since(&l, 200), 100);
        // Its slice is what waits now, from the time the slice was added.
        slice(&l, Some(&order.id), 150);
        assert_eq!(since(&l, 200), 150);
    }

    #[test]
    fn a_live_lease_is_movement_and_a_lapsed_one_is_not() {
        let l = ledger();
        let s = slice(&l, None, 100);
        let attempt = l.commission_attempt(&s.id, 110).expect("attempt");
        l.acquire_lease(&attempt.id, "worker", 1, 60, 200)
            .expect("lease");
        assert_eq!(since(&l, 230), 0);
        assert_eq!(since(&l, 261), 200);
    }

    #[test]
    fn the_end_of_a_job_starts_the_clock_again() {
        let l = ledger();
        slice(&l, None, 100);
        let other = slice(&l, None, 100);
        let attempt = l.commission_attempt(&other.id, 110).expect("attempt");
        l.acquire_lease(&attempt.id, "worker", 1, 60, 500)
            .expect("lease");
        let failed = Outcome::Failed {
            class: FailureClass::Build,
            reason: "it broke".to_string(),
        };
        l.record_outcome(&attempt.id, failed, 900).expect("outcome");
        assert_eq!(since(&l, 1000), 900);
    }

    #[test]
    fn a_landing_that_cannot_reach_its_target_has_waited_since_its_first_refusal() {
        let l = ledger();
        let s = slice(&l, None, 100);
        let attempt = l.commission_attempt(&s.id, 110).expect("attempt");
        let next = |id: &str, outcome: Outcome, now: i64| {
            l.record_outcome(id, outcome, now).expect("outcome").created[0]
                .id
                .clone()
        };
        let review = next(
            &attempt.id,
            Outcome::Passed {
                commit_id: "c1".to_string(),
                commit_ref: String::new(),
                base_commit: Some("b0".to_string()),
                builder: Some("b".to_string()),
                builder_maker: Some("a".to_string()),
                builder_session: None,
                peak_kib: None,
            },
            120,
        );
        let check = next(
            &review,
            Outcome::Land {
                reviewer_session: None,
                reviewer: "r".to_string(),
                reviewer_kind: Default::default(),
                reviewer_maker: "other".to_string(),
                reviewed_base: "b0".to_string(),
                reviewed_tip: "c1".to_string(),
            },
            130,
        );
        let mut landing = next(&check, Outcome::Green, 140);
        for at in [200, 300, 400] {
            let refused = Outcome::Refused {
                reason: RefusalReason::Transport,
                log: "main is red".to_string(),
            };
            landing = next(&landing, refused, at);
        }
        assert_eq!(since(&l, 500), 200);
    }

    #[test]
    fn a_persons_hold_is_not_waiting_and_the_engines_own_hold_is() {
        let l = ledger();
        let s = slice(&l, None, 100);
        l.hold(&s.id, "parked", None, None, 120).expect("hold");
        assert_eq!(since(&l, 200), 0);
        l.unhold(&s.id, 130).expect("unhold");
        assert_eq!(since(&l, 200), 130);
        l.hold(&s.id, "check could not run", Some("cida-run"), None, 140)
            .expect("hold");
        assert_eq!(since(&l, 200), 140);
    }
}
