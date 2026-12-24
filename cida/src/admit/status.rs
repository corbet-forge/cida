//! `cida status`: the one fast, lock-free state reading, for a human and for the
//! desktop bar (`cbar`). Live admitted workers (kind, repository, work id, reservation,
//! current/committed/peak memory, process count against its ceiling, state, and
//! whether the guard has paused the worker), the system memory facts (free memory,
//! ARC credit, total reserved, budget, guard floor, PSI pressure including the
//! `full` line, and the active-swap rates), today's stops, and the requeued/blocked
//! work waiting. The budget follows the admission policy (owner policy
//! 2026-12-21): available + credited ARC − reserved, with no reserve subtracted;
//! `reserve_kib` is still reported, now always 0, for JSON compatibility, and
//! `guard_floor_kib` is still reported as a deprecated data echo. Swap is reported
//! as activity only (`pswpin`/s, anonymous refaults/s, PSI `full`), never as
//! fullness, and a worker the guard paused for sustained active swap is shown as
//! paused from the stop events.
//!
//! Lock-free and sleep-free by construction: the probe is called with a zero window
//! (never sleeps), reservations and the requeue marks are read with the lock-free
//! `peek` snapshots (never `reservations.lock`), and every file is read directly with
//! `std::fs`. An unreadable memory reading is reported in the report itself
//! (`memory.unreadable`), never a panic: the bar still sees the workers and stops.

use crate::admit::peaks;
use crate::admit::probe::{
    pages_per_s_to_mib_per_s, parse_proc_stat, parse_vmstat_pswpin, parse_vmstat_pswpout,
    parse_vmstat_refault_anon, CpuUtilization, Probe as _, ProcProbe, ProcStatSample,
};
use crate::admit::requeue::{self, RequeueEntry, StopEvent};
use crate::admit::reservations::{self, ResState, Reservation};
use crate::admit::{format_gib, Settings};
use crate::dispatch::holds::{self, EngineFaultEvent, HoldEntry};
use crate::ledger::model::{ItemDetails, ItemKind, ItemState, Outcome};
use crate::ledger::store::load_store;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// One live admitted worker: what it is, what it reserved, and what its cgroup
/// uses right now (all `None` figures unreadable or not armed yet).
#[derive(Debug, Clone, PartialEq)]
pub struct WorkerStatus {
    pub id: String,
    pub class: String,
    pub repo: Option<String>,
    pub work_id: Option<String>,
    pub unit: String,
    /// `pending`, `expired`, `armed` or `armed-gone`.
    pub state: String,
    pub stoppable: bool,
    /// The admitted peak (`peak_kib` of the reservation), in KiB.
    pub reserved_kib: u64,
    pub stop_kib: u64,
    pub memory_current_kib: Option<u64>,
    pub memory_committed_kib: Option<u64>,
    pub memory_peak_kib: Option<u64>,
    pub pids_current: Option<u64>,
    /// `pids.max` of the cgroup, falling back to the reservation's own
    /// `tasks_max` when the file is `max`/absent and that is positive.
    pub pids_max: Option<u64>,
    pub granted_at: i64,
    pub armed_at: Option<i64>,
    /// Whether the guard has paused this worker for sustained active swap and
    /// has not resumed it since (latest `paused_active_swap` event for this id
    /// with no later `resumed_swap_quiet` event). Orthogonal to `state`:
    /// `state` stays `armed` while paused.
    pub paused: bool,
    /// ISO-8601 time of the pause event, when `paused` is true.
    pub paused_at: Option<String>,
}

/// The system memory facts of one reading. When the memory reading is unreadable,
/// `mem_available_kib` and `budget_kib` are `None` and `unreadable` carries why;
/// the rest still describes the settings and reservations.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryStatus {
    pub mem_available_kib: Option<u64>,
    pub arc_available: bool,
    pub arc_reclaimable_kib: u64,
    pub arc_credit_kib: u64,
    pub reserve_kib: u64,
    pub reserved_kib: u64,
    pub budget_kib: Option<i128>,
    pub guard_floor_kib: u64,
    pub psi_some_avg10: Option<f64>,
    pub psi_some_avg60: Option<f64>,
    /// PSI `full` avg10/avg60 in percent (`None`/`false`-adjacent when unreadable).
    pub psi_full_avg10: Option<f64>,
    pub psi_full_avg60: Option<f64>,
    /// Swap-ins per second from the swap-rate cache, a delta over the previous
    /// reading; `None` when no usable previous reading exists.
    pub swapin_per_s: Option<f64>,
    /// Swap-ins in MiB/s (assuming 4 KiB pages); `None` when `swapin_per_s` is `None`.
    pub swapin_mib_per_s: Option<f64>,
    /// Swap-outs (`pswpout`) per second from the swap-rate cache; `None` when no
    /// usable previous reading exists.
    pub swapout_per_s: Option<f64>,
    /// Swap-outs in MiB/s (assuming 4 KiB pages); `None` when `swapout_per_s` is `None`.
    pub swapout_mib_per_s: Option<f64>,
    /// Anonymous working-set refaults per second, likewise from the cache;
    /// `None` when no usable previous reading exists or the counter is absent.
    pub refault_anon_per_s: Option<f64>,
    /// The data-driven swap gates the bar can show without config knowledge:
    /// admission's quiet-swap gate and the guard's pause gate, in pages/s.
    pub swapin_gate_per_s: f64,
    pub guard_swapin_gate_per_s: f64,
    /// The Slice-02 active-swap predicate on this reading: swap-ins at or above
    /// `swapin_gate_per_s` together with anonymous refaults above zero or PSI
    /// `full` avg10 at or above `pressure_full_gate`. False when the rates or
    /// the memory reading are unavailable.
    pub swap_active: bool,
    pub unreadable: Option<String>,
}

/// Host CPU status computed strictly from `/proc/stat` deltas (never load average).
#[derive(Debug, Clone, PartialEq)]
pub struct CpuStatus {
    pub busy_pct: Option<f64>,
    pub idle_pct: Option<f64>,
    pub iowait_pct: Option<f64>,
    pub steal_pct: Option<f64>,
    pub ctxt_per_s: Option<f64>,
    pub processes_per_s: Option<f64>,
    pub procs_running: Option<u64>,
    pub procs_blocked: Option<u64>,
}

/// Counts of ledger work items by lifecycle state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ItemsByState {
    pub waiting: usize,
    pub ready: usize,
    pub running: usize,
    pub held: usize,
    pub terminal: usize,
    pub total: usize,
}

/// Landed throughput over the last 1 h, 6 h, and 24 h.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LandedThroughput {
    pub last_1h_count: usize,
    pub last_1h_per_hour: f64,
    pub last_6h_count: usize,
    pub last_6h_per_hour: f64,
    pub last_24h_count: usize,
    pub last_24h_per_hour: f64,
}

/// Summary of the oldest active hold across dispatcher holds and ledger held items.
#[derive(Debug, Clone, PartialEq)]
pub struct OldestHoldSummary {
    pub item: String,
    pub kind: String,
    pub repo: String,
    pub reason: String,
    pub since: i64,
    pub age_secs: i64,
    pub waiting_on: String,
    pub free_bytes: Option<u64>,
    pub reservations_bytes: Option<u64>,
}

/// One-screen summary of the dispatcher ledger, holds, throughput, and engine faults.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EngineStatus {
    pub items_by_state: ItemsByState,
    pub landed: LandedThroughput,
    pub unfinished_by_reason: BTreeMap<String, usize>,
    pub oldest_hold: Option<OldestHoldSummary>,
    pub faults_today: Vec<EngineFaultEvent>,
}

/// The whole state report: one reading, one timestamp.
#[derive(Debug, Clone, PartialEq)]
pub struct StatusReport {
    /// ISO-8601 UTC timestamp of the reading (`now_epoch`).
    pub timestamp: String,
    /// `YYYY-MM-DD`, the first 10 bytes of `timestamp`.
    pub today_utc: String,
    pub memory: MemoryStatus,
    pub cpu: CpuStatus,
    pub engine: EngineStatus,
    pub workers: Vec<WorkerStatus>,
    /// Stops whose `ts` starts with `today_utc`, in file order.
    pub stops_today: Vec<StopEvent>,
    /// Requeue marks sorted by `work_id`, for deterministic output.
    pub requeue: Vec<RequeueEntry>,
}

fn worker_state(
    r: &Reservation,
    settings: &Settings,
    now_epoch: i64,
    cgroup_root: &Path,
) -> String {
    match r.state {
        ResState::Pending => {
            if now_epoch.saturating_sub(r.granted_at) > settings.reservation_ttl_s as i64 {
                "expired".to_string()
            } else {
                "pending".to_string()
            }
        }
        ResState::Armed => {
            let armed = r.cgroup.as_deref().is_some_and(|cg| {
                reservations::anon_shmem_kib(&reservations::cgroup_dir(cgroup_root, cg)).is_some()
            });
            if armed {
                "armed".to_string()
            } else {
                "armed-gone".to_string()
            }
        }
    }
}

/// The paused state of every armed worker id, derived lock-free from the stop
/// events: the latest `paused_active_swap` event for an id with no later
/// `resumed_swap_quiet` event for that id means paused (value: that event's
/// `ts`). Events for ids that are not armed workers are ignored by the caller;
/// an unreadable events file yields an empty map.
fn paused_by_id(events: &[StopEvent]) -> HashMap<String, String> {
    // The one pause/resume interpretation, shared with the guard's restart
    // recovery: the event behind each currently-paused id.
    requeue::paused_events_by_id(events)
        .into_iter()
        .map(|(id, ev)| (id, ev.ts))
        .collect()
}

fn worker_status(
    r: &Reservation,
    settings: &Settings,
    now_epoch: i64,
    cgroup_root: &Path,
    paused_at: Option<&str>,
) -> WorkerStatus {
    let dir = r
        .cgroup
        .as_deref()
        .map(|cg| reservations::cgroup_dir(cgroup_root, cg));
    let pids_max = dir
        .as_deref()
        .and_then(reservations::pids_max)
        .or(if r.tasks_max > 0 {
            Some(r.tasks_max)
        } else {
            None
        });
    WorkerStatus {
        id: r.id.clone(),
        class: r.class.clone(),
        repo: r.repo.clone(),
        work_id: r.work_id.clone(),
        unit: r.unit.clone(),
        state: worker_state(r, settings, now_epoch, cgroup_root),
        stoppable: r.stop_kib > 0,
        reserved_kib: r.peak_kib,
        stop_kib: r.stop_kib,
        memory_current_kib: dir.as_deref().and_then(reservations::memory_current_kib),
        memory_committed_kib: dir.as_deref().and_then(reservations::committed_kib),
        memory_peak_kib: dir.as_deref().and_then(reservations::memory_peak_kib),
        pids_current: dir.as_deref().and_then(reservations::pids_current),
        pids_max,
        granted_at: r.granted_at,
        armed_at: r.armed_at,
        paused: paused_at.is_some(),
        paused_at: paused_at.map(str::to_string),
    }
}

/// The last-reading cache for the swap rates: `status-swap-cache.json` in the
/// state dir, `{recorded_at_epoch_s, pswpin, workingset_refault_anon}`. One-shot
/// status invocations cannot carry a `RollingProbe`, so the previous reading is
/// kept here and the rates are deltas over the elapsed seconds. A missing or
/// corrupt file reads as no previous reading, never a panic; the write is
/// best-effort (tmp + rename, last writer wins) and never fails the report.
struct SwapCache {
    recorded_at_epoch_s: i64,
    pswpin: Option<u64>,
    pswpout: Option<u64>,
    workingset_refault_anon: Option<u64>,
}

fn swap_cache_path(state_dir: &Path) -> PathBuf {
    state_dir.join("status-swap-cache.json")
}

fn read_swap_cache(state_dir: &Path) -> Option<SwapCache> {
    let text = std::fs::read_to_string(swap_cache_path(state_dir)).ok()?;
    let doc: serde_json::Value = serde_json::from_str(&text).ok()?;
    let obj = doc.as_object()?;
    Some(SwapCache {
        recorded_at_epoch_s: obj.get("recorded_at_epoch_s")?.as_i64()?,
        pswpin: obj.get("pswpin").and_then(serde_json::Value::as_u64),
        pswpout: obj.get("pswpout").and_then(serde_json::Value::as_u64),
        workingset_refault_anon: obj
            .get("workingset_refault_anon")
            .and_then(serde_json::Value::as_u64),
    })
}

fn write_swap_cache(state_dir: &Path, cache: &SwapCache) {
    let doc = serde_json::json!({
        "recorded_at_epoch_s": cache.recorded_at_epoch_s,
        "pswpin": cache.pswpin,
        "pswpout": cache.pswpout,
        "workingset_refault_anon": cache.workingset_refault_anon,
    });
    let target = swap_cache_path(state_dir);
    let tmp = state_dir.join(format!(".status-swap-cache.json.tmp{}", std::process::id()));
    if std::fs::write(&tmp, format!("{doc}\n")).is_ok() {
        let _ = std::fs::rename(&tmp, &target);
    }
}

/// The swap rates of this reading against the previous cached reading: the
/// delta over the elapsed seconds, per counter, when a previous cache exists
/// and is younger than 300 s and both counters are non-decreasing; a counter
/// that reset (or is absent) gives no rate for that counter. `None`/`None`
/// without a previous reading — the first-ever run therefore has no rates,
/// which is correct, not an error.
fn cached_swap_rates(
    settings: &Settings,
    state_dir: &Path,
    proc_root: &Path,
    now_epoch: i64,
    psi_full_avg10: Option<f64>,
) -> (Option<f64>, Option<f64>, Option<f64>, bool) {
    // The current raw counters, read directly in this call (lock-free, no sleep).
    let vmstat = std::fs::read_to_string(proc_root.join("vmstat")).ok();
    let cur_pswpin = vmstat.as_deref().and_then(parse_vmstat_pswpin);
    let cur_pswpout = vmstat.as_deref().and_then(parse_vmstat_pswpout);
    let cur_refault_anon = vmstat.as_deref().and_then(parse_vmstat_refault_anon);
    let previous = read_swap_cache(state_dir);
    // Always record this reading for the next invocation, best-effort: a
    // failed write (read-only state dir, a race) never fails the report.
    write_swap_cache(
        state_dir,
        &SwapCache {
            recorded_at_epoch_s: now_epoch,
            pswpin: cur_pswpin,
            pswpout: cur_pswpout,
            workingset_refault_anon: cur_refault_anon,
        },
    );
    let Some(prev) = previous else {
        return (None, None, None, false);
    };
    let elapsed = now_epoch - prev.recorded_at_epoch_s;
    if elapsed <= 0 || elapsed > 300 {
        return (None, None, None, false);
    }
    let secs = elapsed as f64;
    let rate = |old: Option<u64>, new: Option<u64>| match (old, new) {
        (Some(a), Some(b)) if b >= a => Some((b - a) as f64 / secs),
        _ => None,
    };
    let swapin_per_s = rate(prev.pswpin, cur_pswpin);
    let swapout_per_s = rate(prev.pswpout, cur_pswpout);
    let refault_anon_per_s = rate(prev.workingset_refault_anon, cur_refault_anon);
    let swap_active = match (swapin_per_s, refault_anon_per_s, psi_full_avg10) {
        (Some(rate), refault_anon, Some(full)) => {
            rate >= settings.swapin_gate_per_s
                && (matches!(refault_anon, Some(r) if r > 0.0)
                    || full >= settings.pressure_full_gate)
        }
        _ => false,
    };
    (swapin_per_s, swapout_per_s, refault_anon_per_s, swap_active)
}

struct CpuCache {
    recorded_at_epoch_s: i64,
    sample: ProcStatSample,
}

fn cpu_cache_path(state_dir: &Path) -> PathBuf {
    state_dir.join("status-cpu-cache.json")
}

fn read_cpu_cache(state_dir: &Path) -> Option<CpuCache> {
    let text = std::fs::read_to_string(cpu_cache_path(state_dir)).ok()?;
    let doc: serde_json::Value = serde_json::from_str(&text).ok()?;
    let obj = doc.as_object()?;
    let get_u64 = |k: &str| obj.get(k).and_then(serde_json::Value::as_u64);
    Some(CpuCache {
        recorded_at_epoch_s: obj.get("recorded_at_epoch_s")?.as_i64()?,
        sample: ProcStatSample {
            user: get_u64("user")?,
            nice: get_u64("nice")?,
            system: get_u64("system")?,
            idle: get_u64("idle")?,
            iowait: get_u64("iowait")?,
            irq: get_u64("irq")?,
            softirq: get_u64("softirq")?,
            steal: get_u64("steal")?,
            ctxt: get_u64("ctxt"),
            processes: get_u64("processes"),
            procs_running: get_u64("procs_running"),
            procs_blocked: get_u64("procs_blocked"),
        },
    })
}

fn write_cpu_cache(state_dir: &Path, cache: &CpuCache) {
    let s = &cache.sample;
    let doc = serde_json::json!({
        "recorded_at_epoch_s": cache.recorded_at_epoch_s,
        "user": s.user,
        "nice": s.nice,
        "system": s.system,
        "idle": s.idle,
        "iowait": s.iowait,
        "irq": s.irq,
        "softirq": s.softirq,
        "steal": s.steal,
        "ctxt": s.ctxt,
        "processes": s.processes,
        "procs_running": s.procs_running,
        "procs_blocked": s.procs_blocked,
    });
    let target = cpu_cache_path(state_dir);
    let tmp = state_dir.join(format!(".status-cpu-cache.json.tmp{}", std::process::id()));
    if std::fs::write(&tmp, format!("{doc}\n")).is_ok() {
        let _ = std::fs::rename(&tmp, &target);
    }
}

/// Host CPU utilization from `/proc/stat` deltas (never `/proc/loadavg`).
fn cached_cpu_status(state_dir: &Path, proc_root: &Path, now_epoch: i64) -> CpuStatus {
    let cur = std::fs::read_to_string(proc_root.join("stat"))
        .ok()
        .and_then(|c| parse_proc_stat(&c));
    let Some(cur) = cur else {
        return CpuStatus {
            busy_pct: None,
            idle_pct: None,
            iowait_pct: None,
            steal_pct: None,
            ctxt_per_s: None,
            processes_per_s: None,
            procs_running: None,
            procs_blocked: None,
        };
    };
    let prev = read_cpu_cache(state_dir);
    write_cpu_cache(
        state_dir,
        &CpuCache {
            recorded_at_epoch_s: now_epoch,
            sample: cur,
        },
    );
    let delta = prev.and_then(|p| {
        let elapsed = now_epoch - p.recorded_at_epoch_s;
        if elapsed <= 0 || elapsed > 300 {
            None
        } else {
            CpuUtilization::from_delta(&p.sample, &cur, elapsed as f64)
        }
    });
    match delta {
        Some(u) => CpuStatus {
            busy_pct: Some(u.busy_pct),
            idle_pct: Some(u.idle_pct),
            iowait_pct: Some(u.iowait_pct),
            steal_pct: Some(u.steal_pct),
            ctxt_per_s: u.ctxt_per_s,
            processes_per_s: u.processes_per_s,
            procs_running: cur.procs_running,
            procs_blocked: cur.procs_blocked,
        },
        None => CpuStatus {
            busy_pct: None,
            idle_pct: None,
            iowait_pct: None,
            steal_pct: None,
            ctxt_per_s: None,
            processes_per_s: None,
            procs_running: cur.procs_running,
            procs_blocked: cur.procs_blocked,
        },
    }
}

fn collect_engine_status(
    state_dir: &Path,
    ledger_dir: Option<&Path>,
    now_epoch: i64,
    today_utc: &str,
) -> EngineStatus {
    let ledger = ledger_dir.and_then(|dir| load_store(dir).ok());
    // A hold of the dispatcher is about a ready item it did not start. Once the ledger says
    // otherwise (a person held it, it runs, it ended), what was last written about it is stale: a
    // held order would still be told as waiting for a planner.
    // An order with open work waits for that work and for nothing of its own.
    let orders_with_work: HashSet<String> = ledger
        .iter()
        .flat_map(|l| l.state.items.values())
        .filter(|i| i.kind != ItemKind::Order && i.state != ItemState::Terminal)
        .filter_map(|i| i.order_id.clone())
        .collect();
    let active_holds: Vec<HoldEntry> = holds::load_active_holds(state_dir)
        .into_iter()
        .filter(|h| !(h.reason == "no_executor" && orders_with_work.contains(&h.item)))
        .filter(|h| {
            ledger
                .as_ref()
                .and_then(|l| l.state.items.get(&h.item))
                .is_none_or(|item| item.state == ItemState::Ready)
        })
        .collect();
    let hold_by_item: HashMap<&str, &HoldEntry> =
        active_holds.iter().map(|h| (h.item.as_str(), h)).collect();
    let faults_today: Vec<EngineFaultEvent> = holds::load_engine_faults(state_dir)
        .into_iter()
        .filter(|ev| ev.ts.starts_with(today_utc))
        .collect();

    let mut items_by_state = ItemsByState::default();
    let mut landed_1h = 0usize;
    let mut landed_6h = 0usize;
    let mut landed_24h = 0usize;
    let mut unfinished_by_reason: BTreeMap<String, usize> = BTreeMap::new();
    let mut oldest_hold: Option<OldestHoldSummary> = None;

    let mut consider_hold = |cand: OldestHoldSummary| {
        let replace = match &oldest_hold {
            None => true,
            Some(cur) => {
                cand.since < cur.since || (cand.since == cur.since && cand.item < cur.item)
            }
        };
        if replace {
            oldest_hold = Some(cand);
        }
    };

    for h in &active_holds {
        consider_hold(OldestHoldSummary {
            item: h.item.clone(),
            kind: h.kind.clone(),
            repo: h.repo.clone(),
            reason: h.reason.clone(),
            since: h.since,
            age_secs: now_epoch.saturating_sub(h.since).max(0),
            waiting_on: h.waiting_on.clone(),
            free_bytes: Some(h.free_bytes),
            reservations_bytes: Some(h.reservations_bytes),
        });
    }

    if let Some(loaded) = ledger {
        let state = loaded.state;
        for item in state.items.values() {
            items_by_state.total += 1;
            match item.state {
                ItemState::Waiting => items_by_state.waiting += 1,
                ItemState::Ready => items_by_state.ready += 1,
                ItemState::Running => items_by_state.running += 1,
                ItemState::Held => items_by_state.held += 1,
                ItemState::Terminal => items_by_state.terminal += 1,
            }

            // Landed throughput: count landed Slices plus standalone Landings (no owning slice).
            let is_landed_unit = matches!(item.outcome, Some(Outcome::Landed { .. }))
                && (item.kind == ItemKind::Slice
                    || (item.kind == ItemKind::Landing && item.slice_id.is_none()));
            if is_landed_unit {
                let age = now_epoch.saturating_sub(item.updated_at);
                if (0..=3600).contains(&age) {
                    landed_1h += 1;
                }
                if (0..=6 * 3600).contains(&age) {
                    landed_6h += 1;
                }
                if (0..=24 * 3600).contains(&age) {
                    landed_24h += 1;
                }
            }

            // Unfinished work by reason (skip `Waiting` slices that are simply waiting on an
            // active child work item so we don't double-count the same in-flight slice).
            if item.state != ItemState::Terminal {
                let is_container_waiting_on_child = item.state == ItemState::Waiting
                    && matches!(
                        &item.details,
                        ItemDetails::Slice(sd) if sd.active_work_id.is_some()
                    );
                if !is_container_waiting_on_child {
                    let reason_key = match item.state {
                        ItemState::Running => "running".to_string(),
                        ItemState::Held => {
                            let r = item
                                .hold
                                .as_ref()
                                .map(|h| h.reason.as_str())
                                .unwrap_or("held");
                            if let Some(h) = &item.hold {
                                consider_hold(OldestHoldSummary {
                                    item: item.id.clone(),
                                    kind: item.kind.as_str().to_string(),
                                    repo: item.repo.clone(),
                                    reason: h.reason.clone(),
                                    since: h.since,
                                    age_secs: now_epoch.saturating_sub(h.since).max(0),
                                    waiting_on: h
                                        .detail
                                        .clone()
                                        .or_else(|| h.owner.clone())
                                        .unwrap_or_else(|| "manual_hold".to_string()),
                                    free_bytes: None,
                                    reservations_bytes: None,
                                });
                            }
                            format!("held:{r}")
                        }
                        ItemState::Waiting => {
                            if !item.prerequisites.is_empty() {
                                "waiting:prerequisite".to_string()
                            } else {
                                "waiting:other".to_string()
                            }
                        }
                        ItemState::Ready => {
                            let held_back = hold_by_item.get(item.id.as_str());
                            // A replan order no planner can or will take up again.
                            let unattended = matches!(
                                &item.details,
                                ItemDetails::Order(od) if od.replan_of.is_some()
                            ) && held_back.is_none_or(|h| {
                                matches!(h.reason.as_str(), "no_executor" | "order_unchanged")
                            });
                            if orders_with_work.contains(&item.id) {
                                "waiting:slices".to_string()
                            } else if unattended {
                                consider_hold(OldestHoldSummary {
                                    item: item.id.clone(),
                                    kind: item.kind.as_str().to_string(),
                                    repo: item.repo.clone(),
                                    reason: "replan waits for a person".to_string(),
                                    since: item.created_at,
                                    age_secs: now_epoch.saturating_sub(item.created_at).max(0),
                                    waiting_on: "person".to_string(),
                                    free_bytes: None,
                                    reservations_bytes: None,
                                });
                                "waiting:person".to_string()
                            } else {
                                match held_back {
                                    Some(h) if h.reason == "waits for a worker" => {
                                        "waiting:worker".to_string()
                                    }
                                    Some(h) => format!("ready:{}", h.reason),
                                    None => "ready:eligible".to_string(),
                                }
                            }
                        }
                        ItemState::Terminal => unreachable!(),
                    };
                    *unfinished_by_reason.entry(reason_key).or_insert(0) += 1;
                }
            }
        }
    }

    EngineStatus {
        items_by_state,
        landed: LandedThroughput {
            last_1h_count: landed_1h,
            last_1h_per_hour: landed_1h as f64,
            last_6h_count: landed_6h,
            last_6h_per_hour: landed_6h as f64 / 6.0,
            last_24h_count: landed_24h,
            last_24h_per_hour: landed_24h as f64 / 24.0,
        },
        unfinished_by_reason,
        oldest_hold,
        faults_today,
    }
}

/// Collect one lock-free, sleep-free state report. `now_epoch` pins the timestamp
/// (and therefore "today UTC") for tests; the CLI passes the real clock unless
/// `--now-epoch` is given.
pub fn collect_status(
    settings: &Settings,
    state_dir: &Path,
    proc_root: &Path,
    cgroup_root: &Path,
    now_epoch: i64,
) -> StatusReport {
    collect_status_with_ledger(settings, state_dir, None, proc_root, cgroup_root, now_epoch)
}

/// Like [`collect_status`], also loading durable ledger counts, landed throughput, unfinished
/// work by reason, and oldest hold from `ledger_dir` (lock-free).
pub fn collect_status_with_ledger(
    settings: &Settings,
    state_dir: &Path,
    ledger_dir: Option<&Path>,
    proc_root: &Path,
    cgroup_root: &Path,
    now_epoch: i64,
) -> StatusReport {
    let timestamp = peaks::format_iso8601_utc(now_epoch);
    let today_utc = timestamp.chars().take(10).collect::<String>();
    let boot_id = reservations::current_boot_id(proc_root);
    // Lock-free snapshot: the file is replaced by atomic rename, so this is
    // consistent and never blocks behind a writer holding reservations.lock.
    let res = reservations::peek_reservations(state_dir, &boot_id);
    let reserved_kib = reservations::count_reserved_kib(&res, settings, now_epoch, cgroup_root);
    // No reserve is subtracted from the budget any more (owner policy
    // 2026-12-21); the field is kept for JSON compatibility, always 0.
    let reserve_kib = 0u64;
    let guard_floor_kib = settings.guard_floor_mib.saturating_mul(1024);

    // Zero window: the probe reads the same counters twice and never sleeps.
    let probe = ProcProbe::new(proc_root, cgroup_root);
    let memory = match probe.snapshot(Duration::ZERO) {
        Ok(snap) => {
            let arc_credit_kib =
                ((snap.arc_reclaimable() as u128 * settings.arc_credit_percent as u128) / 100)
                    .min(u64::MAX as u128) as u64;
            let budget_kib =
                snap.mem_available as i128 + arc_credit_kib as i128 - reserved_kib as i128;
            let (swapin_per_s, swapout_per_s, refault_anon_per_s, swap_active) = cached_swap_rates(
                settings,
                state_dir,
                proc_root,
                now_epoch,
                Some(snap.psi_full_avg10),
            );
            MemoryStatus {
                mem_available_kib: Some(snap.mem_available),
                arc_available: snap.arc_available(),
                arc_reclaimable_kib: snap.arc_reclaimable(),
                arc_credit_kib,
                reserve_kib,
                reserved_kib,
                budget_kib: Some(budget_kib),
                guard_floor_kib,
                psi_some_avg10: Some(snap.psi_some_avg10),
                psi_some_avg60: Some(snap.psi_some_avg60),
                psi_full_avg10: Some(snap.psi_full_avg10),
                psi_full_avg60: Some(snap.psi_full_avg60),
                swapin_per_s,
                swapin_mib_per_s: swapin_per_s.map(pages_per_s_to_mib_per_s),
                swapout_per_s,
                swapout_mib_per_s: swapout_per_s.map(pages_per_s_to_mib_per_s),
                refault_anon_per_s,
                swapin_gate_per_s: settings.swapin_gate_per_s,
                guard_swapin_gate_per_s: settings.guard_swapin_gate_per_s,
                swap_active,
                unreadable: None,
            }
        }
        Err(reason) => MemoryStatus {
            mem_available_kib: None,
            arc_available: false,
            arc_reclaimable_kib: 0,
            arc_credit_kib: 0,
            reserve_kib,
            reserved_kib,
            budget_kib: None,
            guard_floor_kib,
            psi_some_avg10: None,
            psi_some_avg60: None,
            psi_full_avg10: None,
            psi_full_avg60: None,
            swapin_per_s: None,
            swapin_mib_per_s: None,
            swapout_per_s: None,
            swapout_mib_per_s: None,
            refault_anon_per_s: None,
            swapin_gate_per_s: settings.swapin_gate_per_s,
            guard_swapin_gate_per_s: settings.guard_swapin_gate_per_s,
            swap_active: false,
            unreadable: Some(reason),
        },
    };

    let cpu = cached_cpu_status(state_dir, proc_root, now_epoch);
    let engine = collect_engine_status(state_dir, ledger_dir, now_epoch, &today_utc);

    // Stop events are loaded once: today's stops for the report, and the
    // paused map for the workers (file order; latest pause wins, a later
    // resume clears it). An unreadable events file reads as empty.
    let all_events = requeue::read_stop_events(&requeue::stops_events_path(settings, state_dir));
    let paused = paused_by_id(&all_events);
    let workers: Vec<WorkerStatus> = res
        .items
        .iter()
        .map(|r| {
            // Only an armed worker can be shown paused; a pending reservation
            // is never a paused worker (its pause event, if any, is for a
            // previous life of that id).
            let paused_at = if r.state == ResState::Armed {
                paused.get(&r.id).map(String::as_str)
            } else {
                None
            };
            worker_status(r, settings, now_epoch, cgroup_root, paused_at)
        })
        .collect();
    let stops_today: Vec<StopEvent> = all_events
        .into_iter()
        .filter(|ev| ev.ts.starts_with(&today_utc))
        .collect();
    let mut requeue_entries = requeue::peek_requeue(state_dir);
    requeue_entries.sort_by(|a, b| a.work_id.cmp(&b.work_id));

    StatusReport {
        timestamp,
        today_utc,
        memory,
        cpu,
        engine,
        workers,
        stops_today,
        requeue: requeue_entries,
    }
}

fn opt_u64(v: Option<u64>) -> serde_json::Value {
    match v {
        Some(n) => serde_json::Value::from(n),
        None => serde_json::Value::Null,
    }
}

fn opt_f64(v: Option<f64>) -> serde_json::Value {
    match v {
        Some(n) => serde_json::Value::from(n),
        None => serde_json::Value::Null,
    }
}

/// A rate as the human line prints it, without the unit: whole rates without a
/// decimal tail (`200`), fractional rates with one decimal (`50.5`).
fn format_rate_value(rate: f64) -> String {
    let text = format!("{rate:.1}");
    text.strip_suffix(".0").unwrap_or(&text).to_string()
}

impl StatusReport {
    /// The JSON document for the desktop bar: `timestamp`, `memory`, `workers`,
    /// `stops_today` (a `count` plus the events) and `requeue`.
    pub fn to_json(&self) -> serde_json::Value {
        let m = &self.memory;
        serde_json::json!({
            "timestamp": self.timestamp,
            "memory": {
                "mem_available_kib": opt_u64(m.mem_available_kib),
                "arc_available": m.arc_available,
                "arc_reclaimable_kib": m.arc_reclaimable_kib,
                "arc_credit_kib": m.arc_credit_kib,
                "reserve_kib": m.reserve_kib,
                "reserved_kib": m.reserved_kib,
                "budget_kib": match m.budget_kib {
                    Some(b) => serde_json::json!(b),
                    None => serde_json::Value::Null,
                },
                "guard_floor_kib": m.guard_floor_kib,
                "psi_some_avg10": opt_f64(m.psi_some_avg10),
                "psi_some_avg60": opt_f64(m.psi_some_avg60),
                "psi_full_avg10": opt_f64(m.psi_full_avg10),
                "psi_full_avg60": opt_f64(m.psi_full_avg60),
                "swapin_per_s": opt_f64(m.swapin_per_s),
                "swapin_mib_per_s": opt_f64(m.swapin_mib_per_s),
                "swapout_per_s": opt_f64(m.swapout_per_s),
                "swapout_mib_per_s": opt_f64(m.swapout_mib_per_s),
                "refault_anon_per_s": opt_f64(m.refault_anon_per_s),
                "swapin_gate_per_s": m.swapin_gate_per_s,
                "guard_swapin_gate_per_s": m.guard_swapin_gate_per_s,
                "swap_active": m.swap_active,
                "unreadable": match &m.unreadable {
                    Some(r) => serde_json::json!(r),
                    None => serde_json::Value::Null,
                },
            },
            "cpu": {
                "busy_pct": opt_f64(self.cpu.busy_pct),
                "idle_pct": opt_f64(self.cpu.idle_pct),
                "iowait_pct": opt_f64(self.cpu.iowait_pct),
                "steal_pct": opt_f64(self.cpu.steal_pct),
                "ctxt_per_s": opt_f64(self.cpu.ctxt_per_s),
                "processes_per_s": opt_f64(self.cpu.processes_per_s),
                "procs_running": opt_u64(self.cpu.procs_running),
                "procs_blocked": opt_u64(self.cpu.procs_blocked),
            },
            "engine": {
                "items_by_state": {
                    "waiting": self.engine.items_by_state.waiting,
                    "ready": self.engine.items_by_state.ready,
                    "running": self.engine.items_by_state.running,
                    "held": self.engine.items_by_state.held,
                    "terminal": self.engine.items_by_state.terminal,
                    "total": self.engine.items_by_state.total,
                },
                "landed_per_hour": {
                    "last_1h_count": self.engine.landed.last_1h_count,
                    "last_1h_per_hour": self.engine.landed.last_1h_per_hour,
                    "last_6h_count": self.engine.landed.last_6h_count,
                    "last_6h_per_hour": self.engine.landed.last_6h_per_hour,
                    "last_24h_count": self.engine.landed.last_24h_count,
                    "last_24h_per_hour": self.engine.landed.last_24h_per_hour,
                },
                "unfinished_by_reason": self.engine.unfinished_by_reason,
                "oldest_hold": match &self.engine.oldest_hold {
                    Some(h) => serde_json::json!({
                        "item": h.item,
                        "kind": h.kind,
                        "repo": h.repo,
                        "reason": h.reason,
                        "since": h.since,
                        "age_secs": h.age_secs,
                        "waiting_on": h.waiting_on,
                        "free_bytes": opt_u64(h.free_bytes),
                        "reservations_bytes": opt_u64(h.reservations_bytes),
                    }),
                    None => serde_json::Value::Null,
                },
                "faults_today": {
                    "count": self.engine.faults_today.len(),
                    "events": self.engine.faults_today,
                },
            },
            "workers": self.workers.iter().map(|w| serde_json::json!({
                "id": w.id,
                "class": w.class,
                "repo": w.repo,
                "work_id": w.work_id,
                "unit": w.unit,
                "state": w.state,
                "stoppable": w.stoppable,
                "reserved_kib": w.reserved_kib,
                "stop_kib": w.stop_kib,
                "memory_current_kib": opt_u64(w.memory_current_kib),
                "memory_committed_kib": opt_u64(w.memory_committed_kib),
                "memory_peak_kib": opt_u64(w.memory_peak_kib),
                "pids_current": opt_u64(w.pids_current),
                "pids_max": opt_u64(w.pids_max),
                "granted_at": w.granted_at,
                "armed_at": w.armed_at,
                "paused": w.paused,
                "paused_at": match &w.paused_at {
                    Some(ts) => serde_json::json!(ts),
                    None => serde_json::Value::Null,
                },
            })).collect::<Vec<_>>(),
            "stops_today": {
                "count": self.stops_today.len(),
                "events": self.stops_today.iter().map(StopEvent::to_value).collect::<Vec<_>>(),
            },
            "requeue": self.requeue.iter().map(RequeueEntry::to_value).collect::<Vec<_>>(),
        })
    }

    /// The human/bar text: one memory line, one line per worker, today's stops,
    /// and the requeued/blocked counts with their entries.
    pub fn format_text(&self) -> String {
        let mut out = String::new();
        let m = &self.memory;
        if let Some(reason) = &m.unreadable {
            out.push_str(&format!("memory: unreadable ({reason})\n"));
        } else {
            // Rate segments: a number with "/s" when the cache holds a previous
            // reading, otherwise "swapin: not available" (no "/s" tail). The
            // guard-floor figure stays in the JSON `guard_floor_kib` echo for
            // compatibility but is no longer printed on this line.
            let swapin = match m.swapin_per_s {
                Some(rate) => format!("swapin {}/s", format_rate_value(rate)),
                None => "swapin: not available".to_string(),
            };
            let swapout = match m.swapout_per_s {
                Some(rate) => format!("swapout {}/s", format_rate_value(rate)),
                None => "swapout: not available".to_string(),
            };
            let refaults_anon = match m.refault_anon_per_s {
                Some(rate) => format!("refaults-anon {}/s", format_rate_value(rate)),
                None => "refaults-anon: not available".to_string(),
            };
            out.push_str(&format!(
                "memory: free {}, reserved {}, budget {}, {swapin}, {swapout}, {refaults_anon}, pressure-full avg10 {:.2} %\n",
                format_gib(m.mem_available_kib.unwrap_or(0)),
                format_gib(m.reserved_kib),
                crate::admit::format_gib_signed(m.budget_kib.unwrap_or(0)),
                m.psi_full_avg10.unwrap_or(0.0),
            ));
        }
        // Host processors busy (from /proc/stat delta, never load average).
        if let Some(busy) = self.cpu.busy_pct {
            let idle = self.cpu.idle_pct.unwrap_or(0.0);
            let iowait = self.cpu.iowait_pct.unwrap_or(0.0);
            let steal = self.cpu.steal_pct.unwrap_or(0.0);
            let running = self
                .cpu
                .procs_running
                .map(|v| v.to_string())
                .unwrap_or_else(|| "-".to_string());
            let blocked = self
                .cpu
                .procs_blocked
                .map(|v| v.to_string())
                .unwrap_or_else(|| "-".to_string());
            out.push_str(&format!(
                "cpu: busy {busy:.1}% (idle {idle:.1}%, iowait {iowait:.1}%, steal {steal:.1}%), procs running {running} blocked {blocked}\n"
            ));
        } else if self.cpu.procs_running.is_some() || self.cpu.procs_blocked.is_some() {
            let running = self
                .cpu
                .procs_running
                .map(|v| v.to_string())
                .unwrap_or_else(|| "-".to_string());
            let blocked = self
                .cpu
                .procs_blocked
                .map(|v| v.to_string())
                .unwrap_or_else(|| "-".to_string());
            out.push_str(&format!(
                "cpu: busy not available, procs running {running} blocked {blocked}\n"
            ));
        } else {
            out.push_str("cpu: not available\n");
        }
        // Engine one-screen summary: items by state, landed/h, unfinished by reason, oldest hold.
        let s = &self.engine.items_by_state;
        let l = &self.engine.landed;
        out.push_str(&format!(
            "items: waiting {}, ready {}, running {}, held {}, terminal {} (total {})\n",
            s.waiting, s.ready, s.running, s.held, s.terminal, s.total
        ));
        out.push_str(&format!(
            "landed/h: 1h {:.1} ({}), 6h {:.1} ({}), 24h {:.1} ({})\n",
            l.last_1h_per_hour,
            l.last_1h_count,
            l.last_6h_per_hour,
            l.last_6h_count,
            l.last_24h_per_hour,
            l.last_24h_count
        ));
        if self.engine.unfinished_by_reason.is_empty() {
            out.push_str("unfinished by reason: none\n");
        } else {
            let parts: Vec<String> = self
                .engine
                .unfinished_by_reason
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            out.push_str(&format!("unfinished by reason: {}\n", parts.join(", ")));
        }
        match &self.engine.oldest_hold {
            Some(h) => out.push_str(&format!(
                "oldest hold: {} {} [{}] ({}, age {}s, waiting_on {})\n",
                h.kind, h.item, h.repo, h.reason, h.age_secs, h.waiting_on
            )),
            None => out.push_str("oldest hold: none\n"),
        }
        if !self.engine.faults_today.is_empty() {
            out.push_str(&format!(
                "engine faults today: {}\n",
                self.engine.faults_today.len()
            ));
        }
        out.push_str(&format!("workers: {}\n", self.workers.len()));
        for w in &self.workers {
            let label = w.work_id.as_deref().unwrap_or(&w.id);
            let repo = match &w.repo {
                Some(r) => format!(" [{r}]"),
                None => String::new(),
            };
            let current = match w.memory_current_kib {
                Some(v) => format_gib(v),
                None => "-".to_string(),
            };
            let committed = match w.memory_committed_kib {
                Some(v) => format_gib(v),
                None => "-".to_string(),
            };
            let peak = match w.memory_peak_kib {
                Some(v) => format_gib(v),
                None => "-".to_string(),
            };
            let pids = match (w.pids_current, w.pids_max) {
                (Some(cur), Some(max)) => format!("{cur}/{max}"),
                (Some(cur), None) => format!("{cur}/-"),
                _ => "-/-".to_string(),
            };
            let paused_suffix = if w.paused {
                match &w.paused_at {
                    Some(ts) => format!(" paused since {ts}"),
                    None => " paused".to_string(),
                }
            } else {
                String::new()
            };
            out.push_str(&format!(
                "  {label} {}{} {}{} reserved {} current {} committed {} peak {} pids {}\n",
                w.class,
                repo,
                w.state,
                paused_suffix,
                format_gib(w.reserved_kib),
                current,
                committed,
                peak,
                pids,
            ));
        }
        out.push_str(&format!("stops today: {}\n", self.stops_today.len()));
        for ev in &self.stops_today {
            let label = ev.work_id.as_deref().unwrap_or(&ev.id);
            out.push_str(&format!(
                "  {} {} {} {} {}\n",
                ev.ts,
                label,
                ev.class,
                ev.why.as_str(),
                format_gib(ev.memory_kib),
            ));
        }
        let requeued = self
            .requeue
            .iter()
            .filter(|e| e.status == requeue::RequeueStatus::Requeued)
            .count();
        let blocked = self
            .requeue
            .iter()
            .filter(|e| e.status == requeue::RequeueStatus::Blocked)
            .count();
        out.push_str(&format!("requeued: {requeued}, blocked: {blocked}\n"));
        if requeued > 0 || blocked > 0 {
            for e in &self.requeue {
                if e.status == requeue::RequeueStatus::Requeued
                    || e.status == requeue::RequeueStatus::Blocked
                {
                    out.push_str(&format!(
                        "  {} ({}, stops={}, {})\n",
                        e.work_id,
                        e.status.as_str(),
                        e.stop_count,
                        e.last_why.as_str(),
                    ));
                }
            }
        }
        out
    }
}

const STATUS_USAGE: &str = "usage: cida status [--json | --textfile <file>] [--state-dir <dir>] [--ledger-dir <dir>] [--config <path>] [--proc-root <dir>] [--cgroup-root <dir>] [settings flags]\nusage: cida guard status [--json] [--state-dir <dir>] [--ledger-dir <dir>] [--config <path>] [--proc-root <dir>] [--cgroup-root <dir>] [settings flags]";

fn status_usage_err(msg: &str) -> i32 {
    eprintln!("cida status: {msg}");
    eprintln!("{STATUS_USAGE}");
    2
}

fn resolve_status_ledger_dir(
    explicit: Option<&PathBuf>,
    state_dir_flag: Option<&PathBuf>,
    state_dir: &Path,
) -> Option<PathBuf> {
    if let Some(d) = explicit {
        return Some(d.clone());
    }
    if let Ok(v) = std::env::var("CIDA_LEDGER_DIR") {
        if !v.trim().is_empty() {
            return Some(PathBuf::from(v));
        }
    }
    if state_dir_flag.is_some() {
        // When an isolated `--state-dir` is supplied (such as in tests), only read a ledger
        // stored alongside it rather than leaking the host's default user ledger.
        if state_dir.join("ledger.log").exists() || state_dir.join("ledger.snap.json").exists() {
            return Some(state_dir.to_path_buf());
        }
        return None;
    }
    Some(crate::ledger::default_ledger_dir())
}

/// `cida status --textfile <file>`: the gauges the factory's alert rules read, for a metrics
/// collector's textfile directory, from the ledger and the dispatcher's `holds.json` and
/// `events.jsonl`. A ledger that is missing, or any of these that cannot be read, leaves the old
/// file as it is, so its time stamp ages and the lost reading is noticed.
fn write_textfile(
    file: &Path,
    ledger_dir: Option<&Path>,
    state_dir: &Path,
    now: i64,
) -> Result<(), String> {
    let dir = ledger_dir
        .filter(|d| d.join("ledger.log").exists() || d.join("ledger.snap.json").exists())
        .ok_or("no ledger to read")?;
    let state = load_store(dir).map_err(|e| e.to_string())?.state;
    let events = read_if_there(&holds::events_log_path(state_dir))?.unwrap_or_default();
    // A line that is being written is not one yet.
    let events: Vec<EngineFaultEvent> = events
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let snapshot = holds::holds_snapshot_path(state_dir);
    let last_pass = read_if_there(&snapshot)?
        .map(|text| serde_json::from_str::<holds::ActiveHoldsSnapshot>(&text))
        .transpose()
        .map_err(|e| format!("read {}: {e}", snapshot.display()))?
        .map(|snapshot| snapshot.updated_at);
    let since = crate::ledger::waiting_since(&state, now);
    let mut text = format!(
        "# HELP cida_status_timestamp_seconds When the ledger was last read.\n\
         # TYPE cida_status_timestamp_seconds gauge\n\
         cida_status_timestamp_seconds {now}\n\
         # HELP cida_work_waiting_since_timestamp_seconds Since when work waits and nothing starts, lands or fails; 0 when none does.\n\
         # TYPE cida_work_waiting_since_timestamp_seconds gauge\n\
         cida_work_waiting_since_timestamp_seconds {since}\n"
    );
    text.push_str(&crate::ledger::gauges(&state, &events, last_pass));
    // Renamed into place; the name of the unfinished file is not one the collector reads.
    let unfinished = file.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&unfinished, text)
        .and_then(|()| std::fs::rename(&unfinished, file))
        .map_err(|e| format!("write {}: {e}", file.display()))
}

fn read_if_there(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("read {}: {e}", path.display())),
    }
}

/// `cida status [--json]` (also `cida guard status [--json]`): one fast,
/// lock-free reading of the memory gate and dispatcher engine state. Exit 0 when
/// the memory reading is readable, 1 when it is unreadable (the report is still
/// printed), 2 on usage error. Accepts the standard settings flags plus
/// `--ledger-dir`, `--proc-root`, `--cgroup-root` and `--now-epoch <secs>`.
pub fn status_main(args: &[String]) -> i32 {
    let mut parsed = match crate::admit::parse_args(args, "status") {
        Ok(p) => p,
        Err(e) => return status_usage_err(&e),
    };
    let state_dir = crate::admit::state_dir_from(parsed.state_dir_flag.as_ref());
    if let Err(e) = crate::admit::use_seats(&mut parsed, &state_dir) {
        crate::admit::seats_refusal(&e);
    }
    let json = parsed.json;
    let settings = parsed.settings.clone();
    let ledger_dir = resolve_status_ledger_dir(
        parsed.ledger_dir.as_ref(),
        parsed.state_dir_flag.as_ref(),
        &state_dir,
    );
    let proc_root = crate::admit::proc_root_of(&parsed);
    let cgroup_root = crate::admit::cgroup_root_of(&parsed);
    let now = parsed.now_epoch.unwrap_or_else(reservations::now_epoch);
    if let Some(file) = &parsed.textfile {
        return match write_textfile(file, ledger_dir.as_deref(), &state_dir, now) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("cida status: {e}");
                1
            }
        };
    }
    let report = collect_status_with_ledger(
        &settings,
        &state_dir,
        ledger_dir.as_deref(),
        &proc_root,
        &cgroup_root,
        now,
    );
    if json {
        crate::admit::print_line(&report.to_json().to_string());
    } else {
        let text = report.format_text();
        let _ = write!(std::io::stdout(), "{text}");
    }
    if report.memory.unreadable.is_some() {
        1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admit::reservations::{ResState, Reservation};
    use crate::admit::{Request, Snapshot};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str) -> TempDir {
            let n = NEXT.fetch_add(1, Ordering::SeqCst);
            let dir =
                std::env::temp_dir().join(format!("cida-status-{name}-{n}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("temp dir");
            TempDir(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 2026-12-21T07:00:00Z.
    const NOW: i64 = 1_797_836_400;

    fn write_fake_proc(proc: &Path) {
        std::fs::create_dir_all(proc.join("pressure")).expect("mkdir");
        std::fs::create_dir_all(proc.join("spl/kstat/zfs")).expect("mkdir");
        std::fs::create_dir_all(proc.join("sys/kernel/random")).expect("mkdir");
        std::fs::write(proc.join("meminfo"), "MemAvailable: 56623104 kB\n").expect("w");
        std::fs::write(
            proc.join("pressure/memory"),
            "some avg10=0.00 avg60=0.08 avg300=0.00 total=1\n",
        )
        .expect("w");
        std::fs::write(
            proc.join("spl/kstat/zfs/arcstats"),
            "24 1 0x01 148 40256 1741276184 152451429050837\nname type data\nsize 4 4294967296\nc_min 4 1073741824\n",
        )
        .expect("w");
        std::fs::write(proc.join("sys/kernel/random/boot_id"), "b\n").expect("w");
    }

    fn armed_reservation(id: &str) -> Reservation {
        Reservation {
            id: id.to_string(),
            class: "builder".to_string(),
            peak_kib: 3145728,
            stop_kib: 4718592,
            owner_uid: 1000,
            boot_id: "b".to_string(),
            unit: reservations::unit_for(id),
            granted_at: NOW - 600,
            state: ResState::Armed,
            invocation_id: Some("inv-1".to_string()),
            cgroup: Some(format!("/user.slice/u/{}", reservations::unit_for(id))),
            cgroup_inode: Some(42),
            armed_at: Some(NOW - 500),
            repo: Some("example/repo".to_string()),
            work_id: Some("step-1".to_string()),
            tasks_max: 2500,
        }
    }

    fn write_armed_cgroup(root: &Path, id: &str) {
        let dir = reservations::cgroup_dir(
            root,
            &format!("/user.slice/u/{}", reservations::unit_for(id)),
        );
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("memory.current"), "2147483648\n").expect("w");
        std::fs::write(
            dir.join("memory.stat"),
            "anon 1610612736\nshmem 268435456\n",
        )
        .expect("w");
        std::fs::write(dir.join("memory.swap.current"), "536870912\n").expect("w");
        std::fs::write(dir.join("memory.peak"), "2684354560\n").expect("w");
        std::fs::write(dir.join("pids.current"), "42\n").expect("w");
        std::fs::write(dir.join("pids.max"), "max\n").expect("w");
    }

    #[test]
    fn collect_reports_worker_memory_stops_today_and_requeue() {
        let state = TempDir::new("collect");
        let proc = TempDir::new("proc");
        let cg = TempDir::new("cgroot");
        write_fake_proc(proc.path());
        write_armed_cgroup(cg.path(), "w1");
        reservations::save(
            state.path(),
            &reservations::Reservations {
                boot_id: "b".to_string(),
                last_admitted_at: None,
                items: vec![armed_reservation("w1")],
            },
        )
        .expect("save");
        let today = requeue::StopEvent {
            ts: "2026-12-21T06:59:00Z".to_string(),
            id: "t1".to_string(),
            unit: "cida-admit-t1.scope".to_string(),
            class: "builder".to_string(),
            repo: Some("example/repo".to_string()),
            work_id: Some("step-1".to_string()),
            why: requeue::StopReason::PressureYoungest,
            detail: "pressure".to_string(),
            memory_kib: 2359296,
            memory_current_kib: None,
            memory_peak_kib: None,
            reserved_kib: 3145728,
            pids_current: None,
            pids_max: 0,
            requeued: true,
            restart_blocked: false,
        };
        let yesterday = requeue::StopEvent {
            ts: "2026-12-20T07:00:00Z".to_string(),
            ..today.clone()
        };
        let settings = Settings::default();
        requeue::append_stop_event(
            &requeue::stops_events_path(&settings, state.path()),
            &yesterday,
        )
        .expect("append yesterday");
        requeue::append_stop_event(&requeue::stops_events_path(&settings, state.path()), &today)
            .expect("append today");
        requeue::record_stop_mark(state.path(), "step-9", &today).expect("mark requeued");
        let mut blocked_event = today.clone();
        blocked_event.ts = "2026-12-21T06:58:00Z".to_string();
        blocked_event.why = requeue::StopReason::PidsCeiling;
        requeue::record_stop_mark(state.path(), "step-9", &blocked_event).expect("mark blocked");

        let report = collect_status(&settings, state.path(), proc.path(), cg.path(), NOW);
        assert_eq!(report.timestamp, "2026-12-21T07:00:00Z");
        assert_eq!(report.today_utc, "2026-12-21");
        assert_eq!(report.memory.mem_available_kib, Some(56623104));
        assert_eq!(report.memory.arc_reclaimable_kib, 3145728);
        assert_eq!(report.memory.arc_credit_kib, 1572864);
        assert_eq!(report.memory.reserved_kib, 1310720);
        assert_eq!(report.memory.budget_kib, Some(56623104 + 1572864 - 1310720));
        assert_eq!(report.stops_today.len(), 1);
        assert_eq!(report.stops_today[0].work_id.as_deref(), Some("step-1"));
        assert_eq!(report.requeue.len(), 1);
        assert_eq!(report.requeue[0].status, requeue::RequeueStatus::Blocked);

        let w = &report.workers[0];
        assert_eq!(w.state, "armed");
        assert_eq!(w.memory_current_kib, Some(2097152));
        assert_eq!(w.memory_committed_kib, Some(2359296));
        assert_eq!(w.memory_peak_kib, Some(2621440));
        assert_eq!(w.pids_current, Some(42));
        assert_eq!(w.pids_max, Some(2500));

        let doc = report.to_json();
        assert_eq!(doc["timestamp"], serde_json::json!("2026-12-21T07:00:00Z"));
        assert_eq!(doc["stops_today"]["count"], serde_json::json!(1));
        assert_eq!(doc["workers"][0]["work_id"], serde_json::json!("step-1"));

        let text = report.format_text();
        assert!(text.contains("workers: 1"), "{text}");
        assert!(text.contains("step-1"), "{text}");
        assert!(text.contains("stops today: 1"), "{text}");
        assert!(text.contains("requeued: 0, blocked: 1"), "{text}");
        assert!(text.contains("step-9"), "{text}");
    }

    #[test]
    fn collect_unreadable_memory_keeps_workers_and_stops() {
        let state = TempDir::new("unreadable");
        let proc = TempDir::new("proc-unreadable");
        let cg = TempDir::new("cg-unreadable");
        write_fake_proc(proc.path());
        std::fs::remove_file(proc.path().join("meminfo")).expect("rm meminfo");
        write_armed_cgroup(cg.path(), "w1");
        reservations::save(
            state.path(),
            &reservations::Reservations {
                boot_id: "b".to_string(),
                last_admitted_at: None,
                items: vec![armed_reservation("w1")],
            },
        )
        .expect("save");
        let settings = Settings::default();
        let report = collect_status(&settings, state.path(), proc.path(), cg.path(), NOW);
        assert!(report.memory.unreadable.is_some());
        assert_eq!(report.memory.mem_available_kib, None);
        assert_eq!(report.memory.budget_kib, None);
        assert_eq!(report.workers.len(), 1);
        let text = report.format_text();
        assert!(text.contains("memory: unreadable ("), "{text}");
        assert!(text.contains("workers: 1"), "{text}");
    }

    #[test]
    fn collect_is_lock_free_while_a_writer_holds_the_lock() {
        let state = TempDir::new("lockfree");
        let proc = TempDir::new("proc-lockfree");
        let cg = TempDir::new("cg-lockfree");
        write_fake_proc(proc.path());
        write_armed_cgroup(cg.path(), "w1");
        reservations::save(
            state.path(),
            &reservations::Reservations {
                boot_id: "b".to_string(),
                last_admitted_at: None,
                items: vec![armed_reservation("w1")],
            },
        )
        .expect("save");
        let started = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let started2 = started.clone();
        let state_path = state.path().to_path_buf();
        // The writer holds the lock until it is told: a read that waits for the lock is then told
        // apart from a slow one without a time bound that a loaded machine can miss.
        let (release, until_released) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let mut told = false;
            let _ = reservations::with_reservations(&state_path, "b", |_| {
                started2.store(true, Ordering::SeqCst);
                told = until_released.recv_timeout(Duration::from_secs(60)).is_ok();
            });
            told
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !started.load(Ordering::SeqCst) {
            assert!(std::time::Instant::now() < deadline, "writer never started");
            std::thread::sleep(Duration::from_millis(2));
        }
        let settings = Settings::default();
        let report = collect_status(&settings, state.path(), proc.path(), cg.path(), NOW);
        let _ = release.send(());
        assert_eq!(report.workers.len(), 1);
        assert!(
            handle.join().expect("writer"),
            "collect_status returned only after the writer had given up the lock"
        );
    }

    fn write_vmstat(proc: &Path, pswpin: u64, refault_anon: u64) {
        std::fs::write(
            proc.join("vmstat"),
            format!("workingset_refault_anon {refault_anon}\npswpin {pswpin}\n"),
        )
        .expect("write vmstat");
    }

    fn write_swap_cache(state: &Path, recorded_at_epoch_s: i64, pswpin: u64, refault_anon: u64) {
        std::fs::write(
            state.join("status-swap-cache.json"),
            serde_json::json!({
                "recorded_at_epoch_s": recorded_at_epoch_s,
                "pswpin": pswpin,
                "workingset_refault_anon": refault_anon,
            })
            .to_string(),
        )
        .expect("write swap cache");
    }

    fn read_swap_cache_doc(state: &Path) -> serde_json::Value {
        let text = std::fs::read_to_string(state.join("status-swap-cache.json"))
            .expect("swap cache file written");
        serde_json::from_str(&text).expect("swap cache is valid JSON")
    }

    fn setup_armed(name: &str) -> (TempDir, TempDir, TempDir) {
        let state = TempDir::new(name);
        let proc = TempDir::new(&format!("{name}-proc"));
        let cg = TempDir::new(&format!("{name}-cg"));
        write_fake_proc(proc.path());
        write_armed_cgroup(cg.path(), "w1");
        reservations::save(
            state.path(),
            &reservations::Reservations {
                boot_id: "b".to_string(),
                last_admitted_at: None,
                items: vec![armed_reservation("w1")],
            },
        )
        .expect("save reservations");
        (state, proc, cg)
    }

    fn pause_event(id: &str, why: requeue::StopReason, ts: &str) -> requeue::StopEvent {
        requeue::StopEvent {
            ts: ts.to_string(),
            id: id.to_string(),
            unit: reservations::unit_for(id),
            class: "builder".to_string(),
            repo: Some("example/repo".to_string()),
            work_id: Some("step-1".to_string()),
            why,
            detail: "swap".to_string(),
            memory_kib: 2097152,
            memory_current_kib: None,
            memory_peak_kib: None,
            reserved_kib: 3145728,
            pids_current: None,
            pids_max: 0,
            requeued: false,
            restart_blocked: false,
        }
    }

    #[test]
    fn swap_cache_absent_rates_null_and_cache_written() {
        let (state, proc, cg) = setup_armed("cache-absent");
        write_vmstat(proc.path(), 1000, 200);
        let settings = Settings::default();
        let report = collect_status(&settings, state.path(), proc.path(), cg.path(), NOW);
        assert_eq!(report.memory.swapin_per_s, None);
        assert_eq!(report.memory.refault_anon_per_s, None);
        assert!(!report.memory.swap_active);
        let cache = read_swap_cache_doc(state.path());
        assert_eq!(cache["recorded_at_epoch_s"], serde_json::json!(NOW));
        assert_eq!(cache["pswpin"], serde_json::json!(1000));
        assert_eq!(cache["workingset_refault_anon"], serde_json::json!(200));
        let doc = report.to_json();
        assert_eq!(doc["memory"]["swapin_per_s"], serde_json::Value::Null);
        assert_eq!(doc["memory"]["refault_anon_per_s"], serde_json::Value::Null);
        assert_eq!(doc["memory"]["swap_active"], serde_json::json!(false));
    }

    #[test]
    fn swap_cache_seeded_gives_exact_rates_and_is_rewritten() {
        let (state, proc, cg) = setup_armed("cache-seeded");
        write_vmstat(proc.path(), 3000, 700);
        write_swap_cache(state.path(), NOW - 10, 1000, 200);
        let settings = Settings::default();
        let report = collect_status(&settings, state.path(), proc.path(), cg.path(), NOW);
        // pswpin +2000 over 10 s = 200/s; anon +500 over 10 s = 50/s.
        assert_eq!(report.memory.swapin_per_s, Some(200.0));
        assert_eq!(report.memory.refault_anon_per_s, Some(50.0));
        let cache = read_swap_cache_doc(state.path());
        assert_eq!(cache["recorded_at_epoch_s"], serde_json::json!(NOW));
        assert_eq!(cache["pswpin"], serde_json::json!(3000));
        assert_eq!(cache["workingset_refault_anon"], serde_json::json!(700));
        let text = report.format_text();
        assert!(text.contains("swapin 200/s"), "{text}");
        assert!(text.contains("refaults-anon 50/s"), "{text}");
        assert!(text.contains("pressure-full avg10 0.00 %"), "{text}");
        assert!(!text.contains("guard floor"), "{text}");
    }

    #[test]
    fn admission_pause_and_status_read_one_pressure_full_gate() {
        // One PSI-full reading (1.5) and one swap-in rate (5000/s, above every
        // gate below), three readers: admission, the guard's pause predicate and
        // `status` swap_active. At gate 1.0 all three say active; at gate 2.0 all
        // three say quiet. A reader with its own literal would disagree at 2.0.
        let start = std::time::Instant::now();
        let hist: Vec<super::super::watch::SwapSample> = [(0u64, 0u64, 0u64), (60, 300_000, 0)]
            .iter()
            .map(|(off, pswpin, anon)| super::super::watch::SwapSample {
                at: start + std::time::Duration::from_secs(*off),
                pswpin: Some(*pswpin),
                refault_anon: Some(*anon),
            })
            .collect();
        for (gate, active) in [(1.0, true), (2.0, false)] {
            let settings = Settings {
                swapin_gate_per_s: 1000.0,
                guard_swapin_gate_per_s: 1000.0,
                guard_swapin_window_s: 60,
                pressure_full_gate: gate,
                ..Settings::default()
            };
            // Guard pause predicate on the same history and PSI-full reading.
            let snap = Snapshot {
                mem_available: 64 * 1024 * 1024,
                arc_size: None,
                arc_c_min: None,
                psi_some_avg10: 0.0,
                psi_some_avg60: 0.0,
                psi_full_avg10: 1.5,
                psi_full_avg60: 0.0,
                refaults_per_s: None,
                refault_anon_per_s: Some(0.0),
                swapout_per_s: None,
                swapin_per_s: Some(5000.0),
                caller_current: None,
                caller_limit: None,
                caller_cgroup_path: None,
            };
            assert_eq!(
                super::super::watch::swap_actively_sustained(&snap, &hist, &settings),
                active,
                "guard pause at gate {gate}"
            );
            // Admission on the same snapshot.
            let request = Request {
                class: "builder".to_string(),
                peak_mib: Some(1024),
                want: 1024 * 1024,
                floor_slots: 0,
                running_slots: 0,
                cgroup: None,
                state_dir: std::env::temp_dir(),
                json: false,
                repo: None,
                work_id: None,
                reserved_kib: 0,
            };
            let decision = crate::admit::decide_with_reserved(
                &snap,
                &settings,
                &request,
                crate::admit::PeakSource::Declared(1024 * 1024),
                0,
            );
            assert_eq!(
                !decision.allow, active,
                "admission at gate {gate}: {decision:?}"
            );
            // Status `swap_active` on the same reading: seed the swap cache with
            // one earlier reading so a rate is measured.
            let (state, proc, cg) = setup_armed("three-reader");
            std::fs::write(
                proc.path().join("pressure/memory"),
                "some avg10=0.00 avg60=0.00 avg300=0.00 total=1\nfull avg10=1.50 avg60=0.00 avg300=0.00 total=0\n",
            )
            .expect("w");
            write_vmstat(proc.path(), 300_000, 0);
            write_swap_cache(state.path(), NOW - 60, 0, 0); // 5000/s over 60 s
            let report = collect_status(&settings, state.path(), proc.path(), cg.path(), NOW);
            assert_eq!(report.memory.swapin_per_s, Some(5000.0));
            assert_eq!(
                report.memory.swap_active, active,
                "status swap_active at gate {gate}"
            );
        }
    }

    #[test]
    fn swap_cache_stale_gives_null_rates() {
        let (state, proc, cg) = setup_armed("cache-stale");
        write_vmstat(proc.path(), 3000, 700);
        write_swap_cache(state.path(), NOW - 301, 1000, 200);
        let settings = Settings::default();
        let report = collect_status(&settings, state.path(), proc.path(), cg.path(), NOW);
        assert_eq!(report.memory.swapin_per_s, None);
        assert_eq!(report.memory.refault_anon_per_s, None);
        assert!(!report.memory.swap_active);
        // The stale cache is still replaced by the current reading.
        let cache = read_swap_cache_doc(state.path());
        assert_eq!(cache["recorded_at_epoch_s"], serde_json::json!(NOW));
    }

    #[test]
    fn swap_cache_counter_reset_gives_null_rates() {
        let (state, proc, cg) = setup_armed("cache-reset");
        write_vmstat(proc.path(), 100, 20);
        write_swap_cache(state.path(), NOW - 10, 5000, 900);
        let settings = Settings::default();
        let report = collect_status(&settings, state.path(), proc.path(), cg.path(), NOW);
        assert_eq!(report.memory.swapin_per_s, None);
        assert_eq!(report.memory.refault_anon_per_s, None);
        assert!(!report.memory.swap_active);
    }

    #[test]
    fn swap_cache_corrupt_gives_null_rates_and_is_rewritten() {
        let (state, proc, cg) = setup_armed("cache-corrupt");
        write_vmstat(proc.path(), 3000, 700);
        std::fs::write(state.path().join("status-swap-cache.json"), "not json")
            .expect("write corrupt cache");
        let settings = Settings::default();
        let report = collect_status(&settings, state.path(), proc.path(), cg.path(), NOW);
        assert_eq!(report.memory.swapin_per_s, None);
        assert_eq!(report.memory.refault_anon_per_s, None);
        let cache = read_swap_cache_doc(state.path());
        assert_eq!(cache["recorded_at_epoch_s"], serde_json::json!(NOW));
        assert_eq!(cache["pswpin"], serde_json::json!(3000));
    }

    fn swap_active_case(name: &str, cur_pswpin: u64, cur_anon: u64, psi_full_avg10: f64) -> bool {
        let (state, proc, cg) = setup_armed(name);
        write_vmstat(proc.path(), cur_pswpin, cur_anon);
        // Cache 10 s ago at pswpin 1000 / anon 200; gate is 100/s below.
        write_swap_cache(state.path(), NOW - 10, 1000, 200);
        std::fs::write(
            proc.path().join("pressure/memory"),
            format!(
                "some avg10=1.00 avg60=2.00 total=9\nfull avg10={psi_full_avg10:.2} avg60=0.00 total=7\n"
            ),
        )
        .expect("write pressure");
        let settings = Settings {
            swapin_gate_per_s: 100.0,
            ..Settings::default()
        };
        let report = collect_status(&settings, state.path(), proc.path(), cg.path(), NOW);
        assert_eq!(report.memory.swapin_gate_per_s, 100.0);
        assert_eq!(
            report.memory.guard_swapin_gate_per_s,
            settings.guard_swapin_gate_per_s
        );
        report.memory.swap_active
    }

    #[test]
    fn swap_active_predicate_follows_the_sensor_rule() {
        // At gate (100/s) with anon refaults advancing: active.
        assert!(swap_active_case("active-anon", 2000, 300, 0.0));
        // At gate alone (no anon advance, no full pressure): not active.
        assert!(!swap_active_case("active-alone", 2000, 200, 0.0));
        // At gate with PSI full confirming (no anon advance): active.
        assert!(swap_active_case("active-full", 2000, 200, 5.0));
        // Below gate (50/s) even with full pressure and anon refaults: not active.
        assert!(!swap_active_case("active-below", 1500, 300, 5.0));
    }

    #[test]
    fn budget_subtracts_no_reserve_and_reports_zero() {
        let (state, proc, cg) = setup_armed("budget");
        let settings = Settings::default();
        let report = collect_status(&settings, state.path(), proc.path(), cg.path(), NOW);
        assert_eq!(report.memory.reserve_kib, 0);
        assert_eq!(report.memory.budget_kib, Some(56623104 + 1572864 - 1310720));
        assert_eq!(report.memory.psi_full_avg10, Some(0.0));
        assert_eq!(report.memory.psi_full_avg60, Some(0.0));
        let doc = report.to_json();
        assert_eq!(doc["memory"]["reserve_kib"], serde_json::json!(0));
        assert_eq!(doc["memory"]["psi_full_avg10"], serde_json::json!(0.0));
        assert_eq!(doc["memory"]["psi_full_avg60"], serde_json::json!(0.0));
        assert_eq!(
            doc["memory"]["swapin_gate_per_s"],
            serde_json::json!(settings.swapin_gate_per_s)
        );
        assert_eq!(
            doc["memory"]["guard_swapin_gate_per_s"],
            serde_json::json!(settings.guard_swapin_gate_per_s)
        );
    }

    #[test]
    fn paused_worker_from_pause_event_without_resume() {
        let (state, proc, cg) = setup_armed("paused");
        let settings = Settings::default();
        requeue::append_stop_event(
            &requeue::stops_events_path(&settings, state.path()),
            &pause_event(
                "w1",
                requeue::StopReason::PausedActiveSwap,
                "2026-12-21T06:50:00Z",
            ),
        )
        .expect("append pause");
        let report = collect_status(&settings, state.path(), proc.path(), cg.path(), NOW);
        let w = &report.workers[0];
        assert_eq!(w.state, "armed");
        assert!(w.paused);
        assert_eq!(w.paused_at.as_deref(), Some("2026-12-21T06:50:00Z"));
        let doc = report.to_json();
        assert_eq!(doc["workers"][0]["paused"], serde_json::json!(true));
        assert_eq!(
            doc["workers"][0]["paused_at"],
            serde_json::json!("2026-12-21T06:50:00Z")
        );
        let text = report.format_text();
        assert!(text.contains("paused since 2026-12-21T06:50:00Z"), "{text}");
    }

    #[test]
    fn paused_cleared_by_resume_and_set_by_later_pause() {
        // Pause then resume: not paused.
        let (state, proc, cg) = setup_armed("paused-resumed");
        let settings = Settings::default();
        let path = requeue::stops_events_path(&settings, state.path());
        requeue::append_stop_event(
            &path,
            &pause_event(
                "w1",
                requeue::StopReason::PausedActiveSwap,
                "2026-12-21T06:40:00Z",
            ),
        )
        .expect("append pause");
        requeue::append_stop_event(
            &path,
            &pause_event(
                "w1",
                requeue::StopReason::ResumedSwapQuiet,
                "2026-12-21T06:45:00Z",
            ),
        )
        .expect("append resume");
        let report = collect_status(&settings, state.path(), proc.path(), cg.path(), NOW);
        assert!(!report.workers[0].paused);
        assert_eq!(report.workers[0].paused_at, None);

        // Resume then pause: paused, with the later pause timestamp.
        let (state, proc, cg) = setup_armed("paused-again");
        let settings = Settings::default();
        let path = requeue::stops_events_path(&settings, state.path());
        requeue::append_stop_event(
            &path,
            &pause_event(
                "w1",
                requeue::StopReason::ResumedSwapQuiet,
                "2026-12-21T06:40:00Z",
            ),
        )
        .expect("append resume");
        requeue::append_stop_event(
            &path,
            &pause_event(
                "w1",
                requeue::StopReason::PausedActiveSwap,
                "2026-12-21T06:55:00Z",
            ),
        )
        .expect("append pause");
        let report = collect_status(&settings, state.path(), proc.path(), cg.path(), NOW);
        assert!(report.workers[0].paused);
        assert_eq!(
            report.workers[0].paused_at.as_deref(),
            Some("2026-12-21T06:55:00Z")
        );
    }

    #[test]
    fn paused_ignores_unknown_ids_and_unreadable_events() {
        // A pause event for an unknown id does not pause the listed worker.
        let (state, proc, cg) = setup_armed("paused-unknown");
        let settings = Settings::default();
        requeue::append_stop_event(
            &requeue::stops_events_path(&settings, state.path()),
            &pause_event(
                "other",
                requeue::StopReason::PausedActiveSwap,
                "2026-12-21T06:50:00Z",
            ),
        )
        .expect("append pause");
        let report = collect_status(&settings, state.path(), proc.path(), cg.path(), NOW);
        assert!(!report.workers[0].paused);
        assert_eq!(report.workers[0].paused_at, None);

        // An unreadable events file (a directory where the file belongs):
        // every worker reads as not paused.
        let (state, proc, cg) = setup_armed("paused-unreadable");
        let events_dir = state.path().join("events-dir");
        std::fs::create_dir_all(&events_dir).expect("mkdir events dir");
        let settings = Settings {
            stops_events_file: Some(events_dir.to_string_lossy().into_owned()),
            ..Settings::default()
        };
        let report = collect_status(&settings, state.path(), proc.path(), cg.path(), NOW);
        assert!(!report.workers[0].paused);
        assert_eq!(report.workers[0].paused_at, None);
        assert!(report.stops_today.is_empty());
    }

    #[test]
    fn paused_pending_worker_is_not_shown_paused() {
        let state = TempDir::new("paused-pending");
        let proc = TempDir::new("paused-pending-proc");
        let cg = TempDir::new("paused-pending-cg");
        write_fake_proc(proc.path());
        write_armed_cgroup(cg.path(), "w1");
        let mut pending = armed_reservation("p1");
        pending.state = ResState::Pending;
        pending.cgroup = None;
        pending.cgroup_inode = None;
        pending.armed_at = None;
        pending.invocation_id = None;
        pending.work_id = None;
        pending.repo = None;
        pending.tasks_max = 0;
        pending.granted_at = NOW - 10;
        reservations::save(
            state.path(),
            &reservations::Reservations {
                boot_id: "b".to_string(),
                last_admitted_at: None,
                items: vec![armed_reservation("w1"), pending],
            },
        )
        .expect("save reservations");
        let settings = Settings::default();
        let path = requeue::stops_events_path(&settings, state.path());
        requeue::append_stop_event(
            &path,
            &pause_event(
                "p1",
                requeue::StopReason::PausedActiveSwap,
                "2026-12-21T06:50:00Z",
            ),
        )
        .expect("append pause for pending");
        let report = collect_status(&settings, state.path(), proc.path(), cg.path(), NOW);
        let paused_pending = report
            .workers
            .iter()
            .find(|w| w.id == "p1")
            .expect("pending worker listed");
        assert_eq!(paused_pending.state, "pending");
        assert!(!paused_pending.paused);
        assert_eq!(paused_pending.paused_at, None);
    }

    #[test]
    fn human_line_without_cache_says_swapin_not_available() {
        let (state, proc, cg) = setup_armed("human-nocache");
        write_vmstat(proc.path(), 1000, 200);
        let settings = Settings::default();
        let report = collect_status(&settings, state.path(), proc.path(), cg.path(), NOW);
        let text = report.format_text();
        assert!(text.contains("swapin: not available"), "{text}");
        assert!(text.contains("refaults-anon: not available"), "{text}");
        assert!(text.contains("pressure-full avg10 0.00 %"), "{text}");
    }
}
