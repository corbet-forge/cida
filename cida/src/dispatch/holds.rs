//! Hold logging and 5-second stall self-check for the `cida run` dispatcher.
//!
//! - When a ready item is first held, or the reason of its hold changes, one JSON line is
//!   appended to `<state_dir>/holds.jsonl` with: item, reason, since when, free bytes, reservations,
//!   requested bytes, and the lock or prerequisite it waits on.
//! - The current active hold set is atomically written to `<state_dir>/holds.json` so
//!   `cida status` can inspect unfinished holds and the oldest hold lock-free.
//! - If a ready item fits admission and stays unstarted for `stall_fault_secs` (default 5 s),
//!   [`SelfCheckTracker`] records an `engine_fault` event to `<state_dir>/events.jsonl` and
//!   triggers immediate reconciliation.

use crate::admit::peaks::format_iso8601_utc;
use crate::admit::requeue::append_line;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// One recorded hold for a ready item that was not started.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HoldEntry {
    pub item: String,
    pub kind: String,
    pub repo: String,
    pub reason: String,
    /// Epoch seconds when this item first entered this hold.
    pub since: i64,
    /// Epoch seconds of this dispatch observation.
    pub recorded_at: i64,
    /// Effective free headroom bytes (`H * 1024`).
    pub free_bytes: u64,
    /// Outstanding startup reservations in bytes (`B * 1024`).
    pub reservations_bytes: u64,
    /// Job's own startup allowance in bytes (`A * 1024`).
    pub requested_bytes: u64,
    /// Lock holder, prerequisite, executor name, or pressure/memory detail waited on.
    pub waiting_on: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    pub psi_full_pct: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swapout_mib_per_s: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swapin_mib_per_s: Option<f64>,
    pub next_wakeup_epoch: i64,
}

/// Atomic lock-free snapshot of currently active dispatcher holds (`holds.json`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ActiveHoldsSnapshot {
    pub updated_at: i64,
    pub holds: Vec<HoldEntry>,
}

/// `heartbeat.json`: written about once a second for as long as the dispatcher's loop turns.
/// A reader that finds it old knows the dispatcher is dead or stuck.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Heartbeat {
    /// Epoch seconds of the last turn.
    pub heartbeat_at: i64,
    pub pid: u32,
}

pub fn heartbeat_path(state_dir: &Path) -> PathBuf {
    state_dir.join("heartbeat.json")
}

/// Best effort: a heartbeat that cannot be written goes stale, which is what it is for.
pub fn write_heartbeat(state_dir: &Path, now: i64) {
    let beat = Heartbeat {
        heartbeat_at: now,
        pid: std::process::id(),
    };
    let tmp = state_dir.join(".heartbeat.json.tmp");
    let written = serde_json::to_vec(&beat)
        .map_err(std::io::Error::from)
        .and_then(|raw| fs::write(&tmp, raw))
        .and_then(|()| fs::rename(&tmp, heartbeat_path(state_dir)));
    if let Err(e) = written {
        eprintln!("cida run: cannot write the heartbeat: {e}");
    }
}

/// Event recorded when a fitting ready item stays unstarted for `>= stall_fault_secs` (5 s)
/// or when a failure/non-landing reason class keeps growing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EngineFaultEvent {
    pub ts: String,
    pub epoch: i64,
    pub event: String,
    pub code: String,
    pub item: String,
    pub kind: String,
    pub repo: String,
    pub unstarted_secs: i64,
    pub free_bytes: u64,
    pub reservations_bytes: u64,
    pub allowance_bytes: u64,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_class: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class_count: Option<usize>,
}

pub fn holds_log_path(state_dir: &Path) -> PathBuf {
    state_dir.join("holds.jsonl")
}

pub fn holds_snapshot_path(state_dir: &Path) -> PathBuf {
    state_dir.join("holds.json")
}

pub fn events_log_path(state_dir: &Path) -> PathBuf {
    state_dir.join("events.jsonl")
}

/// Lock-free read of active holds (`holds.json`) for `cida status`.
pub fn load_active_holds(state_dir: &Path) -> Vec<HoldEntry> {
    let Ok(raw) = fs::read_to_string(holds_snapshot_path(state_dir)) else {
        return Vec::new();
    };
    serde_json::from_str::<ActiveHoldsSnapshot>(&raw)
        .map(|s| s.holds)
        .unwrap_or_default()
}

/// Lock-free read of engine fault events (`events.jsonl`) for `cida status`.
pub fn load_engine_faults(state_dir: &Path) -> Vec<EngineFaultEvent> {
    let Ok(raw) = fs::read_to_string(events_log_path(state_dir)) else {
        return Vec::new();
    };
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<EngineFaultEvent>(l).ok())
        .collect()
}

/// Manages active hold timestamps (`since`), append-only `holds.jsonl`, atomic `holds.json`,
/// and `events.jsonl`.
#[derive(Debug, Clone)]
pub struct HoldStore {
    state_dir: PathBuf,
    active: BTreeMap<String, HoldEntry>,
}

impl HoldStore {
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        let dir = state_dir.into();
        let mut active = BTreeMap::new();
        for h in load_active_holds(&dir) {
            active.insert(h.item.clone(), h);
        }
        HoldStore {
            state_dir: dir,
            active,
        }
    }

    /// Record one hold observation for an unstarted ready item: preserves `since` while the
    /// same `(item, reason)` persists, updates the in-memory map, and appends one line to
    /// `<state_dir>/holds.jsonl`.
    pub fn record_hold(&mut self, mut entry: HoldEntry) -> Result<HoldEntry, String> {
        // The log holds changes, not passes: an unchanged hold must not fill the disk.
        if let Some(prev) = self.active.get(&entry.item) {
            if prev.reason == entry.reason {
                entry.since = prev.since;
                self.active.insert(entry.item.clone(), entry.clone());
                return Ok(entry);
            }
        }
        let line =
            serde_json::to_string(&entry).map_err(|e| format!("serialize hold entry: {e}"))?;
        fs::create_dir_all(&self.state_dir)
            .map_err(|e| format!("create state dir {}: {e}", self.state_dir.display()))?;
        let path = holds_log_path(&self.state_dir);
        append_line(&path, &line).map_err(|e| format!("append to {}: {e}", path.display()))?;
        self.active.insert(entry.item.clone(), entry.clone());
        Ok(entry)
    }

    /// Remove any item that is no longer held (e.g. started or no longer ready) and atomically
    /// persist `<state_dir>/holds.json`.
    pub fn sync_active(&mut self, still_held: &BTreeSet<String>, now: i64) -> Result<(), String> {
        self.active.retain(|id, _| still_held.contains(id));
        fs::create_dir_all(&self.state_dir)
            .map_err(|e| format!("create state dir {}: {e}", self.state_dir.display()))?;
        let snap = ActiveHoldsSnapshot {
            updated_at: now,
            holds: self.active.values().cloned().collect(),
        };
        let encoded =
            serde_json::to_string_pretty(&snap).map_err(|e| format!("serialize holds: {e}"))?;
        let target = holds_snapshot_path(&self.state_dir);
        let tmp = self
            .state_dir
            .join(format!(".holds.json.tmp.{}", std::process::id()));
        fs::write(&tmp, format!("{encoded}\n"))
            .map_err(|e| format!("write {}: {e}", tmp.display()))?;
        fs::rename(&tmp, &target)
            .map_err(|e| format!("rename {} -> {}: {e}", tmp.display(), target.display()))?;
        Ok(())
    }

    pub fn active_holds(&self) -> Vec<HoldEntry> {
        self.active.values().cloned().collect()
    }

    /// Append one [`EngineFaultEvent`] to `<state_dir>/events.jsonl`.
    pub fn record_fault(&self, fault: &EngineFaultEvent) -> Result<(), String> {
        fs::create_dir_all(&self.state_dir)
            .map_err(|e| format!("create state dir {}: {e}", self.state_dir.display()))?;
        let path = events_log_path(&self.state_dir);
        let line =
            serde_json::to_string(fault).map_err(|e| format!("serialize fault event: {e}"))?;
        append_line(&path, &line).map_err(|e| format!("append to {}: {e}", path.display()))?;
        Ok(())
    }
}

/// Candidate information passed to [`SelfCheckTracker`] for a ready item that fits admission
/// yet stayed unstarted after a dispatch pass.
#[derive(Debug, Clone)]
pub struct FittingUnstarted {
    pub item: String,
    pub kind: String,
    pub repo: String,
    pub free_bytes: u64,
    pub reservations_bytes: u64,
    pub allowance_bytes: u64,
    pub detail: String,
}

#[derive(Debug, Clone, Copy)]
struct TrackedStall {
    first_seen: i64,
    last_fault_emitted: Option<i64>,
}

/// Self-check: if a ready item fits admission and stays unstarted for `>= stall_fault_secs`
/// (default 5 seconds), raise an [`EngineFaultEvent`].
#[derive(Debug, Clone)]
pub struct SelfCheckTracker {
    stall_fault_secs: i64,
    tracked: BTreeMap<String, TrackedStall>,
}

impl SelfCheckTracker {
    pub fn new(stall_fault_secs: i64) -> Self {
        SelfCheckTracker {
            stall_fault_secs: stall_fault_secs.max(1),
            tracked: BTreeMap::new(),
        }
    }

    /// Update tracked fitting-but-unstarted ready items at epoch `now` and return any new
    /// [`EngineFaultEvent`]s raised on this check.
    pub fn observe(
        &mut self,
        fitting_unstarted: &[FittingUnstarted],
        now: i64,
    ) -> Vec<EngineFaultEvent> {
        let current_ids: BTreeSet<&str> =
            fitting_unstarted.iter().map(|c| c.item.as_str()).collect();
        self.tracked
            .retain(|id, _| current_ids.contains(id.as_str()));

        let mut faults = Vec::new();
        for cand in fitting_unstarted {
            let entry = self
                .tracked
                .entry(cand.item.clone())
                .or_insert(TrackedStall {
                    first_seen: now,
                    last_fault_emitted: None,
                });
            let elapsed = now.saturating_sub(entry.first_seen);
            if elapsed >= self.stall_fault_secs {
                let should_emit = match entry.last_fault_emitted {
                    None => true,
                    Some(prev) => now.saturating_sub(prev) >= self.stall_fault_secs,
                };
                if should_emit {
                    entry.last_fault_emitted = Some(now);
                    faults.push(EngineFaultEvent {
                        ts: format_iso8601_utc(now),
                        epoch: now,
                        event: "engine_fault".to_string(),
                        code: "ready_item_fitting_unstarted".to_string(),
                        item: cand.item.clone(),
                        kind: cand.kind.clone(),
                        repo: cand.repo.clone(),
                        unstarted_secs: elapsed,
                        free_bytes: cand.free_bytes,
                        reservations_bytes: cand.reservations_bytes,
                        allowance_bytes: cand.allowance_bytes,
                        detail: cand.detail.clone(),
                        reason_class: None,
                        class_count: None,
                    });
                }
            }
        }
        faults
    }

    pub fn clear(&mut self, item_id: &str) {
        self.tracked.remove(item_id);
    }
}

#[derive(Debug, Clone, Default)]
struct ReasonClassHistory {
    /// Timestamps (epoch seconds) of recent failures in this reason class.
    timestamps: Vec<i64>,
    /// Cumulative failures seen in this reason class since startup.
    total_seen: usize,
    /// Value of `total_seen` at the last emitted fault event.
    last_emitted_total: usize,
}

/// Tracks failure / non-landing reason classes across completions and raises an
/// [`EngineFaultEvent`] (`code = "growing_failure_reason_class"`) as soon as a reason class
/// reaches `threshold` within `window_secs` and keeps growing.
#[derive(Debug, Clone)]
pub struct ReasonClassTracker {
    threshold: usize,
    window_secs: i64,
    classes: BTreeMap<String, ReasonClassHistory>,
}

impl ReasonClassTracker {
    pub fn new(threshold: usize, window_secs: i64) -> Self {
        ReasonClassTracker {
            threshold: threshold.max(2),
            window_secs: window_secs.max(1),
            classes: BTreeMap::new(),
        }
    }

    /// Observe one failure/non-landing outcome for `(reason_class, item, kind, repo, detail)`
    /// at epoch `now`. Returns `Some(EngineFaultEvent)` when the class reaches `threshold`
    /// inside the rolling window and has grown by at least `threshold` since the previous alert.
    pub fn observe(
        &mut self,
        reason_class: &str,
        item: &str,
        kind: &str,
        repo: &str,
        detail: &str,
        now: i64,
    ) -> Option<EngineFaultEvent> {
        let hist = self.classes.entry(reason_class.to_string()).or_default();
        hist.timestamps
            .retain(|&t| now.saturating_sub(t) <= self.window_secs);
        hist.timestamps.push(now);
        hist.total_seen += 1;

        let window_count = hist.timestamps.len();
        let growth_since_last = hist.total_seen.saturating_sub(hist.last_emitted_total);
        if window_count >= self.threshold && growth_since_last >= self.threshold {
            hist.last_emitted_total = hist.total_seen;
            return Some(EngineFaultEvent {
                ts: format_iso8601_utc(now),
                epoch: now,
                event: "engine_fault".to_string(),
                code: "growing_failure_reason_class".to_string(),
                item: item.to_string(),
                kind: kind.to_string(),
                repo: repo.to_string(),
                unstarted_secs: 0,
                free_bytes: 0,
                reservations_bytes: 0,
                allowance_bytes: 0,
                detail: format!(
                    "reason class '{reason_class}' grew to {window_count} in last {}s (total {}): {detail}",
                    self.window_secs, hist.total_seen
                ),
                reason_class: Some(reason_class.to_string()),
                class_count: Some(window_count),
            });
        }
        None
    }

    pub fn window_count(&self, reason_class: &str, now: i64) -> usize {
        self.classes
            .get(reason_class)
            .map(|h| {
                h.timestamps
                    .iter()
                    .filter(|&&t| now.saturating_sub(t) <= self.window_secs)
                    .count()
            })
            .unwrap_or(0)
    }
}
