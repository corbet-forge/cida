//! What keeps a repair path from running for ever: one bound per slice over all of them. The
//! waits between retries are the dispatcher's.

use crate::ledger::chain::store;
use crate::ledger::model::{HoldCause, HoldRecord, ItemDetails, ItemState, WorkItem};
use crate::ledger::rules::SuccessorAction;
use crate::ledger::store::LedgerState;
use std::collections::BTreeMap;

/// Repair rounds a slice gets before it is held for a person.
pub const DEFAULT_REPAIR_BOUND: u32 = 6;

/// A slice that was held because its repair rounds are used up. Whoever records the outcome
/// raises it as an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundReached {
    pub slice_id: String,
    pub repo: String,
    pub rounds: u32,
    pub reason: String,
}

/// Something a person should hear about once. Whoever records the outcome raises it as an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub event: &'static str,
    pub slice_id: String,
    pub repo: String,
    pub reason: String,
}

impl SuccessorAction {
    /// Whether this goes back over ground already covered (a retry or a repair). A landing that
    /// could not reach its target is not counted: it costs no model, so it is retried, with
    /// growing waits, for as long as it takes.
    pub const fn is_repair_round(self) -> bool {
        matches!(
            self,
            SuccessorAction::RetrySameAttempt
                | SuccessorAction::RetryAttemptIncrementStreak
                | SuccessorAction::EscalateStrongerAttempt
                | SuccessorAction::RepairAttemptWithReview
                | SuccessorAction::RetryReview
                | SuccessorAction::RepairAttemptWithLog
                | SuccessorAction::WatchQueuedLanding
                | SuccessorAction::SeedEmptyRepoAttempt
                | SuccessorAction::ReviewReplayed
        )
    }
}

/// Count one more round on a slice, or hold the slice if it has had all of its rounds. What
/// would have run next stays in the chain, held with it.
pub fn count_round(
    state: &mut LedgerState,
    upserts: &mut BTreeMap<String, WorkItem>,
    bound: u32,
    slice_id: &str,
    last: &str,
    now: i64,
) -> Option<BoundReached> {
    let mut slice = state.items.get(slice_id)?.clone();
    if slice.state == ItemState::Terminal {
        return None;
    }
    let ItemDetails::Slice(details) = &mut slice.details else {
        return None;
    };
    let mut reached = None;
    if details.repair_rounds < bound {
        details.repair_rounds += 1;
    } else if slice.hold.is_none() {
        let rounds = details.repair_rounds;
        let reason = format!("repair bound reached: {rounds} rounds, then {last}");
        slice.hold = Some(HoldRecord {
            reason: reason.clone(),
            owner: Some("cida".to_string()),
            detail: Some("unhold to grant another set of rounds".to_string()),
            since: now,
            cause: HoldCause::RepairBound,
        });
        if slice.state != ItemState::Running {
            slice.state = ItemState::Held;
        }
        reached = Some(BoundReached {
            slice_id: slice.id.clone(),
            repo: slice.repo.clone(),
            rounds,
            reason,
        });
    }
    slice.updated_at = now;
    store(state, upserts, slice);
    reached
}
