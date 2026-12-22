//! Replacing a slice by others, and orders that are finished.

use crate::ledger::chain::{self, store};
use crate::ledger::model::{
    HoldCause, HoldRecord, ItemDetails, ItemKind, ItemState, LedgerError, Outcome, WorkItem, Zone,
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

/// Whether `item` belongs to the order `id`, directly or through the replan orders below it.
pub(super) fn is_below(state: &LedgerState, item: &WorkItem, id: &str) -> bool {
    let mut next = item.order_id.as_deref();
    for _ in 0..state.items.len() {
        match next {
            Some(o) if o == id => return true,
            // An order that came from nowhere names itself.
            Some(o) => {
                next = state.items.get(o).and_then(|i| i.order_id.as_deref());
                if next == Some(o) {
                    break;
                }
            }
            None => break,
        }
    }
    false
}

/// The hold of an order the owner stopped, also one that applies from the end of its planning run.
/// An order held only because what it replans is held does not count.
fn stop_of(order: &WorkItem) -> Option<&HoldRecord> {
    order.hold.as_ref().filter(|h| {
        order.kind == ItemKind::Order
            && order.state != ItemState::Terminal
            && h.cause == HoldCause::Manual
    })
}

/// The held order that keeps `item` stopped.
pub fn stopping_order<'a>(state: &'a LedgerState, item: &WorkItem) -> Option<&'a WorkItem> {
    let slice = chain::owning_slice(state, item);
    state
        .items
        .values()
        .filter(|order| stop_of(order).is_some() && order.id != item.id)
        .find(|order| {
            is_below(state, item, &order.id) || slice.is_some_and(|s| is_below(state, s, &order.id))
        })
}

/// The abandoned order `order` belongs to, if it belongs to one.
pub fn abandoned_above<'a>(state: &'a LedgerState, order: &WorkItem) -> Option<&'a WorkItem> {
    state.items.values().find(|above| {
        above.kind == ItemKind::Order
            && matches!(above.outcome, Some(Outcome::Abandoned { .. }))
            && is_below(state, order, &above.id)
    })
}

/// Bring the slices and replan orders in line with the holds on their orders: what an order the
/// owner held has under it stops, and what no held order covers any more is let go again. Items
/// held for a reason of their own keep that reason.
pub fn enforce_holds(state: &mut LedgerState, upserts: &mut BTreeMap<String, WorkItem>, now: i64) {
    let open: Vec<String> = state
        .items
        .values()
        .filter(|it| matches!(it.kind, ItemKind::Slice | ItemKind::Order))
        .filter(|it| it.state != ItemState::Terminal)
        .map(|it| it.id.clone())
        .collect();
    for id in open {
        let Some(mut item) = state.items.get(&id).cloned() else {
            continue;
        };
        let stop = stopping_order(state, &item).and_then(|order| {
            stop_of(order).map(|hold| HoldRecord {
                reason: format!("order {} is held: {}", order.id, hold.reason),
                owner: hold.owner.clone(),
                detail: Some(format!("unhold {}", order.id)),
                since: now,
                cause: HoldCause::Order,
            })
        });
        let is_slice = item.kind == ItemKind::Slice;
        match (stop, item.hold.as_ref().map(|h| h.cause)) {
            (Some(hold), None) => {
                if item.state != ItemState::Running {
                    item.state = ItemState::Held;
                }
                item.hold = Some(hold.clone());
                item.updated_at = now;
                store(state, upserts, item);
                if is_slice {
                    chain::hold_chain(state, upserts, &id, &hold, now);
                }
            }
            (None, Some(HoldCause::Order)) => {
                item.hold = None;
                if item.state == ItemState::Held {
                    item.state = restored_non_held_state(state, &item);
                }
                item.updated_at = now;
                store(state, upserts, item);
                if is_slice {
                    chain::unhold_chain(state, upserts, &id, now);
                }
            }
            _ => {}
        }
    }
}

/// Abandoning an order drops the slices and replan orders under it. What runs is let finish, and
/// what would follow it is dropped with its slice.
pub fn abandon_below(
    state: &mut LedgerState,
    upserts: &mut BTreeMap<String, WorkItem>,
    order: &WorkItem,
    reason: &str,
    by: &str,
    now: i64,
) {
    // A replan order whose slice has been taken over has done its work: the parts stay.
    let done = replan_target(order)
        .and_then(|id| state.items.get(id))
        .is_some_and(|t| matches!(t.outcome, Some(Outcome::Superseded { .. })));
    if done {
        return;
    }
    let under: Vec<String> = state
        .items
        .values()
        .filter(|it| matches!(it.kind, ItemKind::Slice | ItemKind::Order))
        .filter(|it| it.state != ItemState::Terminal && it.id != order.id)
        .filter(|it| is_below(state, it, &order.id))
        .map(|it| it.id.clone())
        .collect();
    let why = format!("order {} abandoned: {reason}", order.id);
    for id in under {
        let Some(mut item) = state.items.get(&id).cloned() else {
            continue;
        };
        // A running planner finishes; what it adds now is refused.
        if item.kind == ItemKind::Order && item.state == ItemState::Running {
            continue;
        }
        let is_slice = item.kind == ItemKind::Slice;
        chain::abandon(&mut item, why.clone(), by, now);
        store(state, upserts, item);
        if is_slice {
            chain::drop_chain(state, upserts, &id, now);
        }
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
        if let (ItemDetails::Slice(sd), ItemDetails::Slice(was)) =
            (&mut slice.details, &old.details)
        {
            if sd.paths.is_empty() {
                sd.paths = was.paths.clone();
            }
        }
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
