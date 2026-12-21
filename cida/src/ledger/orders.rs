//! Replacing a slice by others, and orders that are finished.

use crate::ledger::chain::{self, store};
use crate::ledger::model::{
    ItemDetails, ItemKind, ItemState, LedgerError, Outcome, WorkItem, Zone,
};
use crate::ledger::store::LedgerState;
use crate::ledger::{compute_order_blockers, graph, restored_non_held_state};
use std::collections::{BTreeMap, BTreeSet};

/// The slice a replan order is about.
pub fn replan_target(item: &WorkItem) -> Option<&str> {
    match &item.details {
        ItemDetails::Order(od) => od.replan_of.as_deref(),
        _ => None,
    }
}

/// The parts of a slice may not be computed by a wider circle than the slice itself.
pub fn never_wider(state: &LedgerState, slice_id: &str, zone: Zone) -> Result<(), LedgerError> {
    match state.items.get(slice_id).map(|s| &s.details) {
        Some(ItemDetails::Slice(sd)) if sd.zone.is_some_and(|own| zone < own) => {
            Err(LedgerError::InvalidInput(format!(
                "zone {} would widen who may compute what {slice_id} holds",
                zone.as_str()
            )))
        }
        _ => Ok(()),
    }
}

/// The slices that make up an order: superseded ones replaced by their replacements, and those
/// of the replan orders below it included.
pub fn slices_of(state: &LedgerState, order: &WorkItem) -> BTreeSet<String> {
    let mut orders: BTreeSet<&str> = BTreeSet::from([order.id.as_str()]);
    loop {
        let below: Vec<&str> = state
            .items
            .values()
            .filter(|it| replan_target(it).is_some() && !orders.contains(it.id.as_str()))
            .filter(|it| it.order_id.as_deref().is_some_and(|o| orders.contains(o)))
            .map(|it| it.id.as_str())
            .collect();
        if below.is_empty() {
            break;
        }
        orders.extend(below);
    }

    let mut to_check: Vec<String> = Vec::new();
    for id in &orders {
        let listed = if *id == order.id {
            Some(order)
        } else {
            state.items.get(*id)
        };
        if let Some(ItemDetails::Order(od)) = listed.map(|o| &o.details) {
            to_check.extend(od.commissioned_slices.iter().cloned());
        }
    }
    to_check.extend(
        state
            .items
            .values()
            .filter(|it| it.kind == ItemKind::Slice)
            .filter(|it| it.order_id.as_deref().is_some_and(|o| orders.contains(o)))
            .map(|it| it.id.clone()),
    );
    graph::resolve(state, &to_check).into_iter().collect()
}

/// `by` takes over from the slice `old`: refuse what cannot, count the replacements for the old
/// slice's order, give those not yet started the old prerequisites, and finish the replan
/// orders that asked for this.
pub fn take_over(
    state: &mut LedgerState,
    upserts: &mut BTreeMap<String, WorkItem>,
    old: &WorkItem,
    by: &[String],
    now: i64,
) -> Result<(), LedgerError> {
    for id in by {
        let replacement = state
            .items
            .get(id)
            .ok_or_else(|| LedgerError::NotFound(format!("replacement slice {id}")))?;
        if replacement.kind != ItemKind::Slice || *id == old.id {
            return Err(LedgerError::InvalidInput(format!(
                "{id} cannot replace {}: another slice is needed",
                old.id
            )));
        }
        if let Some(label) = chain::dropped(replacement) {
            return Err(LedgerError::InvalidTransition(format!(
                "replacement slice {id} is {label}"
            )));
        }
        if let ItemDetails::Slice(sd) = &replacement.details {
            if let Some(zone) = sd.zone {
                never_wider(state, &old.id, zone)?;
            }
        }
    }

    // What the old slice had to wait for, its replacements have to wait for too. An abandoned
    // prerequisite is left behind: replacing the slice is the way out of it.
    let inherited: Vec<String> = graph::resolve(state, &old.prerequisites)
        .into_iter()
        .filter(|p| !by.contains(p))
        .filter(|p| {
            !matches!(
                state.items.get(p).and_then(|i| i.outcome.as_ref()),
                Some(Outcome::Abandoned { .. })
            )
        })
        .collect();

    for id in by {
        let Some(mut slice) = state.items.get(id).cloned() else {
            continue;
        };
        let before = slice.clone();
        if let (None, Some(order_id)) = (&slice.order_id, &old.order_id) {
            slice.order_id = Some(order_id.clone());
            if let Some(mut order) = state.items.get(order_id).cloned() {
                if let ItemDetails::Order(od) = &mut order.details {
                    od.commissioned_slices.push(id.clone());
                }
                order.updated_at = now;
                store(state, upserts, order);
            }
        }
        let untouched = matches!(&slice.details, ItemDetails::Slice(sd) if sd.latest_commit.is_none())
            && !matches!(slice.state, ItemState::Running | ItemState::Terminal)
            && chain::open_work(state, &slice).is_none();
        if untouched {
            for p in &inherited {
                if !slice.prerequisites.contains(p) {
                    slice.prerequisites.push(p.clone());
                }
            }
            if slice.state != ItemState::Held {
                slice.state = restored_non_held_state(state, &slice);
            }
        }
        if slice != before {
            slice.updated_at = now;
            store(state, upserts, slice);
        }
    }

    // A replan order that is running right now ends with its own outcome.
    let asked: Vec<WorkItem> = state
        .items
        .values()
        .filter(|it| replan_target(it) == Some(old.id.as_str()))
        .filter(|it| !matches!(it.state, ItemState::Running | ItemState::Terminal))
        .cloned()
        .collect();
    for order in asked {
        finish(state, upserts, order, now);
    }
    Ok(())
}

fn finish(
    state: &mut LedgerState,
    upserts: &mut BTreeMap<String, WorkItem>,
    mut order: WorkItem,
    now: i64,
) {
    order.state = ItemState::Terminal;
    order.lease = None;
    order.hold = None;
    order.outcome = Some(Outcome::Done);
    order.updated_at = now;
    store(state, upserts, order);
}

/// Finish every order whose plan is complete and whose slices have all landed. One that a
/// planner is working on, or that is held, stays.
pub fn close_finished(state: &mut LedgerState, upserts: &mut BTreeMap<String, WorkItem>, now: i64) {
    let finished: Vec<WorkItem> = state
        .items
        .values()
        .filter(|it| matches!(it.state, ItemState::Ready | ItemState::Waiting))
        .filter(|it| matches!(&it.details, ItemDetails::Order(od) if od.plan_empty))
        .filter(|order| {
            let slices = slices_of(state, order);
            !slices.is_empty()
                && slices.iter().all(|s| {
                    matches!(
                        state.items.get(s).and_then(|i| i.outcome.as_ref()),
                        Some(Outcome::Landed { .. })
                    )
                })
                && compute_order_blockers(state, order)
                    .unlanded_slices
                    .is_empty()
        })
        .cloned()
        .collect();
    for order in finished {
        finish(state, upserts, order, now);
    }
}
