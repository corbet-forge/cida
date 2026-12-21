//! A slice and its chain: the attempt, review, check, landing and replan items worked for it.

use crate::ledger::model::{ItemDetails, ItemState, WorkItem};
use crate::ledger::store::LedgerState;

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
