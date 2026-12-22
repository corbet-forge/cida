//! A slice and its chain: the attempt, review, check, landing and replan items worked for it.

use crate::ledger::model::{
    HoldCause, HoldRecord, ItemDetails, ItemKind, ItemState, Outcome, SliceDetails, WorkItem,
};
use crate::ledger::orders::{is_below, replan_target};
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

/// Whether two sets of paths touch: the same file, or one inside a directory of the other.
pub fn paths_overlap(a: &[String], b: &[String]) -> bool {
    let within = |path: &str, dir: &str| {
        dir.is_empty()
            || path
                .strip_prefix(dir)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    };
    a.iter()
        .any(|x| b.iter().any(|y| within(x, y) || within(y, x)))
}

/// The slice of the same repository that is being worked on paths this one names, if there is
/// one. This one is started from the main that holds that one. A slice whose work is held, or
/// waits to be split into smaller ones, is not being worked: it keeps nobody waiting. A repair of
/// a red main waits for nobody, because the others cannot land before it.
pub fn path_holder<'a>(state: &'a LedgerState, slice: &WorkItem) -> Option<&'a WorkItem> {
    let ItemDetails::Slice(mine) = &slice.details else {
        return None;
    };
    if mine.repairs.is_some() {
        return None;
    }
    state.items.values().find(|other| {
        other.id != slice.id
            && other.repo == slice.repo
            && other.state != ItemState::Terminal
            && matches!(&other.details, ItemDetails::Slice(sd)
            if paths_overlap(&mine.paths, &sd.paths) && worked_on(state, sd).is_some())
    })
}

/// The job a slice is being worked on with: none while it waits for a planner (its active work is
/// an order), for a person or on a hold.
pub fn worked_on<'a>(state: &'a LedgerState, slice: &SliceDetails) -> Option<&'a WorkItem> {
    slice
        .active_work_id
        .as_ref()
        .and_then(|id| state.items.get(id))
        .filter(|work| {
            work.kind != ItemKind::Order
                && !matches!(work.state, ItemState::Held | ItemState::Terminal)
        })
}

/// The slice a chain item (attempt, review, check, landing, replan order) works for.
pub fn owning_slice<'a>(state: &'a LedgerState, item: &WorkItem) -> Option<&'a WorkItem> {
    if item.kind == ItemKind::Slice {
        return None;
    }
    state.items.get(item.slice_id.as_deref()?)
}

/// "abandoned" or "superseded" for a slice whose chain must not go on. A landed slice has none.
pub fn dropped(slice: &WorkItem) -> Option<&'static str> {
    slice
        .outcome
        .as_ref()
        .filter(|o| matches!(o, Outcome::Abandoned { .. } | Outcome::Superseded { .. }))
        .map(Outcome::label)
}

/// Whether a slice fails to say who may compute it, or what kind of work it is.
pub fn unclassified(slice: &WorkItem) -> bool {
    matches!(&slice.details, ItemDetails::Slice(sd) if sd.zone.is_none() || sd.work_kind.is_none())
}

/// Hold the open slices that are unclassified: they are never started, least of all as public.
pub fn hold_unclassified(
    state: &mut LedgerState,
    upserts: &mut BTreeMap<String, WorkItem>,
    now: i64,
) {
    let found: Vec<WorkItem> = state
        .items
        .values()
        .filter(|it| it.state != ItemState::Terminal && it.hold.is_none() && unclassified(it))
        .cloned()
        .collect();
    for mut slice in found {
        let hold = HoldRecord {
            reason: "slice has no zone or kind of work".to_string(),
            owner: Some("cida".to_string()),
            detail: Some(
                "add it again with --zone and --work-kind, then supersede this one".to_string(),
            ),
            since: now,
            cause: HoldCause::Unclassified,
        };
        slice.state = ItemState::Held;
        slice.hold = Some(hold.clone());
        slice.updated_at = now;
        let id = slice.id.clone();
        store(state, upserts, slice);
        hold_chain(state, upserts, &id, &hold, now);
    }
}

/// Whether `item` is `id` or works for it: a job of that slice or one that replans it, or anything
/// below that order.
pub fn is_under(state: &LedgerState, item: &WorkItem, id: &str) -> bool {
    item.id == id
        || item.slice_id.as_deref() == Some(id)
        || replan_target(item) == Some(id)
        || is_below(state, item, id)
        || owning_slice(state, item).is_some_and(|s| s.id == id || is_below(state, s, id))
}

/// The item that was given up, and is not yet written as ended, which `item` works for.
pub fn abandoning<'a>(state: &'a LedgerState, item: &WorkItem) -> Option<&'a WorkItem> {
    state.items.values().find(|given_up| {
        given_up.abandoning.is_some()
            && given_up.state != ItemState::Terminal
            && is_under(state, item, &given_up.id)
    })
}

/// Why a ready item may not be started: it was given up, or its slice is held or finished.
pub fn blocked_by_slice(state: &LedgerState, item: &WorkItem) -> Option<String> {
    if let Some(given_up) = abandoning(state, item) {
        return Some(format!("{} is being given up", given_up.id));
    }
    let slice = owning_slice(state, item)?;
    if let Some(outcome) = &slice.outcome {
        return Some(format!("slice {} is {}", slice.id, outcome.label()));
    }
    if unclassified(slice) {
        return Some(format!("slice {} has no zone or kind of work", slice.id));
    }
    slice
        .hold
        .as_ref()
        .map(|h| format!("slice {} is held: {}", slice.id, h.reason))
}

/// The hold a chain item takes over from its held slice.
pub fn taken_over(hold: &HoldRecord) -> HoldRecord {
    HoldRecord {
        cause: HoldCause::Slice,
        ..hold.clone()
    }
}

pub fn abandon(item: &mut WorkItem, reason: String, by: &str, now: i64) {
    item.state = ItemState::Terminal;
    item.lease = None;
    item.hold = None;
    item.abandoning = None;
    item.outcome = Some(Outcome::Abandoned {
        reason,
        by: by.to_string(),
    });
    item.updated_at = now;
}

/// Give an item that stops running without an outcome its state: dropped with its slice, held
/// with its slice or by its own pending hold, or else runnable again.
pub fn settle(state: &LedgerState, item: &mut WorkItem, now: i64) {
    item.lease = None;
    item.updated_at = now;
    if let Some(slice) = owning_slice(state, item) {
        if let Some(label) = dropped(slice) {
            abandon(item, format!("slice {} is {label}", slice.id), "cida", now);
            return;
        }
        if let (None, Some(hold)) = (&item.hold, &slice.hold) {
            item.hold = Some(taken_over(hold));
        }
    }
    item.state = if item.hold.is_some() {
        ItemState::Held
    } else {
        restored_non_held_state(state, item)
    };
}

fn idle_chain(state: &LedgerState, slice_id: &str) -> Vec<WorkItem> {
    state
        .items
        .values()
        .filter(|it| it.kind != ItemKind::Slice && it.slice_id.as_deref() == Some(slice_id))
        .filter(|it| !matches!(it.state, ItemState::Terminal | ItemState::Running))
        .cloned()
        .collect()
}

/// Abandon whatever of a dropped slice's chain is not running. A running job finishes; what
/// would follow it is abandoned when its outcome is recorded.
pub fn drop_chain(
    state: &mut LedgerState,
    upserts: &mut BTreeMap<String, WorkItem>,
    slice_id: &str,
    now: i64,
) {
    let Some(label) = state.items.get(slice_id).and_then(dropped) else {
        return;
    };
    for mut item in idle_chain(state, slice_id) {
        abandon(
            &mut item,
            format!("slice {slice_id} is {label}"),
            "cida",
            now,
        );
        store(state, upserts, item);
    }
}

/// Hold whatever of a slice's chain is not running and not held in its own right.
pub fn hold_chain(
    state: &mut LedgerState,
    upserts: &mut BTreeMap<String, WorkItem>,
    slice_id: &str,
    hold: &HoldRecord,
    now: i64,
) {
    for mut item in idle_chain(state, slice_id) {
        if item.hold.is_none() {
            item.state = ItemState::Held;
            item.hold = Some(taken_over(hold));
            item.updated_at = now;
            store(state, upserts, item);
        }
    }
}

/// Lift what [`hold_chain`] put on the items of a slice.
pub fn unhold_chain(
    state: &mut LedgerState,
    upserts: &mut BTreeMap<String, WorkItem>,
    slice_id: &str,
    now: i64,
) {
    for mut item in idle_chain(state, slice_id) {
        if item
            .hold
            .as_ref()
            .is_some_and(|h| h.cause != HoldCause::Manual)
        {
            item.hold = None;
            item.state = restored_non_held_state(state, &item);
            item.updated_at = now;
            store(state, upserts, item);
        }
    }
}
