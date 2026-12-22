//! The prerequisite graph between slices: no dependent may wait for something that cannot come.

use crate::ledger::chain::{self, store};
use crate::ledger::model::{
    HoldCause, HoldRecord, ItemDetails, ItemState, LedgerError, Outcome, WorkItem,
};
use crate::ledger::restored_non_held_state;
use crate::ledger::store::LedgerState;
use std::collections::{BTreeMap, HashSet};

/// Replace every superseded prerequisite by what replaced it, however often that happened.
pub fn resolve(state: &LedgerState, prerequisites: &[String]) -> Vec<String> {
    let mut resolved = Vec::new();
    let mut seen = HashSet::new();
    let mut pending: Vec<&String> = prerequisites.iter().rev().collect();
    while let Some(id) = pending.pop() {
        if !seen.insert(id) {
            continue;
        }
        match state.items.get(id).and_then(|i| i.outcome.as_ref()) {
            Some(Outcome::Superseded { by }) if !by.is_empty() => pending.extend(by.iter().rev()),
            _ => resolved.push(id.clone()),
        }
    }
    resolved
}

/// The commits a new attempt's base must contain: what the slice's prerequisites in the same
/// repository landed as.
pub fn required_commits(state: &LedgerState, slice_id: &str) -> Vec<String> {
    let Some(slice) = state.items.get(slice_id) else {
        return Vec::new();
    };
    resolve(state, &slice.prerequisites)
        .iter()
        .filter_map(|id| state.items.get(id))
        .filter(|p| p.repo == slice.repo)
        .filter_map(|p| match &p.outcome {
            Some(Outcome::Landed { commit_id }) => Some(commit_id.clone()),
            _ => None,
        })
        .collect()
}

/// Fill in what a new successor takes from its slice: an attempt what its base must contain, a
/// review whose builder named no base the slice's, as the start of the reviewed range.
pub fn complete_successor(state: &LedgerState, succ: &mut WorkItem) {
    let Some(slice_id) = succ.slice_id.clone() else {
        return;
    };
    let parent = succ.parent_id.as_deref().and_then(|id| state.items.get(id));
    match &mut succ.details {
        ItemDetails::Attempt(a) => a.required_commits = required_commits(state, &slice_id),
        // A replan order is asked for by whoever asked for its order.
        ItemDetails::Order(o) => {
            let order = succ.order_id.as_ref().and_then(|id| state.items.get(id));
            if let Some(ItemDetails::Order(asked)) = order.map(|p| &p.details) {
                o.requested_by.clone_from(&asked.requested_by);
            }
        }
        ItemDetails::Review(r)
            if matches!(parent.map(|p| &p.details), Some(ItemDetails::Landing(_))) =>
        {
            let reviewed = match parent.map(|p| &p.details) {
                Some(ItemDetails::Landing(l)) => l.review_id.as_deref(),
                _ => None,
            };
            if let Some(ItemDetails::Review(old)) = reviewed
                .and_then(|id| state.items.get(id))
                .map(|i| &i.details)
            {
                r.builder_maker = old.builder_maker.clone();
                r.builder_session = old.builder_session.clone();
            }
        }
        ItemDetails::Review(r) if r.base_commit == "EMPTY" => {
            if let Some(ItemDetails::Slice(sd)) = state.items.get(&slice_id).map(|s| &s.details) {
                if let Some(base) = &sd.base_commit {
                    r.base_commit = base.clone();
                }
            }
        }
        _ => {}
    }
}

fn abandoned<'a>(state: &LedgerState, prerequisites: &'a [String]) -> Option<&'a String> {
    prerequisites.iter().find(|id| {
        state
            .items
            .get(*id)
            .and_then(|i| i.outcome.as_ref())
            .is_some_and(Outcome::is_abandoned)
    })
}

/// The hold of a dependent whose prerequisite was abandoned, if one of them was.
pub fn hold_for_abandoned(
    state: &LedgerState,
    prerequisites: &[String],
    now: i64,
) -> Option<HoldRecord> {
    abandoned(state, prerequisites).map(|id| HoldRecord {
        reason: format!("prerequisite {id} was abandoned"),
        owner: Some("cida".to_string()),
        detail: Some("supersede or abandon this slice".to_string()),
        since: now,
        cause: HoldCause::AbandonedPrerequisite,
    })
}

/// Bring every open dependent in line with what became of its prerequisites: superseded ones are
/// replaced, an abandoned one holds it (with an event for whoever reads the status), and it is
/// released once nothing is missing. Returns the ids that are newly held.
pub fn settle_dependents(
    state: &mut LedgerState,
    upserts: &mut BTreeMap<String, WorkItem>,
    now: i64,
) -> Vec<String> {
    let dependents: Vec<WorkItem> = state
        .items
        .values()
        .filter(|it| it.state != ItemState::Terminal && !it.prerequisites.is_empty())
        .cloned()
        .collect();
    let mut held = Vec::new();
    for mut item in dependents {
        let before = item.clone();
        item.prerequisites = resolve(state, &item.prerequisites);
        let wanted = hold_for_abandoned(state, &item.prerequisites, now);
        let was = item.hold.as_ref().map(|h| h.cause);
        match (wanted, was) {
            (Some(hold), None) => {
                if item.state != ItemState::Running {
                    item.state = ItemState::Held;
                }
                item.hold = Some(hold.clone());
                held.push(item.id.clone());
                chain::hold_chain(state, upserts, &item.id, &hold, now);
            }
            (None, Some(HoldCause::AbandonedPrerequisite)) => {
                item.hold = None;
                if item.state == ItemState::Held {
                    item.state = restored_non_held_state(state, &item);
                }
                chain::unhold_chain(state, upserts, &item.id, now);
            }
            _ => {
                let waiting = matches!(item.state, ItemState::Waiting | ItemState::Ready);
                if waiting && item.prerequisites != before.prerequisites {
                    item.state = restored_non_held_state(state, &item);
                }
            }
        }
        if item != before {
            item.updated_at = now;
            store(state, upserts, item);
        }
    }
    held
}

/// Refuse a graph in which something waits for itself.
pub fn no_cycle(state: &LedgerState) -> Result<(), LedgerError> {
    // Ids leave `open` for `clear` once everything they wait for has been followed.
    let mut clear: HashSet<&str> = HashSet::new();
    for start in state.items.keys() {
        let mut open: HashSet<&str> = HashSet::new();
        let mut path: Vec<(&str, usize)> = vec![(start.as_str(), 0)];
        while let Some((id, next)) = path.pop() {
            if clear.contains(id) {
                continue;
            }
            open.insert(id);
            let prerequisite = state.items.get(id).and_then(|i| i.prerequisites.get(next));
            match prerequisite {
                Some(p) => {
                    if open.contains(p.as_str()) {
                        return Err(LedgerError::CycleDetected(format!(
                            "{id} would wait on {p}, which waits on {id}"
                        )));
                    }
                    path.push((id, next + 1));
                    path.push((p.as_str(), 0));
                }
                None => {
                    open.remove(id);
                    clear.insert(id);
                }
            }
        }
    }
    Ok(())
}
