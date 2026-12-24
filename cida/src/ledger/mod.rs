//! Durable work-item ledger (`cida ledger`) where no piece of work can be lost.
//!
//! Storage is a CRC32-framed append-only WAL (`ledger.log`) paired with an atomic
//! compacted snapshot (`ledger.snap.json`) under an exclusive writer lock (`ledger.lock`).
//! Reads (`show`, `list`, `why`, `snapshot`) are lock-free.

mod bounds;
mod chain;
pub(crate) use chain::{abandoning, dropped, is_under, path_holder, worked_on};
pub mod cli;
mod factory;
mod graph;
pub mod model;
mod names;
pub(crate) use names::{check_person, forge_host};
mod orders;
pub mod rules;
mod stall;
pub mod store;

use crate::admit::reservations::{current_boot_id, now_epoch};
pub use bounds::{BoundReached, Notice, DEFAULT_REPAIR_BOUND};
pub use factory::gauges;
use model::{
    AbandonRequest, AttemptDetails, HoldCause, HoldRecord, ItemDetails, ItemKind, ItemState, Lease,
    LedgerError, NewSliceSpec, OrderBlockers, OrderDetails, Outcome, PrereqStatus, ReconcileReport,
    RefusalReason, ReviewerKind, SliceClass, SliceDetails, SourceTier, WhyReason, WhyReport,
    WorkItem,
};
use rules::{
    build_single_successor, classify_outcome, lookup_rule, unproven_maker, SuccessorAction,
    SUCCESSOR_TABLE,
};
pub use stall::waiting_since;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use store::{
    acquire_write_lock, append_patch_locked, apply_patch, compact_locked, load_store, LedgerState,
    StatePatch, DEFAULT_COMPACT_THRESHOLD,
};

/// Whether a process works on the item. A lease that names none is a worker's: there is nothing
/// cida could end, and nothing to wait for.
pub(crate) fn job_runs(item: &WorkItem) -> bool {
    item.state == ItemState::Running && item.lease.as_ref().is_some_and(|lease| lease.pid != 0)
}

/// What became of a request to give an item up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Abandonment {
    /// Nothing of it was running: its end is written.
    Written(Box<OutcomeResult>),
    /// These jobs run: it is noted on the item, and `cida run` ends them before it writes the end.
    Noted(Vec<String>),
}

/// Result returned by [`Ledger::record_outcome`] and [`Ledger::supersede_slice`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutcomeResult {
    pub item: WorkItem,
    pub rule_id: &'static str,
    pub created: Vec<WorkItem>,
    pub released: Vec<String>,
    pub landed_slice: Option<String>,
    /// Set when this outcome used up a slice's repair rounds; the slice is held now.
    pub bound_reached: Option<BoundReached>,
    /// What else this outcome gives a person to know.
    pub notices: Vec<Notice>,
}

/// Handle to a file-backed work-item ledger directory.
#[derive(Debug, Clone)]
pub struct Ledger {
    dir: PathBuf,
    proc_root: PathBuf,
    compact_threshold: usize,
    repair_bound: u32,
}

impl Ledger {
    pub fn open(dir: impl Into<PathBuf>) -> Ledger {
        Ledger {
            dir: dir.into(),
            proc_root: PathBuf::from("/proc"),
            compact_threshold: DEFAULT_COMPACT_THRESHOLD,
            repair_bound: DEFAULT_REPAIR_BOUND,
        }
    }

    pub fn with_proc_root(dir: impl Into<PathBuf>, proc_root: impl Into<PathBuf>) -> Ledger {
        Ledger {
            dir: dir.into(),
            proc_root: proc_root.into(),
            compact_threshold: DEFAULT_COMPACT_THRESHOLD,
            repair_bound: DEFAULT_REPAIR_BOUND,
        }
    }

    /// Repair rounds a slice gets before it is held (default [`DEFAULT_REPAIR_BOUND`]).
    pub fn with_repair_bound(mut self, rounds: u32) -> Self {
        self.repair_bound = rounds;
        self
    }

    pub fn with_compact_threshold(mut self, threshold: usize) -> Self {
        self.compact_threshold = threshold.max(1);
        self
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Lock-free read of the full ledger state.
    pub fn snapshot(&self) -> Result<LedgerState, LedgerError> {
        Ok(load_store(&self.dir)?.state)
    }

    /// Lock-free lookup of one work item by id.
    pub fn get(&self, id: &str) -> Result<Option<WorkItem>, LedgerError> {
        let state = self.snapshot()?;
        Ok(state.items.get(id).cloned())
    }

    /// Lock-free filtered listing of work items (deterministic ID order).
    pub fn list(
        &self,
        state_filter: Option<ItemState>,
        kind_filter: Option<ItemKind>,
        repo_filter: Option<&str>,
        order_filter: Option<&str>,
    ) -> Result<Vec<WorkItem>, LedgerError> {
        let state = self.snapshot()?;
        Ok(state
            .items
            .into_values()
            .filter(|it| state_filter.is_none_or(|s| it.state == s))
            .filter(|it| kind_filter.is_none_or(|k| it.kind == k))
            .filter(|it| repo_filter.is_none_or(|r| it.repo == r))
            .filter(|it| order_filter.is_none_or(|o| it.order_id.as_deref() == Some(o)))
            .collect())
    }

    /// Explain why an item is not running (or who holds its lease if running). Lock-free.
    pub fn why(&self, id: &str, now: i64) -> Result<WhyReport, LedgerError> {
        let state = self.snapshot()?;
        let item = state
            .items
            .get(id)
            .ok_or_else(|| LedgerError::NotFound(id.to_string()))?;

        let (reason, summary) = match item.state {
            ItemState::Terminal => {
                let label = item
                    .outcome
                    .as_ref()
                    .map(Outcome::label)
                    .unwrap_or("terminal")
                    .to_string();
                let mut summary = if item.successor_ids.is_empty() {
                    format!("terminal ({label}); no successor")
                } else {
                    format!(
                        "terminal ({label}); successors: {}",
                        item.successor_ids.join(", ")
                    )
                };
                if let ItemDetails::Slice(SliceDetails {
                    landed_commit: Some(c),
                    ..
                }) = &item.details
                {
                    summary.push_str(&format!("; {c} landed all the same and is on main"));
                }
                (
                    WhyReason::Terminal {
                        outcome: label,
                        successor_ids: item.successor_ids.clone(),
                    },
                    summary,
                )
            }
            ItemState::Held => {
                let hold = item.hold.clone().unwrap_or(HoldRecord {
                    reason: "held (no reason recorded)".to_string(),
                    owner: None,
                    detail: None,
                    since: item.updated_at,
                    cause: HoldCause::Manual,
                });
                let owner_part = hold
                    .owner
                    .as_deref()
                    .map(|o| format!(" by {o}"))
                    .unwrap_or_default();
                let summary = format!("held{owner_part} since {}: {}", hold.since, hold.reason);
                (WhyReason::Held { hold }, summary)
            }
            ItemState::Running => {
                let lease = item.lease.clone().unwrap_or(Lease {
                    holder: "unknown".to_string(),
                    pid: 0,
                    boot_id: String::new(),
                    pid_starttime: None,
                    acquired_at: item.updated_at,
                    renewed_at: item.updated_at,
                    expires_at: item.updated_at,
                });
                let expired = lease.expires_at <= now;
                let boot = current_boot_id(&self.proc_root);
                let alive = lease_process_alive(&self.proc_root, &boot, &lease);
                let note = if expired && lease_process_proven(&boot, &lease, alive) {
                    " [lease expired; its process still runs, so it keeps it]"
                } else if expired {
                    " [lease expired; pending reconcile]"
                } else if !alive {
                    " [process gone; pending reconcile]"
                } else {
                    ""
                };
                let pending = item
                    .hold
                    .as_ref()
                    .map(|h| format!("; held from the end of this run: {}", h.reason))
                    .unwrap_or_default();
                let summary = format!(
                    "running: lease held by {} (pid {}, expires at {}){note}{pending}",
                    lease.holder, lease.pid, lease.expires_at
                );
                (
                    WhyReason::Running {
                        lease,
                        expired,
                        process_alive: alive,
                    },
                    summary,
                )
            }
            ItemState::Waiting => {
                let unmet = unmet_prerequisites(&state, item);
                if !unmet.is_empty() {
                    let parts: Vec<String> = unmet
                        .iter()
                        .map(|p| format!("{} ({}, state={})", p.id, p.repo, p.state))
                        .collect();
                    let summary = format!("waiting on prerequisites: {}", parts.join(", "));
                    (WhyReason::WaitingOnPrerequisites { unmet }, summary)
                } else if let ItemDetails::Slice(s) = &item.details {
                    if let Some(child_id) = &s.active_work_id {
                        if let Some(child) = state.items.get(child_id) {
                            let detail = match (&child.state, &child.lease, &child.hold) {
                                (ItemState::Running, Some(l), _) => {
                                    format!(
                                        "lease held by {} (pid {}, expires at {})",
                                        l.holder, l.pid, l.expires_at
                                    )
                                }
                                (ItemState::Held, _, Some(h)) => {
                                    format!("held: {}", h.reason)
                                }
                                _ => format!("state={}", child.state),
                            };
                            let summary = format!(
                                "waiting on active {} {} ({})",
                                child.kind, child.id, detail
                            );
                            (
                                WhyReason::WaitingOnActiveWork {
                                    child_id: child.id.clone(),
                                    child_kind: child.kind,
                                    child_state: child.state,
                                    detail,
                                },
                                summary,
                            )
                        } else {
                            (
                                WhyReason::Ready {
                                    order_blockers: None,
                                },
                                "waiting (active child missing; run reconcile)".to_string(),
                            )
                        }
                    } else {
                        (
                            WhyReason::Ready {
                                order_blockers: None,
                            },
                            "waiting (all prerequisites landed; run reconcile)".to_string(),
                        )
                    }
                } else {
                    (
                        WhyReason::Ready {
                            order_blockers: None,
                        },
                        "waiting (no unmet prerequisites; run reconcile)".to_string(),
                    )
                }
            }
            ItemState::Ready => {
                let order_blockers = if item.kind == ItemKind::Order {
                    Some(compute_order_blockers(&state, item))
                } else {
                    None
                };
                let replanned = orders::replan_target(item)
                    .filter(|id| state.items.get(*id).is_some_and(|s| s.outcome.is_none()));
                let summary = match &order_blockers {
                    _ if abandoning(&state, item).is_some() => format!(
                        "ready: not started, {} is being given up",
                        abandoning(&state, item).map_or("", |s| s.id.as_str())
                    ),
                    _ if path_holder(&state, item).is_some() => format!(
                        "ready: waits for slice {}, which works on the same paths",
                        path_holder(&state, item).map_or("", |s| s.id.as_str())
                    ),
                    _ if replanned.is_some() => {
                        let target = replanned.unwrap_or_default();
                        format!(
                            "ready: replan of slice {target} waits for a person or a planner (add \
                             smaller slices to this order, then `cida ledger supersede {target} \
                             --by <slice>...`)"
                        )
                    }
                    Some(b) if !b.plan_empty || !b.unlanded_slices.is_empty() => format!(
                        "ready (order open: plan_empty={}, unlanded slices: {})",
                        b.plan_empty,
                        if b.unlanded_slices.is_empty() {
                            "none".to_string()
                        } else {
                            b.unlanded_slices.join(", ")
                        }
                    ),
                    _ => "ready (eligible to start; no unmet prerequisites, no lease, no hold)"
                        .to_string(),
                };
                (WhyReason::Ready { order_blockers }, summary)
            }
        };

        let summary = match replayed_note(&state, item) {
            Some(note) => format!("{summary}; {note}"),
            None => summary,
        };
        Ok(WhyReport {
            id: item.id.clone(),
            kind: item.kind,
            repo: item.repo.clone(),
            state: item.state,
            reason,
            summary,
        })
    }

    /// Create a new `Order` for one repository.
    pub fn add_order(
        &self,
        repo: &str,
        title: &str,
        explicit_id: Option<&str>,
        now: i64,
    ) -> Result<WorkItem, LedgerError> {
        self.add_order_asked_by(repo, title, explicit_id, None, now)
    }

    /// [`Ledger::add_order`] with who asked for the work, as `<login>@<forge host>`.
    pub fn add_order_asked_by(
        &self,
        repo: &str,
        title: &str,
        explicit_id: Option<&str>,
        requested_by: Option<&str>,
        now: i64,
    ) -> Result<WorkItem, LedgerError> {
        if let Some(person) = requested_by {
            names::check_person(person).map_err(LedgerError::InvalidInput)?;
        }
        if repo.trim().is_empty() {
            return Err(LedgerError::InvalidInput("repo must not be empty".into()));
        }
        if title.trim().is_empty() {
            return Err(LedgerError::InvalidInput("title must not be empty".into()));
        }
        self.mutate(|state| {
            let id = allocate_id(state, ItemKind::Order, explicit_id)?;
            let item = WorkItem {
                id: id.clone(),
                kind: ItemKind::Order,
                repo: repo.trim().to_string(),
                state: ItemState::Ready,
                parent_id: None,
                order_id: Some(id),
                slice_id: None,
                prerequisites: Vec::new(),
                lease: None,
                last_lease: None,
                hold: None,
                outcome: None,
                successor_ids: Vec::new(),
                peak_kib: None,
                abandoning: None,
                created_at: now,
                updated_at: now,
                details: ItemDetails::Order(OrderDetails {
                    title: title.trim().to_string(),
                    plan_empty: false,
                    commissioned_slices: Vec::new(),
                    slice_bound: None,
                    replan_of: None,
                    require_other_maker: false,
                    requested_by: requested_by.map(str::to_string),
                }),
            };
            Ok((
                StatePatch {
                    next_id: state.next_id,
                    upserts: vec![item.clone()],
                },
                item,
            ))
        })
    }

    /// Create a new `Slice`, optionally belonging to an `Order` and waiting on prerequisites
    /// (which may belong to other repositories).
    #[allow(clippy::too_many_arguments)]
    pub fn add_slice(
        &self,
        repo: &str,
        title: &str,
        order_id: Option<&str>,
        brief: Option<&str>,
        prerequisites: &[String],
        base_commit: Option<&str>,
        explicit_id: Option<&str>,
        class: SliceClass,
        now: i64,
    ) -> Result<WorkItem, LedgerError> {
        self.add_slice_on(
            repo,
            title,
            order_id,
            brief,
            prerequisites,
            base_commit,
            explicit_id,
            class,
            &[],
            None,
            now,
        )
    }

    /// [`Ledger::add_slice`], naming the paths the slice works on (slices whose paths touch are
    /// not built side by side) and, for a repair of a red main, the red commit. There is one
    /// such slice per repository at a time.
    #[allow(clippy::too_many_arguments)]
    pub fn add_slice_on(
        &self,
        repo: &str,
        title: &str,
        order_id: Option<&str>,
        brief: Option<&str>,
        prerequisites: &[String],
        base_commit: Option<&str>,
        explicit_id: Option<&str>,
        class: SliceClass,
        paths: &[String],
        repairs: Option<&str>,
        now: i64,
    ) -> Result<WorkItem, LedgerError> {
        if let Some(commit) = repairs {
            let full = matches!(commit.len(), 40 | 64)
                && commit
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
            if !full {
                return Err(LedgerError::InvalidInput(format!(
                    "a repair names the red commit by its full id, not '{commit}'"
                )));
            }
        }
        if repo.trim().is_empty() {
            return Err(LedgerError::InvalidInput("repo must not be empty".into()));
        }
        if title.trim().is_empty() {
            return Err(LedgerError::InvalidInput("title must not be empty".into()));
        }
        // The whole repository is the empty path.
        let paths: Vec<String> = paths
            .iter()
            .map(|p| {
                let p = p.trim().trim_start_matches("./").trim_matches('/');
                if p == "." { "" } else { p }.to_string()
            })
            .collect();
        self.mutate(|state| {
            if repairs.is_some() {
                if let Some(other) = state.items.values().find(|i| {
                    i.repo == repo.trim()
                        && i.state != ItemState::Terminal
                        && matches!(&i.details, ItemDetails::Slice(sd) if sd.repairs.is_some())
                }) {
                    return Err(LedgerError::InvalidTransition(format!(
                        "{} already repairs {}: one repair at a time",
                        other.id, other.repo
                    )));
                }
            }
            let id = allocate_id(state, ItemKind::Slice, explicit_id)?;

            // Deduplicate and validate prerequisites.
            let mut dedup_prereqs = Vec::new();
            let mut seen = HashSet::new();
            for p in prerequisites {
                let pt = p.trim();
                if pt.is_empty() {
                    continue;
                }
                if pt == id {
                    return Err(LedgerError::CycleDetected(format!(
                        "slice {id} cannot depend on itself"
                    )));
                }
                prerequisite_slice(state, pt)?;
                if seen.insert(pt.to_string()) {
                    dedup_prereqs.push(pt.to_string());
                }
            }

            // Validate owning order if provided.
            let mut updated_order = None;
            if let Some(oid) = order_id {
                let ord = state
                    .items
                    .get(oid)
                    .ok_or_else(|| LedgerError::NotFound(format!("order {oid}")))?
                    .clone();
                if ord.kind != ItemKind::Order {
                    return Err(LedgerError::InvalidInput(format!(
                        "{oid} is a {}, not an order",
                        ord.kind
                    )));
                }
                if ord.state == ItemState::Terminal {
                    return Err(LedgerError::InvalidTransition(format!(
                        "cannot add slice to terminal order {oid}"
                    )));
                }
                if let Some(gone) = orders::abandoned_above(state, &ord) {
                    return Err(LedgerError::InvalidTransition(format!(
                        "cannot add slice to order {oid}: order {} is abandoned",
                        gone.id
                    )));
                }
                if let Some(target) = orders::replan_target(&ord) {
                    orders::never_wider(state, target, class.zone)?;
                }
                if let ItemDetails::Order(od) = &ord.details {
                    let added = od.commissioned_slices.len();
                    if od.slice_bound.is_some_and(|bound| added >= bound as usize) {
                        return Err(LedgerError::InvalidTransition(format!(
                            "order {oid} has its {added} slices: no more are added to it"
                        )));
                    }
                }
                let mut ord_mut = ord;
                if let ItemDetails::Order(od) = &mut ord_mut.details {
                    if !od.commissioned_slices.contains(&id) {
                        od.commissioned_slices.push(id.clone());
                    }
                }
                ord_mut.updated_at = now;
                updated_order = Some(ord_mut);
            }

            let dedup_prereqs = graph::resolve(state, &dedup_prereqs);
            let hold = graph::hold_for_abandoned(state, &dedup_prereqs, now);
            let all_met = dedup_prereqs.iter().all(|pid| item_is_landed(state, pid));
            let initial_state = if hold.is_some() {
                ItemState::Held
            } else if all_met {
                ItemState::Ready
            } else {
                ItemState::Waiting
            };

            let item = WorkItem {
                id: id.clone(),
                kind: ItemKind::Slice,
                repo: repo.trim().to_string(),
                state: initial_state,
                parent_id: order_id.map(str::to_string),
                order_id: order_id.map(str::to_string),
                slice_id: Some(id),
                prerequisites: dedup_prereqs,
                lease: None,
                last_lease: None,
                hold,
                outcome: None,
                successor_ids: Vec::new(),
                peak_kib: None,
                abandoning: None,
                created_at: now,
                updated_at: now,
                details: ItemDetails::Slice(SliceDetails {
                    title: title.trim().to_string(),
                    brief: brief.map(str::to_string),
                    failure_streak: 0,
                    current_tier: SourceTier::Standard,
                    active_work_id: None,
                    base_commit: base_commit.map(str::to_string),
                    latest_commit: None,
                    latest_ref: None,
                    superseded_by: Vec::new(),
                    paths,
                    may_rewrite: false,
                    replays: 0,
                    repairs: repairs.map(str::to_string),
                    landed_commit: None,
                    repair_rounds: 0,
                    zone: Some(class.zone),
                    work_kind: Some(class.work_kind),
                }),
            };

            let id = item.id.clone();
            let mut simulated = state.clone();
            let mut upserts = BTreeMap::new();
            chain::store(&mut simulated, &mut upserts, item);
            if let Some(ord) = updated_order {
                chain::store(&mut simulated, &mut upserts, ord);
            }
            orders::enforce_holds(&mut simulated, &mut upserts, now);
            let item = simulated.items[&id].clone();
            Ok((
                StatePatch {
                    next_id: state.next_id,
                    upserts: upserts.into_values().collect(),
                },
                item,
            ))
        })
    }

    /// Record whether a validated planner run reported an empty plan for `order_id`.
    pub fn set_order_plan_empty(
        &self,
        order_id: &str,
        plan_empty: bool,
        now: i64,
    ) -> Result<WorkItem, LedgerError> {
        self.mutate(|state| {
            let mut item = state
                .items
                .get(order_id)
                .ok_or_else(|| LedgerError::NotFound(order_id.to_string()))?
                .clone();
            if item.kind != ItemKind::Order {
                return Err(LedgerError::InvalidInput(format!(
                    "{order_id} is a {}, not an order",
                    item.kind
                )));
            }
            if item.state == ItemState::Terminal {
                return Err(LedgerError::InvalidTransition(format!(
                    "order {order_id} is already terminal"
                )));
            }
            if let ItemDetails::Order(od) = &mut item.details {
                od.plan_empty = plan_empty;
            }
            item.updated_at = now;
            let mut simulated = state.clone();
            let mut upserts = BTreeMap::new();
            chain::store(&mut simulated, &mut upserts, item);
            orders::close_finished(&mut simulated, &mut upserts, now);
            let item = simulated.items[order_id].clone();
            Ok((
                StatePatch {
                    next_id: state.next_id,
                    upserts: upserts.into_values().collect(),
                },
                item,
            ))
        })
    }

    /// Demand (or stop demanding) a reviewer of another maker for every review of this order.
    /// Record what a check actually ran (the repository's declared jobs, or a command).
    pub fn set_check_suite(
        &self,
        check_id: &str,
        suite: &str,
        now: i64,
    ) -> Result<(), LedgerError> {
        self.mutate(|state| {
            let mut item = state
                .items
                .get(check_id)
                .ok_or_else(|| LedgerError::NotFound(check_id.to_string()))?
                .clone();
            let ItemDetails::Check(check) = &mut item.details else {
                return Err(LedgerError::InvalidInput(format!(
                    "{check_id} is a {}, not a check",
                    item.kind
                )));
            };
            check.suite = suite.to_string();
            item.updated_at = now;
            Ok((
                StatePatch {
                    next_id: state.next_id,
                    upserts: vec![item],
                },
                (),
            ))
        })
    }

    pub fn set_order_require_other_maker(
        &self,
        order_id: &str,
        require: bool,
        now: i64,
    ) -> Result<WorkItem, LedgerError> {
        self.mutate(|state| {
            let mut item = state
                .items
                .get(order_id)
                .ok_or_else(|| LedgerError::NotFound(order_id.to_string()))?
                .clone();
            let ItemDetails::Order(od) = &mut item.details else {
                return Err(LedgerError::InvalidInput(format!(
                    "{order_id} is a {}, not an order",
                    item.kind
                )));
            };
            od.require_other_maker = require;
            item.updated_at = now;
            Ok((
                StatePatch {
                    next_id: state.next_id,
                    upserts: vec![item.clone()],
                },
                item,
            ))
        })
    }

    /// Bound the slices of an order, so that a planner that adds one at every run comes to an end.
    pub fn set_order_slice_bound(
        &self,
        order_id: &str,
        bound: u32,
        now: i64,
    ) -> Result<(), LedgerError> {
        self.mutate(|state| {
            let mut item = state
                .items
                .get(order_id)
                .ok_or_else(|| LedgerError::NotFound(order_id.to_string()))?
                .clone();
            let ItemDetails::Order(od) = &mut item.details else {
                return Err(LedgerError::InvalidInput(format!(
                    "{order_id} is a {}, not an order",
                    item.kind
                )));
            };
            let mut upserts = Vec::new();
            if od.slice_bound != Some(bound) {
                od.slice_bound = Some(bound);
                item.updated_at = now;
                upserts.push(item);
            }
            Ok((
                StatePatch {
                    next_id: state.next_id,
                    upserts,
                },
                (),
            ))
        })
    }

    /// Commission the initial `Attempt` for a `Ready` `Slice`, atomically marking the slice
    /// as waiting on that attempt.
    pub fn commission_attempt(&self, slice_id: &str, now: i64) -> Result<WorkItem, LedgerError> {
        self.mutate(|state| {
            let mut slice = state
                .items
                .get(slice_id)
                .ok_or_else(|| LedgerError::NotFound(slice_id.to_string()))?
                .clone();
            if slice.kind != ItemKind::Slice {
                return Err(LedgerError::InvalidInput(format!(
                    "{slice_id} is a {}, not a slice",
                    slice.kind
                )));
            }
            if slice.state != ItemState::Ready {
                return Err(LedgerError::InvalidTransition(format!(
                    "slice {slice_id} is {}, not ready",
                    slice.state
                )));
            }
            if let Some(open) = chain::open_work(state, &slice) {
                return Err(LedgerError::InvalidTransition(format!(
                    "slice {slice_id} already has active work {}",
                    open.id
                )));
            }
            if chain::unclassified(&slice) {
                return Err(LedgerError::InvalidTransition(format!(
                    "slice {slice_id} has no zone or kind of work"
                )));
            }
            if let Some(other) = chain::path_holder(state, &slice) {
                return Err(LedgerError::InvalidTransition(format!(
                    "slice {slice_id} waits: {} is working on the same paths",
                    other.id
                )));
            }
            let (tier, streak) = match &slice.details {
                ItemDetails::Slice(sd) => (sd.current_tier, sd.failure_streak),
                _ => unreachable!(),
            };
            let attempt_number = next_attempt_number(state, Some(slice_id));

            let att_id = allocate_id(state, ItemKind::Attempt, None)?;
            let attempt = WorkItem {
                id: att_id.clone(),
                kind: ItemKind::Attempt,
                repo: slice.repo.clone(),
                state: ItemState::Ready,
                parent_id: Some(slice.id.clone()),
                order_id: slice.order_id.clone(),
                slice_id: Some(slice.id.clone()),
                prerequisites: Vec::new(),
                lease: None,
                last_lease: None,
                hold: None,
                outcome: None,
                successor_ids: Vec::new(),
                peak_kib: None,
                abandoning: None,
                created_at: now,
                updated_at: now,
                details: ItemDetails::Attempt(AttemptDetails {
                    attempt_number,
                    failure_streak: streak,
                    source_tier: tier,
                    builder: None,
                    builder_maker: None,
                    base_commit: None,
                    required_commits: graph::required_commits(state, slice_id),
                    start_commit: None,
                    commit_id: None,
                    commit_ref: None,
                    attached_review: None,
                    attached_log: None,
                    seed_empty_repo: false,
                    peak_kib: None,
                }),
            };

            slice.state = ItemState::Waiting;
            slice.updated_at = now;
            if let ItemDetails::Slice(sd) = &mut slice.details {
                sd.active_work_id = Some(att_id);
            }

            Ok((
                StatePatch {
                    next_id: state.next_id,
                    upserts: vec![slice, attempt.clone()],
                },
                attempt,
            ))
        })
    }

    /// Acquire a renewable lease on a `Ready` work item, transitioning it to `Running`.
    pub fn acquire_lease(
        &self,
        id: &str,
        holder: &str,
        pid: u32,
        ttl_secs: i64,
        now: i64,
    ) -> Result<WorkItem, LedgerError> {
        if holder.trim().is_empty() {
            return Err(LedgerError::InvalidInput("holder must not be empty".into()));
        }
        if ttl_secs <= 0 {
            return Err(LedgerError::InvalidInput(
                "lease ttl_secs must be positive".into(),
            ));
        }
        // A lease without a process lives by its renewals only: no reboot ends it either.
        let boot_id = if pid > 0 {
            current_boot_id(&self.proc_root)
        } else {
            String::new()
        };
        let pid_starttime = if pid > 0 {
            read_pid_stat(&self.proc_root, pid).and_then(|s| s.starttime)
        } else {
            None
        };

        self.mutate(|state| {
            let mut item = state
                .items
                .get(id)
                .ok_or_else(|| LedgerError::NotFound(id.to_string()))?
                .clone();

            if item.state == ItemState::Running {
                if let Some(l) = &item.lease {
                    return Err(LedgerError::AlreadyLeased {
                        id: item.id,
                        holder: l.holder.clone(),
                        pid: l.pid,
                        expires_at: l.expires_at,
                    });
                }
            }
            if item.state != ItemState::Ready {
                return Err(LedgerError::InvalidTransition(format!(
                    "cannot lease item {id} in state {}",
                    item.state
                )));
            }
            if let Some(why) = chain::blocked_by_slice(state, &item) {
                return Err(LedgerError::InvalidTransition(format!(
                    "cannot lease item {id}: {why}"
                )));
            }

            item.state = ItemState::Running;
            item.lease = Some(Lease {
                holder: holder.trim().to_string(),
                pid,
                boot_id: boot_id.clone(),
                pid_starttime,
                acquired_at: now,
                renewed_at: now,
                expires_at: now.saturating_add(ttl_secs),
            });
            item.last_lease.clone_from(&item.lease);
            item.updated_at = now;

            Ok((
                StatePatch {
                    next_id: state.next_id,
                    upserts: vec![item.clone()],
                },
                item,
            ))
        })
    }

    /// Renew an active lease held by `holder`.
    pub fn renew_lease(
        &self,
        id: &str,
        holder: &str,
        ttl_secs: i64,
        now: i64,
    ) -> Result<WorkItem, LedgerError> {
        if ttl_secs <= 0 {
            return Err(LedgerError::InvalidInput(
                "lease ttl_secs must be positive".into(),
            ));
        }
        self.mutate(|state| {
            let mut item = state
                .items
                .get(id)
                .ok_or_else(|| LedgerError::NotFound(id.to_string()))?
                .clone();
            if item.state != ItemState::Running {
                return Err(LedgerError::InvalidTransition(format!(
                    "item {id} is {}, not running",
                    item.state
                )));
            }
            let lease = item.lease.as_mut().ok_or_else(|| {
                LedgerError::InvalidTransition(format!("running item {id} has no lease"))
            })?;
            if lease.holder != holder {
                return Err(LedgerError::LeaseMismatch {
                    id: item.id.clone(),
                    expected: lease.holder.clone(),
                    actual: holder.to_string(),
                });
            }
            lease.renewed_at = now;
            lease.expires_at = now.saturating_add(ttl_secs);
            item.last_lease.clone_from(&item.lease);
            item.updated_at = now;
            Ok((
                StatePatch {
                    next_id: state.next_id,
                    upserts: vec![item.clone()],
                },
                item,
            ))
        })
    }

    /// Voluntarily release an active lease held by `holder`, returning the item to `Ready`
    /// (or `Waiting` if prerequisites are unmet).
    pub fn release_lease(&self, id: &str, holder: &str, now: i64) -> Result<WorkItem, LedgerError> {
        self.mutate(|state| {
            let mut item = state
                .items
                .get(id)
                .ok_or_else(|| LedgerError::NotFound(id.to_string()))?
                .clone();
            if item.state != ItemState::Running {
                return Err(LedgerError::InvalidTransition(format!(
                    "item {id} is {}, not running",
                    item.state
                )));
            }
            let lease = item.lease.as_ref().ok_or_else(|| {
                LedgerError::InvalidTransition(format!("running item {id} has no lease"))
            })?;
            if lease.holder != holder {
                return Err(LedgerError::LeaseMismatch {
                    id: item.id.clone(),
                    expected: lease.holder.clone(),
                    actual: holder.to_string(),
                });
            }
            chain::settle(state, &mut item, now);
            Ok((
                StatePatch {
                    next_id: state.next_id,
                    upserts: vec![item.clone()],
                },
                item,
            ))
        })
    }

    /// Hand the lease of a job from the dispatcher that started it to the one that takes it
    /// over, in one write: the item keeps running and keeps a pending hold, so that the run ends
    /// and only what would follow it is held. This also works when the lease has already been
    /// taken back. A job of a dropped slice is not taken over, except a landing: it may be
    /// publishing, and its end is what says whether it did.
    pub fn adopt_lease(
        &self,
        id: &str,
        old_holder: &str,
        new_holder: &str,
        pid: u32,
        ttl_secs: i64,
        now: i64,
    ) -> Result<WorkItem, LedgerError> {
        if new_holder.trim().is_empty() || ttl_secs <= 0 {
            return Err(LedgerError::InvalidInput(
                "adoption needs a holder and a positive lease time".into(),
            ));
        }
        let boot_id = current_boot_id(&self.proc_root);
        let pid_starttime = read_pid_stat(&self.proc_root, pid).and_then(|s| s.starttime);
        let proc_root = self.proc_root.clone();
        self.mutate(|state| {
            let mut item = state
                .items
                .get(id)
                .ok_or_else(|| LedgerError::NotFound(id.to_string()))?
                .clone();
            if item.state == ItemState::Terminal {
                return Err(LedgerError::InvalidTransition(format!(
                    "cannot adopt terminal item {id}"
                )));
            }
            let slice =
                chain::owning_slice(state, &item).filter(|_| item.kind != ItemKind::Landing);
            if let Some(slice) = slice {
                if let Some(label) = chain::dropped(slice) {
                    return Err(LedgerError::InvalidTransition(format!(
                        "cannot adopt {id}: slice {} is {label}",
                        slice.id
                    )));
                }
            }
            others_lease(&proc_root, &boot_id, &item, old_holder)?;
            // A hold taken over from the slice belongs to an idle item; the slice keeps its own.
            if item
                .hold
                .as_ref()
                .is_some_and(|h| h.cause == HoldCause::Slice)
            {
                item.hold = None;
            }
            item.state = ItemState::Running;
            item.lease = Some(Lease {
                holder: new_holder.trim().to_string(),
                pid,
                boot_id: boot_id.clone(),
                pid_starttime,
                acquired_at: now,
                renewed_at: now,
                expires_at: now.saturating_add(ttl_secs),
            });
            item.last_lease.clone_from(&item.lease);
            item.updated_at = now;
            Ok((
                StatePatch {
                    next_id: state.next_id,
                    upserts: vec![item.clone()],
                },
                item,
            ))
        })
    }

    /// The target branch holds the commit of this landing, whatever became of its run or its
    /// slice: record it, also on a landing that was already given up.
    pub fn landed_after_all(&self, id: &str, now: i64) -> Result<OutcomeResult, LedgerError> {
        let bound = self.repair_bound;
        self.mutate(|state| {
            let item = state
                .items
                .get_mut(id)
                .ok_or_else(|| LedgerError::NotFound(id.to_string()))?;
            let ItemDetails::Landing(landing) = &item.details else {
                return Err(LedgerError::InvalidInput(format!("{id} is not a landing")));
            };
            let commit_id = landing.commit_id.clone();
            if matches!(item.outcome, Some(Outcome::Abandoned { .. })) {
                item.state = ItemState::Running;
                item.outcome = None;
            }
            let landed = Outcome::Landed { commit_id };
            apply_outcome_atomic(state, bound, id, landed, None, now)
        })
    }

    /// A run that ended without a result was still a run: the item can be run again, and an
    /// attempt, review or check counts a round of its slice, which is held once it has had all
    /// of them. The lease may already have been taken back.
    pub fn lose_run(
        &self,
        id: &str,
        holder: &str,
        now: i64,
    ) -> Result<(WorkItem, Option<bounds::BoundReached>), LedgerError> {
        let repair_bound = self.repair_bound;
        let boot_id = current_boot_id(&self.proc_root);
        let proc_root = self.proc_root.clone();
        self.mutate(|state| {
            let mut item = state
                .items
                .get(id)
                .ok_or_else(|| LedgerError::NotFound(id.to_string()))?
                .clone();
            if item.state == ItemState::Terminal {
                return Err(LedgerError::InvalidTransition(format!(
                    "item {id} has ended"
                )));
            }
            others_lease(&proc_root, &boot_id, &item, holder)?;
            let mut upserts = BTreeMap::new();
            chain::settle(state, &mut item, now);
            chain::store(state, &mut upserts, item.clone());
            let counted = matches!(
                item.kind,
                ItemKind::Attempt | ItemKind::Review | ItemKind::Check
            );
            let mut reached = None;
            if let (true, Some(slice_id)) = (counted, item.slice_id.as_deref()) {
                let last = format!("a run of {id} ended without a result");
                reached =
                    bounds::count_round(state, &mut upserts, repair_bound, slice_id, &last, now);
                if reached.is_some() {
                    if let Some(hold) = state.items.get(slice_id).and_then(|s| s.hold.clone()) {
                        chain::hold_chain(state, &mut upserts, slice_id, &hold, now);
                    }
                }
            }
            let item = state.items[id].clone();
            Ok((
                StatePatch {
                    next_id: state.next_id,
                    upserts: upserts.into_values().collect(),
                },
                (item, reached),
            ))
        })
    }

    /// Stop a non-terminal item with a recorded reason. An idle item becomes `Held` at once; a
    /// running one finishes its run, and what would follow is held. Holding a slice stops its
    /// whole chain.
    pub fn hold(
        &self,
        id: &str,
        reason: &str,
        owner: Option<&str>,
        detail: Option<&str>,
        now: i64,
    ) -> Result<WorkItem, LedgerError> {
        if reason.trim().is_empty() {
            return Err(LedgerError::InvalidInput(
                "hold reason must not be empty".into(),
            ));
        }
        self.mutate(|state| {
            let mut item = state
                .items
                .get(id)
                .ok_or_else(|| LedgerError::NotFound(id.to_string()))?
                .clone();
            if item.state == ItemState::Terminal {
                return Err(LedgerError::InvalidTransition(format!(
                    "cannot hold terminal item {id}"
                )));
            }
            let hold = HoldRecord {
                reason: reason.trim().to_string(),
                owner: owner
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
                detail: detail
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
                since: now,
                cause: HoldCause::Manual,
            };
            if item.state != ItemState::Running {
                item.state = ItemState::Held;
            }
            item.hold = Some(hold.clone());
            item.updated_at = now;
            let mut upserts = BTreeMap::new();
            chain::store(state, &mut upserts, item.clone());
            if item.kind == ItemKind::Slice {
                chain::hold_chain(state, &mut upserts, id, &hold, now);
            }
            if item.kind == ItemKind::Order {
                orders::enforce_holds(state, &mut upserts, now);
            }
            Ok((
                StatePatch {
                    next_id: state.next_id,
                    upserts: upserts.into_values().collect(),
                },
                item,
            ))
        })
    }

    /// Remove a hold and return the item to `Ready` or `Waiting`.
    pub fn unhold(&self, id: &str, now: i64) -> Result<WorkItem, LedgerError> {
        self.mutate(|state| {
            let mut item = state
                .items
                .get(id)
                .ok_or_else(|| LedgerError::NotFound(id.to_string()))?
                .clone();
            let pending = item.state == ItemState::Running && item.hold.is_some();
            if item.state != ItemState::Held && !pending {
                return Err(LedgerError::InvalidTransition(format!(
                    "item {id} is {}, not held",
                    item.state
                )));
            }
            if let Some(order) = orders::stopping_order(state, &item) {
                return Err(LedgerError::InvalidTransition(format!(
                    "item {id} stays stopped while order {0} is held: unhold {0}",
                    order.id
                )));
            }
            if let Some(slice) = chain::owning_slice(state, &item) {
                if slice.hold.is_some() {
                    return Err(LedgerError::InvalidTransition(format!(
                        "item {id} stays held while slice {0} is held: unhold {0}",
                        slice.id
                    )));
                }
            }
            if item
                .hold
                .as_ref()
                .is_some_and(|h| h.cause == HoldCause::AbandonedPrerequisite)
            {
                return Err(LedgerError::InvalidTransition(format!(
                    "item {id} waits on an abandoned prerequisite: supersede or abandon it"
                )));
            }
            if item
                .hold
                .as_ref()
                .is_some_and(|h| h.cause == HoldCause::Unclassified)
            {
                return Err(LedgerError::InvalidTransition(format!(
                    "item {id} has no zone or kind of work: supersede or abandon it"
                )));
            }
            if item
                .hold
                .as_ref()
                .is_some_and(|h| h.cause == HoldCause::RepairBound)
            {
                if let ItemDetails::Slice(sd) = &mut item.details {
                    sd.repair_rounds = 0;
                }
            }
            item.hold = None;
            if !pending {
                item.state = restored_non_held_state(state, &item);
            }
            item.updated_at = now;
            let mut upserts = BTreeMap::new();
            chain::store(state, &mut upserts, item.clone());
            if item.kind == ItemKind::Slice {
                chain::unhold_chain(state, &mut upserts, id, now);
            }
            if item.kind == ItemKind::Order {
                orders::enforce_holds(state, &mut upserts, now);
                // What was kept from being marked while the order's hold covered it.
                graph::settle_dependents(state, &mut upserts, now);
                chain::hold_unclassified(state, &mut upserts, now);
            }
            orders::close_finished(state, &mut upserts, now);
            let item = state.items[id].clone();
            Ok((
                StatePatch {
                    next_id: state.next_id,
                    upserts: upserts.into_values().collect(),
                },
                item,
            ))
        })
    }

    /// Supersede a `Slice` atomically with one or more named smaller slices.
    ///
    /// Every replacement slice is created in the same transaction, registered in the owning
    /// order's `commissioned_slices`, and substituted into any waiting dependent's prerequisites.
    pub fn supersede_slice(
        &self,
        slice_id: &str,
        replacements: &[NewSliceSpec],
        now: i64,
    ) -> Result<OutcomeResult, LedgerError> {
        if replacements.is_empty() {
            return Err(LedgerError::InvalidInput(
                "supersede_slice requires at least one named replacement slice".into(),
            ));
        }
        self.mutate(|state| {
            let mut slice = state
                .items
                .get(slice_id)
                .ok_or_else(|| LedgerError::NotFound(slice_id.to_string()))?
                .clone();
            if slice.kind != ItemKind::Slice {
                return Err(LedgerError::InvalidInput(format!(
                    "{slice_id} is a {}, not a slice",
                    slice.kind
                )));
            }
            if slice.state == ItemState::Terminal {
                return Err(LedgerError::InvalidTransition(format!(
                    "slice {slice_id} is already terminal"
                )));
            }

            let mut upserts: BTreeMap<String, WorkItem> = BTreeMap::new();
            let mut created = Vec::new();
            let mut created_ids = Vec::new();
            let mut simulated = state.clone();

            for spec in replacements {
                if spec.title.trim().is_empty() {
                    return Err(LedgerError::InvalidInput(
                        "replacement slice title must not be empty".into(),
                    ));
                }
                let new_id = allocate_id(&mut simulated, ItemKind::Slice, spec.id.as_deref())?;
                // Combine superseded slice's prerequisites with any spec prerequisites.
                let mut prereqs = Vec::new();
                let mut seen = HashSet::new();
                for p in slice.prerequisites.iter().chain(spec.prerequisites.iter()) {
                    if p == slice_id || p == &new_id {
                        return Err(LedgerError::CycleDetected(format!(
                            "replacement slice {new_id} cannot depend on {p}"
                        )));
                    }
                    prerequisite_slice(&simulated, p)?;
                    if seen.insert(p.clone()) {
                        prereqs.push(p.clone());
                    }
                }
                let all_met = prereqs.iter().all(|p| item_is_landed(&simulated, p));
                let child = WorkItem {
                    id: new_id.clone(),
                    kind: ItemKind::Slice,
                    repo: slice.repo.clone(),
                    state: if all_met {
                        ItemState::Ready
                    } else {
                        ItemState::Waiting
                    },
                    parent_id: Some(slice.id.clone()),
                    order_id: slice.order_id.clone(),
                    slice_id: Some(new_id.clone()),
                    prerequisites: prereqs,
                    lease: None,
                    last_lease: None,
                    hold: None,
                    outcome: None,
                    successor_ids: Vec::new(),
                    peak_kib: None,
                    abandoning: None,
                    created_at: now,
                    updated_at: now,
                    details: ItemDetails::Slice(SliceDetails {
                        title: spec.title.trim().to_string(),
                        brief: spec.brief.clone(),
                        failure_streak: 0,
                        current_tier: SourceTier::Standard,
                        active_work_id: None,
                        base_commit: match &slice.details {
                            ItemDetails::Slice(sd) => sd.base_commit.clone(),
                            _ => None,
                        },
                        latest_commit: None,
                        latest_ref: None,
                        superseded_by: Vec::new(),
                        // Left empty, they are taken from the slice that is replaced.
                        paths: Vec::new(),
                        may_rewrite: false,
                        replays: 0,
                        repairs: None,
                        landed_commit: None,
                        repair_rounds: 0,
                        zone: match &slice.details {
                            ItemDetails::Slice(sd) => sd.zone,
                            _ => None,
                        },
                        work_kind: match &slice.details {
                            ItemDetails::Slice(sd) => sd.work_kind,
                            _ => None,
                        },
                    }),
                };
                simulated.items.insert(child.id.clone(), child.clone());
                upserts.insert(child.id.clone(), child.clone());
                created_ids.push(child.id.clone());
                created.push(child);
            }

            // Register replacement slices in owning order.
            if let Some(oid) = &slice.order_id {
                if let Some(ord) = simulated.items.get(oid).cloned() {
                    let mut ord_mut = ord;
                    if let ItemDetails::Order(od) = &mut ord_mut.details {
                        for cid in &created_ids {
                            if !od.commissioned_slices.contains(cid) {
                                od.commissioned_slices.push(cid.clone());
                            }
                        }
                    }
                    ord_mut.updated_at = now;
                    simulated.items.insert(ord_mut.id.clone(), ord_mut.clone());
                    upserts.insert(ord_mut.id.clone(), ord_mut);
                }
            }

            // Rewrite any dependents waiting on `slice_id` to wait on `created_ids` instead.
            let dependent_ids: Vec<String> = simulated
                .items
                .values()
                .filter(|it| it.id != slice_id && it.prerequisites.iter().any(|p| p == slice_id))
                .map(|it| it.id.clone())
                .collect();
            for dep_id in dependent_ids {
                if let Some(mut dep) = simulated.items.get(&dep_id).cloned() {
                    let mut new_prereqs = Vec::new();
                    let mut seen = HashSet::new();
                    for p in &dep.prerequisites {
                        if p == slice_id {
                            for cid in &created_ids {
                                if seen.insert(cid.clone()) {
                                    new_prereqs.push(cid.clone());
                                }
                            }
                        } else if seen.insert(p.clone()) {
                            new_prereqs.push(p.clone());
                        }
                    }
                    dep.prerequisites = new_prereqs;
                    dep.updated_at = now;
                    simulated.items.insert(dep.id.clone(), dep.clone());
                    upserts.insert(dep.id.clone(), dep);
                }
            }

            // Mark the superseded slice terminal.
            slice.state = ItemState::Terminal;
            slice.lease = None;
            slice.hold = None;
            slice.outcome = Some(Outcome::Superseded {
                by: created_ids.clone(),
            });
            slice.successor_ids = created_ids.clone();
            slice.updated_at = now;
            if let ItemDetails::Slice(sd) = &mut slice.details {
                sd.active_work_id = None;
                sd.superseded_by = created_ids;
            }
            chain::store(&mut simulated, &mut upserts, slice.clone());
            let by = slice.successor_ids.clone();
            orders::take_over(&mut simulated, &mut upserts, &slice, &by, now)?;
            chain::drop_chain(&mut simulated, &mut upserts, slice_id, now);
            graph::settle_dependents(&mut simulated, &mut upserts, now);
            graph::no_cycle(&simulated)?;
            orders::enforce_holds(&mut simulated, &mut upserts, now);
            orders::close_finished(&mut simulated, &mut upserts, now);

            state.next_id = simulated.next_id;
            Ok((
                StatePatch {
                    next_id: simulated.next_id,
                    upserts: upserts.into_values().collect(),
                },
                OutcomeResult {
                    item: slice,
                    rule_id: "slice-superseded",
                    created,
                    released: Vec::new(),
                    landed_slice: None,
                    bound_reached: None,
                    notices: Vec::new(),
                },
            ))
        })
    }

    /// Record a terminal [`Outcome`] on `id`, atomically creating its successor(s) per
    /// [`SUCCESSOR_TABLE`] and releasing any waiting dependents on landing.
    pub fn record_outcome(
        &self,
        id: &str,
        outcome: Outcome,
        now: i64,
    ) -> Result<OutcomeResult, LedgerError> {
        self.record_outcome_with_peak(id, outcome, None, now)
    }

    /// Give `id` up: at once where none of its jobs runs, and otherwise noted on it, so that
    /// nothing more of it is started and what runs is ended before the end is written.
    pub fn request_abandon(
        &self,
        id: &str,
        reason: &str,
        by: &str,
        now: i64,
    ) -> Result<Abandonment, LedgerError> {
        let bound = self.repair_bound;
        let outcome = Outcome::Abandoned {
            reason: reason.to_string(),
            by: by.to_string(),
        };
        self.mutate(|state| {
            let mut item = state
                .items
                .get(id)
                .ok_or_else(|| LedgerError::NotFound(id.to_string()))?
                .clone();
            classify_outcome(&item, &outcome)?;
            let running: Vec<String> = state
                .items
                .values()
                .filter(|it| job_runs(it) && is_under(state, it, id))
                .map(|it| it.id.clone())
                .collect();
            // A landing that is still open may have published: the dispatcher asks first.
            let unasked = state.items.values().any(|it| {
                it.kind == ItemKind::Landing
                    && it.state != ItemState::Terminal
                    && is_under(state, it, id)
            });
            if running.is_empty() && !unasked || item.state == ItemState::Terminal {
                let (patch, result) =
                    apply_outcome_atomic(state, bound, id, outcome.clone(), None, now)?;
                return Ok((patch, Abandonment::Written(Box::new(result))));
            }
            item.abandoning = Some(AbandonRequest {
                reason: reason.to_string(),
                by: by.to_string(),
                since: now,
            });
            item.updated_at = now;
            Ok((
                StatePatch {
                    next_id: state.next_id,
                    upserts: vec![item],
                },
                Abandonment::Noted(running),
            ))
        })
    }

    /// Like [`Ledger::record_outcome`], also storing the job's measured cgroup peak (`peak_kib`)
    /// on the item in the same atomic transaction so future runs of that kind use the updated
    /// allowance.
    pub fn record_outcome_with_peak(
        &self,
        id: &str,
        outcome: Outcome,
        peak_kib: Option<u64>,
        now: i64,
    ) -> Result<OutcomeResult, LedgerError> {
        let bound = self.repair_bound;
        self.mutate(|state| apply_outcome_atomic(state, bound, id, outcome, peak_kib, now))
    }

    /// [`Ledger::record_outcome`] for what somebody outside the engine says about an item. What
    /// a job comes to is taken only from whoever holds its lease, looked at in the same write.
    /// Giving something up is a decision and needs no lease, and neither does what is said about
    /// a slice or an order that nobody holds: they are nobody's job.
    pub fn record_reported(
        &self,
        id: &str,
        holder: Option<&str>,
        outcome: Outcome,
        now: i64,
    ) -> Result<OutcomeResult, LedgerError> {
        let bound = self.repair_bound;
        self.mutate(|state| {
            if let Some(item) = state.items.get(id) {
                if !matches!(outcome, Outcome::Abandoned { .. }) {
                    reported_by_holder(item, holder)?;
                }
            }
            apply_outcome_atomic(state, bound, id, outcome, None, now)
        })
    }

    /// [`Ledger::record_outcome_with_peak`] for what the engine's own builder made. Only what it
    /// made from the target's main, or on top of commits that were its own already, may be
    /// rewritten later; a commit recorded any other way never is.
    pub fn record_built(
        &self,
        id: &str,
        outcome: Outcome,
        peak_kib: Option<u64>,
        now: i64,
    ) -> Result<OutcomeResult, LedgerError> {
        self.built(id, None, outcome, peak_kib, now)
    }

    /// [`Ledger::record_built`] for the commit a worker of our own hands in: only from the holder
    /// of the lease, looked at in the same write.
    pub fn record_handed_in(
        &self,
        id: &str,
        holder: &str,
        outcome: Outcome,
        now: i64,
    ) -> Result<OutcomeResult, LedgerError> {
        self.built(id, Some(holder), outcome, None, now)
    }

    fn built(
        &self,
        id: &str,
        holder: Option<&str>,
        outcome: Outcome,
        peak_kib: Option<u64>,
        now: i64,
    ) -> Result<OutcomeResult, LedgerError> {
        let bound = self.repair_bound;
        self.mutate(|state| {
            if let (Some(holder), Some(item)) = (holder, state.items.get(id)) {
                reported_by_holder(item, Some(holder))?;
            }
            let ours = state.items.get(id).and_then(|item| {
                let ItemDetails::Attempt(attempt) = &item.details else {
                    return None;
                };
                let slice = state.items.get(item.slice_id.as_deref()?)?;
                let was = matches!(&slice.details, ItemDetails::Slice(sd) if sd.may_rewrite);
                (attempt.start_commit.is_none() || was).then(|| slice.id.clone())
            });
            let (mut patch, result) =
                apply_outcome_atomic(state, bound, id, outcome, peak_kib, now)?;
            if let (Some(slice_id), Some(Outcome::Passed { .. })) = (ours, &result.item.outcome) {
                for item in patch.upserts.iter_mut().filter(|i| i.id == slice_id) {
                    if let ItemDetails::Slice(sd) = &mut item.details {
                        sd.may_rewrite = true;
                    }
                }
            }
            Ok((patch, result))
        })
    }

    /// Test-only helper (used by crash-recovery integration tests) that persists ONLY a
    /// terminal outcome without its successor, simulating a process killed between recording
    /// an outcome and creating its successor. Calling [`Ledger::reconcile`] after restart
    /// must create exactly one successor.
    #[doc(hidden)]
    pub fn persist_outcome_only_for_crash_test(
        &self,
        id: &str,
        outcome: Outcome,
        now: i64,
    ) -> Result<WorkItem, LedgerError> {
        self.mutate(|state| {
            let mut item = state
                .items
                .get(id)
                .ok_or_else(|| LedgerError::NotFound(id.to_string()))?
                .clone();
            if item.state == ItemState::Terminal {
                return Err(LedgerError::InvalidTransition(format!(
                    "item {id} is already terminal"
                )));
            }
            let _trigger = classify_outcome(&item, &outcome)?;
            apply_outcome_fields_to_item(&mut item, &outcome, now);
            Ok((
                StatePatch {
                    next_id: state.next_id,
                    upserts: vec![item.clone()],
                },
                item,
            ))
        })
    }

    /// Reconcile the ledger on startup or periodically:
    /// 1. Expired leases return to `Ready` (or `Waiting`).
    /// 2. Running items whose OS process is gone (or from another boot) return to `Ready`.
    /// 3. Landings with `Outcome::Landed` ensure their owning `Slice` is `Landed`.
    /// 4. Terminal items missing a required successor get exactly one successor created.
    /// 5. Waiting items whose prerequisites are all `Landed` are released to `Ready`.
    pub fn reconcile(&self, now: i64) -> Result<ReconcileReport, LedgerError> {
        let boot = current_boot_id(&self.proc_root);
        let proc_root = self.proc_root.clone();
        let repair_bound = self.repair_bound;

        let _lock = acquire_write_lock(&self.dir)?;
        let loaded = load_store(&self.dir)?;
        let mut state = loaded.state;
        let mut upserts: BTreeMap<String, WorkItem> = BTreeMap::new();
        let mut report = ReconcileReport::default();

        // 1 & 2: Expired leases and dead processes.
        let running_ids: Vec<String> = state
            .items
            .values()
            .filter(|it| it.state == ItemState::Running)
            .map(|it| it.id.clone())
            .collect();
        for rid in running_ids {
            let Some(mut item) = state.items.get(&rid).cloned() else {
                continue;
            };
            let (expired, dead) = match &item.lease {
                None => (true, false),
                Some(l) => {
                    let alive = lease_process_alive(&proc_root, &boot, l);
                    // Time alone, which a clock jump moves, never takes a lease from its process.
                    let exp = l.expires_at <= now && !lease_process_proven(&boot, l, alive);
                    (exp, !alive)
                }
            };
            if expired || dead {
                chain::settle(&state, &mut item, now);
                if dead && !expired {
                    report.reclaimed_dead_pid.push(item.id.clone());
                } else {
                    report.reclaimed_expired.push(item.id.clone());
                }
                state.items.insert(item.id.clone(), item.clone());
                upserts.insert(item.id.clone(), item);
            }
        }

        // 3: Ensure any landed `Landing` has marked its owning `Slice` landed.
        let landed_landings: Vec<(String, String)> = state
            .items
            .values()
            .filter(|it| it.kind == ItemKind::Landing)
            .filter_map(|it| match (&it.slice_id, &it.outcome) {
                (Some(sid), Some(Outcome::Landed { commit_id })) => {
                    Some((sid.clone(), commit_id.clone()))
                }
                _ => None,
            })
            .collect();
        for (sid, commit_id) in landed_landings {
            if let Some(mut slice) = state.items.get(&sid).cloned() {
                if can_still_land(&slice) {
                    slice.state = ItemState::Terminal;
                    slice.lease = None;
                    slice.hold = None;
                    slice.outcome = Some(Outcome::Landed {
                        commit_id: commit_id.clone(),
                    });
                    slice.updated_at = now;
                    if let ItemDetails::Slice(sd) = &mut slice.details {
                        sd.active_work_id = None;
                        sd.latest_commit = Some(commit_id);
                    }
                    report.landed_slices.push(slice.id.clone());
                    state.items.insert(slice.id.clone(), slice.clone());
                    upserts.insert(slice.id.clone(), slice);
                } else if record_late_landing(&mut slice, &commit_id, now) {
                    state.items.insert(slice.id.clone(), slice.clone());
                    upserts.insert(slice.id.clone(), slice);
                }
            }
        }

        // 4: Repair any terminal item whose outcome requires a successor but has none yet.
        let terminal_ids: Vec<String> = state
            .items
            .values()
            .filter(|it| it.state == ItemState::Terminal && it.successor_ids.is_empty())
            .map(|it| it.id.clone())
            .collect();
        for tid in terminal_ids {
            let Some(mut item) = state.items.get(&tid).cloned() else {
                continue;
            };
            let Some(outcome) = item.outcome.clone() else {
                continue;
            };
            let Ok(trigger) = classify_outcome(&item, &outcome) else {
                continue;
            };
            let Some(rule) = lookup_rule(item.kind, trigger) else {
                continue;
            };
            if !rule.action.creates_successor()
                || rule.action == SuccessorAction::SupersededByNamedSlices
            {
                continue;
            }
            // Check if a successor pointing to this parent already exists (idempotency!).
            let existing_children: Vec<String> = state
                .items
                .values()
                .filter(|c| c.parent_id.as_deref() == Some(item.id.as_str()))
                .map(|c| c.id.clone())
                .collect();
            if !existing_children.is_empty() {
                item.successor_ids = existing_children;
                item.updated_at = now;
                state.items.insert(item.id.clone(), item.clone());
                upserts.insert(item.id.clone(), item);
                continue;
            }
            if let Some(succ_kind) = rule.action.successor_kind() {
                let new_id = allocate_id(&mut state, succ_kind, None)?;
                let next_att = next_attempt_number(&state, item.slice_id.as_deref());
                if let Some(mut succ) =
                    build_single_successor(rule, &item, &outcome, new_id, now, next_att)
                {
                    graph::complete_successor(&state, &mut succ);
                    item.successor_ids.push(succ.id.clone());
                    item.updated_at = now;
                    report.created_missing_successors.push(succ.id.clone());
                    update_slice_and_order_for_successor(
                        &mut state,
                        &mut upserts,
                        rule.action,
                        &item,
                        &succ,
                        now,
                    );
                    if let Some(sid) = item.slice_id.as_deref() {
                        if rule.action.is_repair_round() {
                            let last = format!("{} on {}", outcome.label(), item.id);
                            bounds::count_round(
                                &mut state,
                                &mut upserts,
                                repair_bound,
                                sid,
                                &last,
                                now,
                            );
                        }
                    }
                    if chain::owning_slice(&state, &succ).is_some_and(|s| s.hold.is_some()) {
                        chain::settle(&state, &mut succ, now);
                    }
                    state.items.insert(succ.id.clone(), succ.clone());
                    upserts.insert(succ.id.clone(), succ);
                    state.items.insert(item.id.clone(), item.clone());
                    upserts.insert(item.id.clone(), item);
                }
            }
        }

        // 4a: Nothing of a dropped slice stays behind.
        let dropped: Vec<String> = state
            .items
            .values()
            .filter(|it| chain::dropped(it).is_some())
            .map(|it| it.id.clone())
            .collect();
        for sid in dropped {
            chain::drop_chain(&mut state, &mut upserts, &sid, now);
        }

        // 4b: Nothing waits for what was abandoned or replaced.
        graph::settle_dependents(&mut state, &mut upserts, now);

        chain::hold_unclassified(&mut state, &mut upserts, now);
        orders::enforce_holds(&mut state, &mut upserts, now);

        // 4c: An order with a complete plan and nothing left to land is done.
        orders::close_finished(&mut state, &mut upserts, now);

        // 4d: A slice must not wait on work that ended without a successor.
        let slice_ids: Vec<String> = state
            .items
            .values()
            .filter(|it| it.kind == ItemKind::Slice && it.state != ItemState::Terminal)
            .map(|it| it.id.clone())
            .collect();
        for sid in slice_ids {
            if chain::release_ended_work(&mut state, &mut upserts, &sid, now) {
                report.released_waiting.push(sid);
            }
        }

        // 5: Release any `Waiting` item whose prerequisites are all landed and has no active child.
        let waiting_ids: Vec<String> = state
            .items
            .values()
            .filter(|it| it.state == ItemState::Waiting)
            .map(|it| it.id.clone())
            .collect();
        for wid in waiting_ids {
            let Some(mut item) = state.items.get(&wid).cloned() else {
                continue;
            };
            let has_active_child = match &item.details {
                ItemDetails::Slice(sd) => sd.active_work_id.as_ref().is_some_and(|cid| {
                    state
                        .items
                        .get(cid)
                        .is_some_and(|c| c.state != ItemState::Terminal)
                }),
                _ => false,
            };
            if !has_active_child
                && item
                    .prerequisites
                    .iter()
                    .all(|pid| item_is_landed(&state, pid))
            {
                item.state = ItemState::Ready;
                item.updated_at = now;
                report.released_waiting.push(item.id.clone());
                state.items.insert(item.id.clone(), item.clone());
                upserts.insert(item.id.clone(), item);
            }
        }

        if !upserts.is_empty() {
            let patch = StatePatch {
                next_id: state.next_id,
                upserts: upserts.into_values().collect(),
            };
            let next_seq = state.seq + 1;
            append_patch_locked(&self.dir, next_seq, &patch, loaded.repair_truncate_to)?;
            state.seq = next_seq;
            if loaded.log_entries_applied + 1 >= self.compact_threshold {
                self.compact_after_append(&state);
            }
        }

        Ok(report)
    }

    /// Force snapshot compaction and WAL truncation under the writer lock.
    pub fn compact(&self) -> Result<(), LedgerError> {
        let _lock = acquire_write_lock(&self.dir)?;
        let loaded = load_store(&self.dir)?;
        compact_locked(&self.dir, &loaded.state)
    }

    /// Helper: execute one atomic read-modify-write under `ledger.lock`.
    fn mutate<T, F>(&self, f: F) -> Result<T, LedgerError>
    where
        F: FnOnce(&mut LedgerState) -> Result<(StatePatch, T), LedgerError>,
    {
        let _lock = acquire_write_lock(&self.dir)?;
        let loaded = load_store(&self.dir)?;
        let mut state = loaded.state;
        state.tag = store::id_tag(&self.dir)?;
        let (patch, result) = f(&mut state)?;
        if !patch.upserts.is_empty() {
            let next_seq = state.seq + 1;
            append_patch_locked(&self.dir, next_seq, &patch, loaded.repair_truncate_to)?;
            apply_patch(&mut state, &patch);
            state.seq = next_seq;
            if loaded.log_entries_applied + 1 >= self.compact_threshold {
                self.compact_after_append(&state);
            }
        }
        Ok(result)
    }

    /// Compaction that follows a durable append. Its failure must not fail the write: a caller told
    /// "error" would repeat it and create a duplicate. The log keeps every record until a later
    /// compaction succeeds.
    fn compact_after_append(&self, state: &LedgerState) {
        if let Err(e) = compact_locked(&self.dir, state) {
            eprintln!("cida ledger: compaction failed, the write is kept: {e}");
        }
    }
}

fn apply_outcome_atomic(
    state: &mut LedgerState,
    repair_bound: u32,
    id: &str,
    outcome: Outcome,
    peak_kib: Option<u64>,
    now: i64,
) -> Result<(StatePatch, OutcomeResult), LedgerError> {
    let existing = state
        .items
        .get(id)
        .ok_or_else(|| LedgerError::NotFound(id.to_string()))?
        .clone();

    let outcome = match outcome {
        Outcome::Passed {
            commit_id,
            commit_ref,
            base_commit,
            builder,
            builder_maker,
            builder_session,
            peak_kib,
        } if commit_ref.trim().is_empty() => Outcome::Passed {
            commit_id,
            commit_ref: format!("refs/cida/attempts/{}", existing.id),
            base_commit,
            builder,
            builder_maker,
            builder_session,
            peak_kib,
        },
        other => other,
    };

    if let (
        ItemDetails::Review(review),
        Outcome::Land {
            reviewer,
            reviewer_kind,
            reviewer_maker,
            ..
        }
        | Outcome::Fix {
            reviewer,
            reviewer_kind,
            reviewer_maker,
            ..
        },
    ) = (&existing.details, &outcome)
    {
        if *reviewer_kind == ReviewerKind::Person {
            if let Some(why) = not_proven_another(state, &existing, reviewer.trim()) {
                return Err(LedgerError::InvalidInput(why));
            }
        } else if order_requires_other_maker(state, existing.order_id.as_deref()) {
            // Critical work (a setting of its order) still demands a reviewer of another maker.
            if let Some(maker) = unproven_maker(review, reviewer_maker) {
                return Err(LedgerError::SameMakerReview {
                    builder_maker: maker.to_string(),
                    reviewer_maker: reviewer_maker.clone(),
                });
            }
        }
    }

    // Only our own builders' commits are ever rewritten.
    if matches!(outcome, Outcome::Replayed { .. })
        && !chain::owning_slice(state, &existing)
            .is_some_and(|s| matches!(&s.details, ItemDetails::Slice(sd) if sd.may_rewrite))
    {
        return Err(LedgerError::InvalidTransition(format!(
            "{id}: the commits of its slice are not ours to rewrite"
        )));
    }

    let trigger = classify_outcome(&existing, &outcome)?;
    let rule = lookup_rule(existing.kind, trigger).ok_or_else(|| {
        LedgerError::InvalidTransition(format!(
            "no successor rule for ({}, {:?})",
            existing.kind, trigger
        ))
    })?;

    // Idempotent replay of the exact same outcome after a crash returns existing successors.
    if existing.state == ItemState::Terminal {
        if existing.outcome.as_ref() == Some(&outcome)
            && (!rule.action.creates_successor() || !existing.successor_ids.is_empty())
        {
            let created: Vec<WorkItem> = existing
                .successor_ids
                .iter()
                .filter_map(|sid| state.items.get(sid).cloned())
                .collect();
            return Ok((
                StatePatch {
                    next_id: state.next_id,
                    upserts: Vec::new(),
                },
                OutcomeResult {
                    item: existing,
                    rule_id: rule.id,
                    created,
                    released: Vec::new(),
                    landed_slice: None,
                    bound_reached: None,
                    notices: Vec::new(),
                },
            ));
        }
        return Err(LedgerError::InvalidTransition(format!(
            "item {id} is already terminal ({})",
            existing
                .outcome
                .as_ref()
                .map(Outcome::label)
                .unwrap_or("unknown")
        )));
    }

    // A slice whose chain is still under way lands by its landing, after review and check.
    if existing.kind == ItemKind::Slice && outcome.is_landed() {
        if let Some(open) = chain::open_work(state, &existing) {
            return Err(LedgerError::InvalidTransition(format!(
                "slice {id} cannot be marked landed: {} {} is still open",
                open.kind, open.id
            )));
        }
    }

    // Order completion guard: plan must be empty AND every commissioned slice resolved.
    if existing.kind == ItemKind::Order && matches!(outcome, Outcome::Done) {
        let blockers = compute_order_blockers(state, &existing);
        if !blockers.plan_empty || !blockers.unlanded_slices.is_empty() {
            return Err(LedgerError::OrderNotComplete {
                order_id: existing.id.clone(),
                plan_empty: blockers.plan_empty,
                unlanded_slices: blockers.unlanded_slices,
            });
        }
    }

    // For `Outcome::Superseded`, verify every named replacement slice already exists in the ledger
    // (callers creating new replacement slices atomically should use `supersede_slice`).
    if let Outcome::Superseded { by } = &outcome {
        for sid in by {
            let Some(rep) = state.items.get(sid) else {
                return Err(LedgerError::NotFound(format!("replacement slice {sid}")));
            };
            if rep.kind != ItemKind::Slice {
                return Err(LedgerError::InvalidInput(format!(
                    "replacement {sid} is a {}, not a slice",
                    rep.kind
                )));
            }
            if sid == id {
                return Err(LedgerError::CycleDetected(format!(
                    "slice {id} cannot supersede itself"
                )));
            }
        }
    }

    let mut simulated = state.clone();
    let mut upserts: BTreeMap<String, WorkItem> = BTreeMap::new();
    // A hold on the item applies to whatever follows it.
    let pending_hold = existing.hold.clone();
    let stopped_run = pending_hold
        .clone()
        .filter(|_| existing.state == ItemState::Running);
    let mut item = existing;
    apply_outcome_fields_to_item(&mut item, &outcome, now);
    if matches!(outcome, Outcome::Abandoned { .. }) {
        item.abandoning = None;
    }
    if let Some(pk) = peak_kib.filter(|&k| k > 0) {
        item.peak_kib = Some(item.peak_kib.map_or(pk, |old| old.max(pk)));
        if let ItemDetails::Attempt(a) = &mut item.details {
            a.peak_kib = Some(a.peak_kib.map_or(pk, |old| old.max(pk)));
        }
    }
    let outcome = item.outcome.clone().unwrap_or(outcome);

    let mut created = Vec::new();
    let mut released = Vec::new();
    let mut landed_slice = None;
    let mut bound_reached = None;
    let mut notices = Vec::new();

    match rule.action {
        SuccessorAction::TerminalNoSuccessor => {}
        SuccessorAction::ReleaseDependents => {
            simulated.items.insert(item.id.clone(), item.clone());
            released = release_waiting_dependents(&mut simulated, &mut upserts, &item.id, now);
        }
        SuccessorAction::LandSliceAndReleaseDependents => {
            let commit_id = match &outcome {
                Outcome::Landed { commit_id } => commit_id.clone(),
                _ => String::new(),
            };
            simulated.items.insert(item.id.clone(), item.clone());
            if let Some(sid) = item.slice_id.clone() {
                if let Some(mut slice) = simulated.items.get(&sid).cloned() {
                    if can_still_land(&slice) {
                        // Also one that was given up and not yet written as ended.
                        if matches!(slice.outcome, Some(Outcome::Abandoned { .. }))
                            || abandoning(&simulated, &slice).is_some()
                        {
                            slice.abandoning = None;
                            notices.push(Notice {
                                event: "landed_after_abandon",
                                slice_id: slice.id.clone(),
                                repo: slice.repo.clone(),
                                reason: format!(
                                    "slice {} was abandoned, but {commit_id} landed and is on main",
                                    slice.id
                                ),
                            });
                        }
                        slice.state = ItemState::Terminal;
                        slice.lease = None;
                        slice.hold = None;
                        slice.outcome = Some(Outcome::Landed {
                            commit_id: commit_id.clone(),
                        });
                        slice.updated_at = now;
                        if let ItemDetails::Slice(sd) = &mut slice.details {
                            sd.active_work_id = None;
                            sd.latest_commit = Some(commit_id);
                        }
                        simulated.items.insert(slice.id.clone(), slice.clone());
                        upserts.insert(slice.id.clone(), slice);
                    } else if record_late_landing(&mut slice, &commit_id, now) {
                        notices.push(Notice {
                            event: "landed_after_supersede",
                            slice_id: slice.id.clone(),
                            repo: slice.repo.clone(),
                            reason: format!(
                                "slice {} was superseded, but {commit_id} landed and is on main",
                                slice.id
                            ),
                        });
                        simulated.items.insert(slice.id.clone(), slice.clone());
                        upserts.insert(slice.id.clone(), slice);
                    }
                    landed_slice = Some(sid.clone());
                    released = release_waiting_dependents(&mut simulated, &mut upserts, &sid, now);
                }
            }
        }
        SuccessorAction::SupersededByNamedSlices => {
            if let Outcome::Superseded { by } = &outcome {
                item.successor_ids = by.clone();
                if let ItemDetails::Slice(sd) = &mut item.details {
                    sd.active_work_id = None;
                    sd.superseded_by = by.clone();
                }
                for sid in by {
                    if let Some(rep) = simulated.items.get(sid).cloned() {
                        created.push(rep);
                    }
                }
            }
        }
        _ => {
            if let Some(succ_kind) = rule.action.successor_kind() {
                let new_id = allocate_id(&mut simulated, succ_kind, None)?;
                let next_att = next_attempt_number(&simulated, item.slice_id.as_deref());
                let mut succ = build_single_successor(rule, &item, &outcome, new_id, now, next_att)
                    .ok_or_else(|| {
                        LedgerError::InvalidTransition(format!(
                            "rule '{}' failed to construct successor for {}",
                            rule.id, item.id
                        ))
                    })?;
                item.successor_ids.push(succ.id.clone());
                graph::complete_successor(&simulated, &mut succ);
                if let Some(hold) = &pending_hold {
                    succ.state = ItemState::Held;
                    succ.hold = Some(hold.clone());
                }
                update_slice_and_order_for_successor(
                    &mut simulated,
                    &mut upserts,
                    rule.action,
                    &item,
                    &succ,
                    now,
                );
                if rule.action.is_repair_round() {
                    if let Some(sid) = &item.slice_id {
                        let last = format!("{} on {}", outcome.label(), item.id);
                        bound_reached = bounds::count_round(
                            &mut simulated,
                            &mut upserts,
                            repair_bound,
                            sid,
                            &last,
                            now,
                        );
                    }
                }
                if rule.action == SuccessorAction::RetryLanding {
                    notices.extend(landing_unreachable(&simulated, &item));
                }
                // The slice may be held or dropped by now; its successor goes with it.
                if chain::owning_slice(&simulated, &succ)
                    .is_some_and(|s| s.hold.is_some() || chain::dropped(s).is_some())
                {
                    chain::settle(&simulated, &mut succ, now);
                }
                simulated.items.insert(succ.id.clone(), succ.clone());
                upserts.insert(succ.id.clone(), succ.clone());
                created.push(succ);
            }
        }
    }

    // Persist attempt commit metadata onto its owning slice as well.
    if let Outcome::Replayed { commit_id, .. } = &outcome {
        let slice = item
            .slice_id
            .as_deref()
            .and_then(|s| simulated.items.get(s));
        if let Some(mut slice) = slice.cloned() {
            if let ItemDetails::Slice(sd) = &mut slice.details {
                sd.latest_commit = Some(commit_id.clone());
                sd.latest_ref = None;
                sd.replays = sd.replays.saturating_add(1);
            }
            slice.updated_at = now;
            simulated.items.insert(slice.id.clone(), slice.clone());
            upserts.insert(slice.id.clone(), slice);
        }
    }
    if item.kind == ItemKind::Attempt {
        if let Outcome::Passed {
            commit_id,
            commit_ref,
            ..
        } = &outcome
        {
            if let Some(sid) = &item.slice_id {
                if let Some(mut slice) = simulated.items.get(sid).cloned() {
                    if let ItemDetails::Slice(sd) = &mut slice.details {
                        sd.latest_commit = Some(commit_id.clone());
                        sd.latest_ref = Some(commit_ref.clone());
                        // Whoever recorded this may have written the commit by hand.
                        sd.may_rewrite = false;
                    }
                    slice.updated_at = now;
                    simulated.items.insert(slice.id.clone(), slice.clone());
                    upserts.insert(slice.id.clone(), slice);
                }
            }
        }
    }

    upserts.insert(item.id.clone(), item.clone());
    if item.kind == ItemKind::Slice {
        simulated.items.insert(item.id.clone(), item.clone());
        if let Outcome::Superseded { by } = &outcome {
            orders::take_over(&mut simulated, &mut upserts, &item, by, now)?;
        }
        chain::drop_chain(&mut simulated, &mut upserts, &item.id, now);
    }
    if let (ItemKind::Order, Outcome::Abandoned { reason, by }) = (item.kind, &outcome) {
        simulated.items.insert(item.id.clone(), item.clone());
        orders::abandon_below(&mut simulated, &mut upserts, &item, reason, by, now);
    }
    if matches!(item.kind, ItemKind::Slice | ItemKind::Order) || landed_slice.is_some() {
        simulated.items.insert(item.id.clone(), item.clone());
        graph::settle_dependents(&mut simulated, &mut upserts, now);
        graph::no_cycle(&simulated)?;
        orders::enforce_holds(&mut simulated, &mut upserts, now);
        orders::close_finished(&mut simulated, &mut upserts, now);
    }
    if matches!(outcome, Outcome::Abandoned { .. }) && item.kind != ItemKind::Slice {
        if let Some(sid) = &item.slice_id {
            simulated.items.insert(item.id.clone(), item.clone());
            // Starting over is a round too: an executor that keeps giving up must not loop.
            if chain::release_ended_work(&mut simulated, &mut upserts, sid, now) {
                // A stop order on the run that gave up stays with its slice.
                let slice = simulated.items.get(sid).filter(|s| s.hold.is_none());
                if let (Some(hold), Some(mut slice)) = (stopped_run, slice.cloned()) {
                    slice.state = ItemState::Held;
                    slice.hold = Some(hold);
                    slice.updated_at = now;
                    chain::store(&mut simulated, &mut upserts, slice);
                }
                let last = format!("abandoned on {}", item.id);
                bound_reached = bounds::count_round(
                    &mut simulated,
                    &mut upserts,
                    repair_bound,
                    sid,
                    &last,
                    now,
                );
            }
        }
    }
    state.next_id = simulated.next_id;

    Ok((
        StatePatch {
            next_id: simulated.next_id,
            upserts: upserts.into_values().collect(),
        },
        OutcomeResult {
            item,
            rule_id: rule.id,
            created,
            released,
            landed_slice,
            bound_reached,
            notices,
        },
    ))
}

/// The notice that a slice's landing cannot reach its target, raised when that begins: the
/// landing before this one did not fail the same way.
fn landing_unreachable(state: &LedgerState, landing: &WorkItem) -> Option<Notice> {
    let before = landing.parent_id.as_ref().and_then(|p| state.items.get(p));
    if before.is_some_and(|b| {
        matches!(
            b.outcome,
            Some(Outcome::Refused {
                reason: RefusalReason::Transport,
                ..
            })
        )
    }) {
        return None;
    }
    let slice = chain::owning_slice(state, landing).filter(|s| chain::dropped(s).is_none())?;
    Some(Notice {
        event: "landing_unreachable",
        slice_id: slice.id.clone(),
        repo: slice.repo.clone(),
        reason: format!(
            "landing {} cannot reach its target; it is retried with growing waits until it does",
            landing.id
        ),
    })
}

/// Keep on a superseded slice the commit its landing still got onto main. Whether it was news.
fn record_late_landing(slice: &mut WorkItem, commit_id: &str, now: i64) -> bool {
    if !matches!(slice.outcome, Some(Outcome::Superseded { .. })) {
        return false;
    }
    let ItemDetails::Slice(sd) = &mut slice.details else {
        return false;
    };
    if sd.landed_commit.as_deref() == Some(commit_id) {
        return false;
    }
    sd.landed_commit = Some(commit_id.to_string());
    slice.updated_at = now;
    true
}

/// Whether `holder` may say what `item` came to.
fn reported_by_holder(item: &WorkItem, holder: Option<&str>) -> Result<(), LedgerError> {
    // What ended already is told again by whoever lost the first answer: nothing changes by it.
    if item.state == ItemState::Terminal {
        return Ok(());
    }
    match &item.lease {
        Some(lease) if item.state == ItemState::Running => match holder {
            Some(holder) if holder.trim() == lease.holder => Ok(()),
            _ => Err(LedgerError::LeaseMismatch {
                id: item.id.clone(),
                expected: lease.holder.clone(),
                actual: holder.unwrap_or("nobody").to_string(),
            }),
        },
        _ if matches!(item.kind, ItemKind::Slice | ItemKind::Order) => Ok(()),
        _ => Err(LedgerError::InvalidTransition(format!(
            "{} is not leased: its outcome is taken from the holder of its lease only \
             (`cida ledger lease` takes it)",
            item.id
        ))),
    }
}

/// Refuse to take a lease from another holder whose process lives. One whose process is gone is
/// left over from a dispatcher that died, also between two of its writes.
fn others_lease(
    proc_root: &Path,
    boot_id: &str,
    item: &WorkItem,
    holder: &str,
) -> Result<(), LedgerError> {
    match &item.lease {
        Some(lease) if lease.holder != holder && lease_process_alive(proc_root, boot_id, lease) => {
            Err(LedgerError::LeaseMismatch {
                id: item.id.clone(),
                expected: lease.holder.clone(),
                actual: holder.to_string(),
            })
        }
        _ => Ok(()),
    }
}

/// Only a slice ever lands, so only a slice can be waited for.
fn prerequisite_slice(state: &LedgerState, id: &str) -> Result<(), LedgerError> {
    match state.items.get(id) {
        None => Err(LedgerError::NotFound(format!("prerequisite {id}"))),
        Some(item) if item.kind != ItemKind::Slice => Err(LedgerError::InvalidInput(format!(
            "prerequisite {id} is a {}, not a slice",
            item.kind
        ))),
        Some(_) => Ok(()),
    }
}

/// A landing that succeeded is a fact: it also lands a slice abandoned while it ran.
fn can_still_land(slice: &WorkItem) -> bool {
    slice.state != ItemState::Terminal || matches!(slice.outcome, Some(Outcome::Abandoned { .. }))
}

fn apply_outcome_fields_to_item(item: &mut WorkItem, outcome: &Outcome, now: i64) {
    item.state = ItemState::Terminal;
    item.lease = None;
    item.hold = None;
    item.updated_at = now;

    match (&mut item.details, outcome) {
        (
            ItemDetails::Attempt(ad),
            Outcome::Passed {
                commit_id,
                commit_ref,
                base_commit,
                builder,
                builder_maker,
                peak_kib,
                ..
            },
        ) => {
            if base_commit.is_some() {
                ad.base_commit = base_commit.clone();
            }
            ad.commit_id = Some(commit_id.clone());
            ad.commit_ref = Some(if commit_ref.trim().is_empty() {
                format!("refs/cida/attempts/{}", item.id)
            } else {
                commit_ref.clone()
            });
            if builder.is_some() {
                ad.builder = builder.clone();
            }
            if builder_maker.is_some() {
                ad.builder_maker = builder_maker.clone();
            }
            if let Some(pk) = *peak_kib {
                ad.peak_kib = Some(pk);
                if pk > 0 {
                    item.peak_kib = Some(item.peak_kib.map_or(pk, |old| old.max(pk)));
                }
            }
        }
        (
            ItemDetails::Review(rd),
            Outcome::Land {
                reviewer,
                reviewer_maker,
                ..
            },
        )
        | (
            ItemDetails::Review(rd),
            Outcome::Fix {
                reviewer,
                reviewer_maker,
                ..
            },
        ) => {
            rd.reviewer = Some(reviewer.clone());
            rd.reviewer_maker = Some(reviewer_maker.clone()).filter(|m| !m.is_empty());
        }
        _ => {}
    }

    // Normalize empty commit_ref in stored Outcome::Passed as well so it is always explicit.
    let normalized = match outcome {
        Outcome::Passed {
            commit_id,
            commit_ref,
            base_commit,
            builder,
            builder_maker,
            builder_session,
            peak_kib,
        } if commit_ref.trim().is_empty() => Outcome::Passed {
            commit_id: commit_id.clone(),
            commit_ref: format!("refs/cida/attempts/{}", item.id),
            base_commit: base_commit.clone(),
            builder: builder.clone(),
            builder_maker: builder_maker.clone(),
            builder_session: builder_session.clone(),
            peak_kib: *peak_kib,
        },
        other => other.clone(),
    };
    item.outcome = Some(normalized);
}

fn update_slice_and_order_for_successor(
    state: &mut LedgerState,
    upserts: &mut BTreeMap<String, WorkItem>,
    action: SuccessorAction,
    parent: &WorkItem,
    succ: &WorkItem,
    now: i64,
) {
    if let Some(sid) = &parent.slice_id {
        if let Some(mut slice) = state.items.get(sid).cloned() {
            if slice.state != ItemState::Terminal {
                if let ItemDetails::Slice(sd) = &mut slice.details {
                    sd.active_work_id = Some(succ.id.clone());
                    if let ItemDetails::Attempt(ad) = &succ.details {
                        sd.failure_streak = ad.failure_streak;
                        sd.current_tier = ad.source_tier;
                    }
                }
                slice.updated_at = now;
                state.items.insert(slice.id.clone(), slice.clone());
                upserts.insert(slice.id.clone(), slice);
            }
        }
    }

    if action == SuccessorAction::ReplanSliceSmaller {
        if let Some(oid) = &parent.order_id {
            if let Some(mut ord) = state.items.get(oid).cloned() {
                if ord.state != ItemState::Terminal {
                    if let ItemDetails::Order(od) = &mut ord.details {
                        od.plan_empty = false;
                    }
                    ord.updated_at = now;
                    state.items.insert(ord.id.clone(), ord.clone());
                    upserts.insert(ord.id.clone(), ord);
                }
            }
        }
    }
}

fn release_waiting_dependents(
    state: &mut LedgerState,
    upserts: &mut BTreeMap<String, WorkItem>,
    landed_id: &str,
    now: i64,
) -> Vec<String> {
    let candidates: Vec<String> = state
        .items
        .values()
        .filter(|it| {
            it.state == ItemState::Waiting && it.prerequisites.iter().any(|p| p == landed_id)
        })
        .map(|it| it.id.clone())
        .collect();

    let mut released = Vec::new();
    for cid in candidates {
        if let Some(mut dep) = state.items.get(&cid).cloned() {
            let has_active_child = match &dep.details {
                ItemDetails::Slice(sd) => sd.active_work_id.as_ref().is_some_and(|aid| {
                    state
                        .items
                        .get(aid)
                        .is_some_and(|c| c.state != ItemState::Terminal)
                }),
                _ => false,
            };
            if !has_active_child
                && dep
                    .prerequisites
                    .iter()
                    .all(|pid| item_is_landed(state, pid))
            {
                dep.state = ItemState::Ready;
                dep.updated_at = now;
                released.push(dep.id.clone());
                state.items.insert(dep.id.clone(), dep.clone());
                upserts.insert(dep.id.clone(), dep);
            }
        }
    }
    released
}

fn allocate_id(
    state: &mut LedgerState,
    kind: ItemKind,
    explicit: Option<&str>,
) -> Result<String, LedgerError> {
    if let Some(raw) = explicit {
        let id = raw.trim();
        if id.is_empty()
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        {
            return Err(LedgerError::InvalidInput(format!(
                "invalid item id '{raw}': use [A-Za-z0-9._-]"
            )));
        }
        if state.items.contains_key(id) {
            return Err(LedgerError::DuplicateId(id.to_string()));
        }
        return Ok(id.to_string());
    }
    loop {
        let n = state.next_id;
        state.next_id = state.next_id.saturating_add(1);
        // The number stays last: ages and orders are read from it.
        let candidate = format!("{}-{}-{n:04}", kind.prefix(), state.tag);
        if !state.items.contains_key(&candidate) {
            return Ok(candidate);
        }
    }
}

fn next_attempt_number(state: &LedgerState, slice_id: Option<&str>) -> u32 {
    let Some(sid) = slice_id else {
        return 1;
    };
    state
        .items
        .values()
        .filter(|it| it.kind == ItemKind::Attempt && it.slice_id.as_deref() == Some(sid))
        .filter_map(|it| match &it.details {
            ItemDetails::Attempt(a) => Some(a.attempt_number),
            _ => None,
        })
        .max()
        .unwrap_or(0)
        .saturating_add(1)
}

/// Why `person` may not judge `review`: they built some of the work, by an attempt of its slice or
/// one it descends from, or none of those attempts says who built.
fn not_proven_another(state: &LedgerState, review: &WorkItem, person: &str) -> Option<String> {
    let mut chain: Vec<&WorkItem> = state
        .items
        .values()
        .filter(|i| i.slice_id.is_some() && i.slice_id == review.slice_id)
        .collect();
    let mut at = review;
    while let Some(parent) = at.parent_id.as_ref().and_then(|id| state.items.get(id)) {
        chain.push(parent);
        at = parent;
    }
    let builders: Vec<&str> = chain
        .iter()
        .filter_map(|i| match &i.details {
            ItemDetails::Attempt(a) => a.builder.as_deref().map(str::trim),
            _ => None,
        })
        .filter(|b| !b.is_empty())
        .collect();
    if builders.iter().any(|b| b.eq_ignore_ascii_case(person)) {
        Some(format!(
            "{person} built some of this work: a person never judges their own"
        ))
    } else if builders.is_empty() {
        Some(format!(
            "{}: nobody says who built this, so {person} cannot be told apart from the builder",
            review.id
        ))
    } else {
        None
    }
}

/// The setting of the order or of any order it was replanned from.
fn order_requires_other_maker(state: &LedgerState, order_id: Option<&str>) -> bool {
    let mut next = order_id;
    let mut seen = HashSet::new();
    while let Some(id) = next {
        if !seen.insert(id) {
            break;
        }
        let Some(order) = state.items.get(id) else {
            break;
        };
        if matches!(&order.details, ItemDetails::Order(od) if od.require_other_maker) {
            return true;
        }
        next = order.order_id.as_deref();
    }
    false
}

/// A check or landing of a replayed change keeps the verdict of the reviewed one: both ids.
fn replayed_note(state: &LedgerState, item: &WorkItem) -> Option<String> {
    let (replayed, review) = match &item.details {
        ItemDetails::Check(c) if c.replayed_from.is_some() => (&c.commit_id, &c.review_id),
        ItemDetails::Landing(l) if l.replayed_from.is_some() => (&l.commit_id, &l.review_id),
        _ => return None,
    };
    let reviewed = review
        .as_deref()
        .and_then(|id| state.items.get(id))
        .and_then(|review| match &review.details {
            ItemDetails::Review(r) => Some(r.tip_commit.clone()),
            _ => None,
        })?;
    Some(format!(
        "reviewed as {reviewed}, replayed as {replayed}, files untouched"
    ))
}

fn item_is_landed(state: &LedgerState, id: &str) -> bool {
    state
        .items
        .get(id)
        .and_then(|it| it.outcome.as_ref())
        .is_some_and(Outcome::is_landed)
}

fn unmet_prerequisites(state: &LedgerState, item: &WorkItem) -> Vec<PrereqStatus> {
    item.prerequisites
        .iter()
        .filter(|pid| !item_is_landed(state, pid))
        .map(|pid| match state.items.get(pid) {
            Some(p) => PrereqStatus {
                id: p.id.clone(),
                kind: p.kind,
                repo: p.repo.clone(),
                state: p.state,
                outcome: p.outcome.as_ref().map(|o| o.label().to_string()),
            },
            None => PrereqStatus {
                id: pid.clone(),
                kind: ItemKind::Slice,
                repo: "unknown".to_string(),
                state: ItemState::Waiting,
                outcome: Some("missing".to_string()),
            },
        })
        .collect()
}

fn restored_non_held_state(state: &LedgerState, item: &WorkItem) -> ItemState {
    let prereqs_met = item
        .prerequisites
        .iter()
        .all(|pid| item_is_landed(state, pid));
    if !prereqs_met {
        return ItemState::Waiting;
    }
    if let ItemDetails::Slice(sd) = &item.details {
        if sd.active_work_id.as_ref().is_some_and(|cid| {
            state
                .items
                .get(cid)
                .is_some_and(|c| c.state != ItemState::Terminal)
        }) {
            return ItemState::Waiting;
        }
    }
    ItemState::Ready
}

/// Compute why an `Order` cannot yet become `Done`.
///
/// An order can finish only when its plan is empty AND every slice it ever commissioned
/// (transitively across supersessions) is either `Landed` or explicitly `Abandoned`.
pub fn compute_order_blockers(state: &LedgerState, order: &WorkItem) -> OrderBlockers {
    let plan_empty = matches!(&order.details, ItemDetails::Order(od) if od.plan_empty);
    // A replan order is for splitting or dropping its slice: done only once that happened, and
    // then the replacements count for the order the old slice belonged to.
    let target = orders::replan_target(order).and_then(|id| state.items.get(id));
    let unlanded_slices = match target {
        Some(t) if t.state == ItemState::Terminal => Vec::new(),
        _ => {
            let mut unlanded: BTreeSet<String> = orders::slices_of(state, order)
                .into_iter()
                .filter(|id| {
                    !matches!(
                        state.items.get(id).and_then(|i| i.outcome.as_ref()),
                        Some(Outcome::Landed { .. }) | Some(Outcome::Abandoned { .. })
                    )
                })
                .collect();
            unlanded.extend(target.map(|t| t.id.clone()));
            unlanded.into_iter().collect()
        }
    };

    OrderBlockers {
        plan_empty,
        unlanded_slices,
    }
}

#[derive(Debug, Clone, Copy)]
struct PidStat {
    state: char,
    starttime: Option<u64>,
}

fn read_pid_stat(proc_root: &Path, pid: u32) -> Option<PidStat> {
    let raw = std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat")).ok()?;
    let close = raw.rfind(')')?;
    let after = raw.get(close + 1..)?.trim();
    let mut parts = after.split_whitespace();
    let state = parts.next()?.chars().next()?;
    // Field 3 is `state` (index 0 after `)`), field 22 is `starttime` (index 19).
    let starttime = parts.nth(18).and_then(|s| s.parse::<u64>().ok());
    Some(PidStat { state, starttime })
}

fn lease_process_alive(proc_root: &Path, current_boot: &str, lease: &Lease) -> bool {
    if !current_boot.is_empty() && !lease.boot_id.is_empty() && lease.boot_id != current_boot {
        return false;
    }
    if lease.pid == 0 {
        // Synthetic / non-PID lease relies purely on boot_id and expiry.
        return true;
    }
    let Some(stat) = read_pid_stat(proc_root, lease.pid) else {
        return false;
    };
    if stat.state == 'Z' || stat.state == 'X' {
        return false;
    }
    if let (Some(expected), Some(actual)) = (lease.pid_starttime, stat.starttime) {
        if expected != actual {
            return false;
        }
    }
    true
}

/// Whether the process that took the lease is known to be the one still running: it lives, on
/// the same boot, with the start time it had then. A lease without a process is not.
fn lease_process_proven(current_boot: &str, lease: &Lease, alive: bool) -> bool {
    alive
        && lease.pid != 0
        && lease.pid_starttime.is_some()
        && !current_boot.is_empty()
        && lease.boot_id == current_boot
}

/// Default ledger directory: `$CIDA_LEDGER_DIR`, else `$XDG_STATE_HOME/cida/ledger`,
/// else `$HOME/.local/state/cida/ledger`.
pub fn default_ledger_dir() -> PathBuf {
    if let Ok(v) = std::env::var("CIDA_LEDGER_DIR") {
        if !v.trim().is_empty() {
            return PathBuf::from(v);
        }
    }
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("cida/ledger");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home).join(".local/state/cida/ledger");
        }
    }
    PathBuf::from(".cida-ledger")
}

/// Current epoch seconds (re-exported for callers and CLI).
pub fn current_epoch() -> i64 {
    now_epoch()
}

/// Compute the measured peak allowance (KiB, with `margin_percent` applied) for `(kind, repo)`
/// from the last `window` terminal items of that kind stored in the ledger. Prefers repo-specific
/// peaks when present, falling back to kind-wide peaks across all repos.
pub fn measured_peak_for(
    state: &LedgerState,
    kind: ItemKind,
    repo: Option<&str>,
    window: usize,
    margin_percent: u64,
) -> Option<(u64, usize)> {
    let window = window.max(1);
    let collect = |filter_repo: Option<&str>| -> Vec<(i64, u64)> {
        let mut peaks: Vec<(i64, u64)> = state
            .items
            .values()
            .filter(|it| it.kind == kind)
            .filter(|it| filter_repo.is_none_or(|r| it.repo == r))
            .filter_map(|it| {
                let pk = it.peak_kib.or(match &it.details {
                    ItemDetails::Attempt(a) => a.peak_kib,
                    _ => None,
                })?;
                (pk > 0).then_some((it.updated_at, pk))
            })
            .collect();
        peaks.sort_by_key(|(ts, _)| *ts);
        if peaks.len() > window {
            let drop = peaks.len() - window;
            peaks.drain(..drop);
        }
        peaks
    };

    let chosen = repo
        .filter(|r| !r.is_empty())
        .map(|r| collect(Some(r)))
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| collect(None));

    if chosen.is_empty() {
        return None;
    }
    let max_kib = chosen.iter().map(|(_, pk)| *pk).max()?;
    let with_margin =
        (max_kib as u128 * margin_percent.max(100) as u128 / 100).min(u64::MAX as u128) as u64;
    Some((with_margin.max(1), chosen.len()))
}

/// Expose [`SUCCESSOR_TABLE`] length & reference directly from `cida::ledger`.
pub fn successor_rules() -> &'static [rules::SuccessorRule] {
    SUCCESSOR_TABLE
}
