//! A slice and its chain: the attempt, review, check, landing and replan items worked for it.

use crate::ledger::model::{ItemDetails, ItemState, WorkItem};
use crate::ledger::restored_non_held_state;
use crate::ledger::store::LedgerState;
use std::collections::BTreeMap;

/// The unfinished item a slice is waiting on, if any.
pub fn open_work<'a>(state: &'a LedgerState, slice: &WorkItem) -> Option<&'a WorkItem> {
    let ItemDetails::Slice(details) = &slice.details else {
        return None;
    };
    state
        .items
        .get(details.active_work_id.as_deref()?)
        .filter(|work| work.state != ItemState::Terminal)
}

/// Put `item` into the working state and remember that it has to be written.
pub fn store(state: &mut LedgerState, upserts: &mut BTreeMap<String, WorkItem>, item: WorkItem) {
    state.items.insert(item.id.clone(), item.clone());
    upserts.insert(item.id.clone(), item);
}

/// Let go of a chain that ended without a successor (its item was abandoned), so that the slice
/// can be started again. Returns whether `slice_id` was waiting on such an item.
pub fn release_ended_work(
    state: &mut LedgerState,
    upserts: &mut BTreeMap<String, WorkItem>,
    slice_id: &str,
    now: i64,
) -> bool {
    let Some(mut slice) = state.items.get(slice_id).cloned() else {
        return false;
    };
    if slice.state == ItemState::Terminal || open_work(state, &slice).is_some() {
        return false;
    }
    let ItemDetails::Slice(details) = &mut slice.details else {
        return false;
    };
    if details.active_work_id.take().is_none() {
        return false;
    }
    if slice.state != ItemState::Held {
        slice.state = restored_non_held_state(state, &slice);
    }
    slice.updated_at = now;
    store(state, upserts, slice);
    true
}
