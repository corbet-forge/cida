//! Structured stop records (`stops.jsonl`) and the requeue-once mark (`requeue.json`).
//!
//! Every stop the watcher (`cida admit watch` / `cida guard`) sends is appended as one
//! compact JSON line to `stops.jsonl` (see [`StopEvent`]), alongside the human-readable
//! `stops.log` line. When the stopped scope carried a `--work-id`, the stop also writes a
//! requeue mark: the work goes back into its queue exactly once ([`RequeueStatus::Requeued`]).
//! A blind `cida admit` / `cida admit run` for a marked work-id is refused (`stop-marked`);
//! passing `--from-requeue` consumes the single requeue ([`RequeueStatus::Retrying`]), and a
//! clean exit of that retry clears the mark. A second stop of the same work-id blocks it
//! ([`RequeueStatus::Blocked`]) until `cida guard clear <work-id>` removes the mark.
//!
//! `requeue.json` is written atomically (temp file + rename) under `requeue.lock`, like
//! `reservations.json`; a corrupt file is moved aside to `requeue.json.bad`. Readers use
//! [`peek_requeue`], a lock-free snapshot that never blocks behind a writer.

use crate::admit::peaks;
use crate::admit::Settings;
use serde_json::{Map, Value};
use std::io::{Seek as _, SeekFrom, Write as _};
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};

/// Why the watcher stopped a scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// Committed memory stayed over the stop threshold for `stop_samples` evaluations.
    OverReservation,
    /// A PSI pressure event fired below the guard floor and this scope exceeded its
    /// reservation (committed − peak) by the most. Legacy: no longer produced (the
    /// guard pauses on sustained active swap instead), kept so old `stops.jsonl`
    /// lines still parse.
    PressureOverReservation,
    /// A PSI pressure event fired below the guard floor, no scope exceeded its reservation,
    /// and this was the youngest stoppable scope. Legacy: no longer produced, kept
    /// so old `stops.jsonl` lines still parse.
    PressureYoungest,
    /// The scope hit its process ceiling (`pids.events` max counter, or `pids.current`
    /// over `tasks_max`): stopped at once, in a single sample.
    PidsCeiling,
    /// Swap stayed active for over the guard window: the youngest factory scope was
    /// paused (SIGSTOP), not stopped — no requeue mark, the reservation stays armed.
    PausedActiveSwap,
    /// Swap went quiet again: a scope paused for sustained active swap was resumed
    /// (SIGCONT).
    ResumedSwapQuiet,
}

impl StopReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            StopReason::OverReservation => "over_reservation",
            StopReason::PressureOverReservation => "pressure_over_reservation",
            StopReason::PressureYoungest => "pressure_youngest",
            StopReason::PidsCeiling => "pids_ceiling",
            StopReason::PausedActiveSwap => "paused_active_swap",
            StopReason::ResumedSwapQuiet => "resumed_swap_quiet",
        }
    }

    pub fn from_wire(text: &str) -> Option<StopReason> {
        match text {
            "over_reservation" => Some(StopReason::OverReservation),
            "pressure_over_reservation" => Some(StopReason::PressureOverReservation),
            "pressure_youngest" => Some(StopReason::PressureYoungest),
            "pids_ceiling" => Some(StopReason::PidsCeiling),
            "paused_active_swap" => Some(StopReason::PausedActiveSwap),
            "resumed_swap_quiet" => Some(StopReason::ResumedSwapQuiet),
            _ => None,
        }
    }
}

/// One structured stop record: who was stopped, why, and the numbers at the stop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopEvent {
    /// When the stop happened, UTC ISO-8601 (`peaks::utc_now_iso8601()`).
    pub ts: String,
    /// The reservation id (`cida-admit-<id>.scope`).
    pub id: String,
    pub unit: String,
    pub class: String,
    pub repo: Option<String>,
    pub work_id: Option<String>,
    pub why: StopReason,
    pub detail: String,
    /// Committed KiB (anon + shmem + swap) when the stop was decided.
    pub memory_kib: u64,
    pub memory_current_kib: Option<u64>,
    pub memory_peak_kib: Option<u64>,
    /// The reservation's own peak (its learned/declared reservation), in KiB.
    pub reserved_kib: u64,
    pub pids_current: Option<u64>,
    /// `pids.max` of the scope at the stop; 0 when unlimited or unreadable.
    pub pids_max: u64,
    /// Whether this stop put the work `work_id` back in its queue (first stop only).
    pub requeued: bool,
    /// Whether this stop blocked the work's restart (second stop).
    pub restart_blocked: bool,
}

fn opt_str(v: &Option<String>) -> Value {
    match v {
        Some(s) => Value::String(s.clone()),
        None => Value::Null,
    }
}

fn opt_u64(v: Option<u64>) -> Value {
    match v {
        Some(n) => Value::from(n),
        None => Value::Null,
    }
}

impl StopEvent {
    pub fn to_value(&self) -> Value {
        serde_json::json!({
            "ts": self.ts,
            "id": self.id,
            "unit": self.unit,
            "class": self.class,
            "repo": opt_str(&self.repo),
            "work_id": opt_str(&self.work_id),
            "why": self.why.as_str(),
            "detail": self.detail,
            "memory_kib": self.memory_kib,
            "memory_current_kib": opt_u64(self.memory_current_kib),
            "memory_peak_kib": opt_u64(self.memory_peak_kib),
            "reserved_kib": self.reserved_kib,
            "pids_current": opt_u64(self.pids_current),
            "pids_max": self.pids_max,
            "requeued": self.requeued,
            "restart_blocked": self.restart_blocked,
        })
    }

    /// Parse one `stops.jsonl` line; `None` when it is not a stop record.
    pub fn parse(line: &str) -> Option<StopEvent> {
        let doc: Value = serde_json::from_str(line).ok()?;
        let obj = doc.as_object()?;
        let get_str = |k: &str| obj.get(k).and_then(Value::as_str).map(str::to_string);
        let get_u64 = |k: &str| obj.get(k).and_then(Value::as_u64);
        Some(StopEvent {
            ts: get_str("ts").unwrap_or_default(),
            id: get_str("id")?,
            unit: get_str("unit")?,
            class: get_str("class")?,
            repo: get_str("repo"),
            work_id: get_str("work_id"),
            why: StopReason::from_wire(&get_str("why")?)?,
            detail: get_str("detail").unwrap_or_default(),
            memory_kib: get_u64("memory_kib")?,
            memory_current_kib: get_u64("memory_current_kib"),
            memory_peak_kib: get_u64("memory_peak_kib"),
            reserved_kib: get_u64("reserved_kib")?,
            pids_current: get_u64("pids_current"),
            pids_max: get_u64("pids_max").unwrap_or(0),
            requeued: obj
                .get("requeued")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            restart_blocked: obj
                .get("restart_blocked")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    }
}

/// The structured stops file: the `stops_events_file` setting, else `<state_dir>/stops.jsonl`.
pub fn stops_events_path(settings: &Settings, state_dir: &Path) -> PathBuf {
    match &settings.stops_events_file {
        Some(p) if !p.trim().is_empty() => PathBuf::from(p),
        _ => state_dir.join("stops.jsonl"),
    }
}

/// Append one stop event as a compact JSON line (creating parent directories when needed).
pub fn append_stop_event(path: &Path, event: &StopEvent) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create directory {}: {e}", parent.display()))?;
        }
    }
    append_line(path, &event.to_value().to_string())
        .map_err(|e| format!("cannot append to {}: {e}", path.display()))
}

/// Append one record to a file of one record per line, in a single write. A half line that a
/// crash left behind is ended first, so that it cannot take this record with it.
pub fn append_line(path: &Path, line: &str) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)?;
    let mut last = *b"\n";
    let length = file.seek(SeekFrom::End(0))?;
    if length > 0 {
        file.read_exact_at(&mut last, length - 1)?;
    }
    let end_first = if last == *b"\n" { "" } else { "\n" };
    file.write_all(format!("{end_first}{line}\n").as_bytes())
}

/// The pause event behind every currently-paused id in `events`: the latest
/// `paused_active_swap` event for an id with no later `resumed_swap_quiet`
/// event for that id. This is the one interpretation of the pause/resume
/// events — `cida status` derives its paused flag from it and the guard's
/// restart recovery (`crate::admit::watch::Engine::recover_paused`) rebuilds
/// its in-memory paused set from it — so status and the guard can never
/// disagree about whether a scope is paused. Duplicate pause events for one
/// id keep the latest as the single entry.
pub fn paused_events_by_id(events: &[StopEvent]) -> std::collections::HashMap<String, StopEvent> {
    let mut paused: std::collections::HashMap<String, StopEvent> = std::collections::HashMap::new();
    for ev in events {
        match ev.why {
            StopReason::PausedActiveSwap => {
                paused.insert(ev.id.clone(), ev.clone());
            }
            StopReason::ResumedSwapQuiet => {
                paused.remove(&ev.id);
            }
            _ => {}
        }
    }
    paused
}

/// Read every stop event in `path`: a missing file reads as empty and malformed lines
/// are skipped cleanly.
pub fn read_stop_events(path: &Path) -> Vec<StopEvent> {
    read_stop_events_result(path).unwrap_or_default()
}

/// [`read_stop_events`] with the read error kept: an unreadable existing
/// file (permissions, a directory in its place) is `Err`, a missing file
/// is an empty list. Recovery logs the unreadable case at startup instead
/// of silently starting empty.
pub fn read_stop_events_result(path: &Path) -> Result<Vec<StopEvent>, std::io::Error> {
    match std::fs::read_to_string(path) {
        Ok(content) => Ok(content.lines().filter_map(StopEvent::parse).collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// Where a stopped work stands in its queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequeueStatus {
    /// Stopped once: back in the queue, to be admitted once more with `--from-requeue`.
    Requeued,
    /// The single requeue was consumed: the retry is allowed to run.
    Retrying,
    /// Stopped again: never restart blindly (not even with `--from-requeue`) until cleared.
    Blocked,
}

impl RequeueStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            RequeueStatus::Requeued => "requeued",
            RequeueStatus::Retrying => "retrying",
            RequeueStatus::Blocked => "blocked",
        }
    }

    pub fn from_wire(text: &str) -> Option<RequeueStatus> {
        match text {
            "requeued" => Some(RequeueStatus::Requeued),
            "retrying" => Some(RequeueStatus::Retrying),
            "blocked" => Some(RequeueStatus::Blocked),
            _ => None,
        }
    }
}

/// The mark one stopped `work_id` carries in `requeue.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequeueEntry {
    pub work_id: String,
    pub class: String,
    pub repo: Option<String>,
    pub status: RequeueStatus,
    pub stop_count: u32,
    pub last_why: StopReason,
    pub last_detail: String,
    pub last_stopped_at: String,
    pub last_memory_kib: u64,
    pub last_pids_current: Option<u64>,
}

impl RequeueEntry {
    pub fn to_value(&self) -> Value {
        serde_json::json!({
            "work_id": self.work_id,
            "class": self.class,
            "repo": opt_str(&self.repo),
            "status": self.status.as_str(),
            "stop_count": self.stop_count,
            "last_why": self.last_why.as_str(),
            "last_detail": self.last_detail,
            "last_stopped_at": self.last_stopped_at,
            "last_memory_kib": self.last_memory_kib,
            "last_pids_current": opt_u64(self.last_pids_current),
        })
    }

    fn parse_value(doc: &Value) -> Option<RequeueEntry> {
        let obj = doc.as_object()?;
        let get_str = |k: &str| obj.get(k).and_then(Value::as_str).map(str::to_string);
        Some(RequeueEntry {
            work_id: get_str("work_id")?,
            class: get_str("class").unwrap_or_default(),
            repo: get_str("repo"),
            status: RequeueStatus::from_wire(&get_str("status")?)?,
            stop_count: u32::try_from(obj.get("stop_count").and_then(Value::as_u64).unwrap_or(0))
                .unwrap_or(u32::MAX),
            last_why: StopReason::from_wire(&get_str("last_why").unwrap_or_default())?,
            last_detail: get_str("last_detail").unwrap_or_default(),
            last_stopped_at: get_str("last_stopped_at").unwrap_or_default(),
            last_memory_kib: obj
                .get("last_memory_kib")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            last_pids_current: obj.get("last_pids_current").and_then(Value::as_u64),
        })
    }
}

/// The requeue state file: `<state_dir>/requeue.json`.
pub fn requeue_path(state_dir: &Path) -> PathBuf {
    state_dir.join("requeue.json")
}

fn parse_entries(content: &str) -> Option<Vec<RequeueEntry>> {
    let doc: Value = serde_json::from_str(content).ok()?;
    let arr = doc.as_object()?.get("entries")?.as_array()?;
    let mut out = Vec::new();
    for entry in arr {
        out.push(RequeueEntry::parse_value(entry)?);
    }
    Some(out)
}

fn entries_value(entries: &[RequeueEntry]) -> Value {
    let mut root = Map::new();
    root.insert("version".to_string(), Value::from(1u64));
    root.insert(
        "entries".to_string(),
        Value::Array(entries.iter().map(RequeueEntry::to_value).collect()),
    );
    Value::Object(root)
}

/// Load `requeue.json`: missing = empty; corrupt = moved aside to `requeue.json.bad`
/// when `mutate_bad`. Returns the entries and whether the file needs a rewrite.
fn load_inner(state_dir: &Path, mutate_bad: bool) -> (Vec<RequeueEntry>, bool) {
    let path = requeue_path(state_dir);
    let content = match std::fs::read_to_string(&path) {
        Ok(c) => c,
        Err(_) => return (Vec::new(), false),
    };
    match parse_entries(&content) {
        Some(entries) => (entries, false),
        None => {
            if mutate_bad {
                let bad = state_dir.join("requeue.json.bad");
                let _ = std::fs::rename(&path, &bad);
            }
            (Vec::new(), mutate_bad)
        }
    }
}

/// Write the marks atomically: a temp file beside the target, then a rename.
fn save(state_dir: &Path, entries: &[RequeueEntry]) -> Result<(), String> {
    std::fs::create_dir_all(state_dir)
        .map_err(|e| format!("cannot create state directory {}: {e}", state_dir.display()))?;
    let target = requeue_path(state_dir);
    let tmp = state_dir.join(format!(".requeue.json.tmp{}", std::process::id()));
    let text = format!("{}\n", entries_value(entries));
    std::fs::write(&tmp, text).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &target).map_err(|e| {
        format!(
            "cannot rename {} to {}: {e}",
            tmp.display(),
            target.display()
        )
    })?;
    Ok(())
}

/// The one read-modify-write API for `requeue.json`: hold `requeue.lock`, load (moving a
/// corrupt file aside), run `f`, save atomically only when something changed, unlock by
/// dropping the lock handle.
fn with_requeue<R>(
    state_dir: &Path,
    f: impl FnOnce(&mut Vec<RequeueEntry>) -> (R, bool),
) -> Result<R, String> {
    std::fs::create_dir_all(state_dir)
        .map_err(|e| format!("cannot create state directory {}: {e}", state_dir.display()))?;
    let lock_path = state_dir.join("requeue.lock");
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|e| format!("cannot open {}: {e}", lock_path.display()))?;
    lock_file
        .lock()
        .map_err(|e| format!("cannot lock {}: {e}", lock_path.display()))?;
    let _guard = lock_file;
    let (mut entries, dirty) = load_inner(state_dir, true);
    let (out, changed) = f(&mut entries);
    if dirty || changed {
        save(state_dir, &entries)?;
    }
    Ok(out)
}

/// A lock-free read-only snapshot of the marks: loads without touching the file (no lock
/// file created, nothing rewritten, a corrupt file is not moved aside). The file is
/// replaced by atomic rename, so a lock-free read is consistent.
pub fn peek_requeue(state_dir: &Path) -> Vec<RequeueEntry> {
    load_inner(state_dir, false).0
}

/// Record a stop of `work_id` under `requeue.lock`. Returns `(requeued, restart_blocked)`
/// for the stop event: the first stop inserts a `Requeued` mark (`(true, false)`); any
/// later stop increments the count and blocks the work (`(false, true)`).
pub fn record_stop_mark(
    state_dir: &Path,
    work_id: &str,
    event: &StopEvent,
) -> Result<(bool, bool), String> {
    with_requeue(state_dir, |entries| {
        let update_last = |e: &mut RequeueEntry| {
            e.class = event.class.clone();
            e.repo = event.repo.clone();
            e.last_why = event.why;
            e.last_detail = event.detail.clone();
            e.last_stopped_at = event.ts.clone();
            e.last_memory_kib = event.memory_kib;
            e.last_pids_current = event.pids_current;
        };
        match entries.iter_mut().find(|e| e.work_id == work_id) {
            Some(existing) => {
                existing.stop_count = existing.stop_count.saturating_add(1);
                existing.status = RequeueStatus::Blocked;
                update_last(existing);
                ((false, true), true)
            }
            None => {
                let mut entry = RequeueEntry {
                    work_id: work_id.to_string(),
                    class: event.class.clone(),
                    repo: event.repo.clone(),
                    status: RequeueStatus::Requeued,
                    stop_count: 1,
                    last_why: event.why,
                    last_detail: event.detail.clone(),
                    last_stopped_at: event.ts.clone(),
                    last_memory_kib: event.memory_kib,
                    last_pids_current: event.pids_current,
                };
                update_last(&mut entry);
                entries.push(entry);
                ((true, false), true)
            }
        }
    })
}

/// Whether `work_id` may be admitted now. No mark: always. `Requeued`: only with
/// `--from-requeue`. `Retrying`: always. `Blocked`: never (not even with `--from-requeue`)
/// until the mark is cleared. The refusal error is exactly `"stop-marked"`.
pub fn check_admission(state_dir: &Path, work_id: &str, from_requeue: bool) -> Result<(), String> {
    let entries = peek_requeue(state_dir);
    let Some(entry) = entries.iter().find(|e| e.work_id == work_id) else {
        return Ok(());
    };
    match entry.status {
        RequeueStatus::Requeued => {
            if from_requeue {
                Ok(())
            } else {
                Err("stop-marked".to_string())
            }
        }
        RequeueStatus::Retrying => Ok(()),
        RequeueStatus::Blocked => Err("stop-marked".to_string()),
    }
}

/// Consume the single requeue of `work_id`: `Requeued` becomes `Retrying` under the lock.
/// Returns whether a mark was transitioned.
pub fn consume_requeue(state_dir: &Path, work_id: &str) -> Result<bool, String> {
    with_requeue(state_dir, |entries| {
        match entries
            .iter_mut()
            .find(|e| e.work_id == work_id && e.status == RequeueStatus::Requeued)
        {
            Some(entry) => {
                entry.status = RequeueStatus::Retrying;
                (true, true)
            }
            None => (false, false),
        }
    })
}

/// Remove the mark of `work_id` under the lock (`cida guard clear`, and a clean exit of a
/// retried worker). Returns whether a mark was there.
pub fn clear_mark(state_dir: &Path, work_id: &str) -> Result<bool, String> {
    with_requeue(state_dir, |entries| {
        let before = entries.len();
        entries.retain(|e| e.work_id != work_id);
        (entries.len() != before, entries.len() != before)
    })
}

/// A stop event stamped now, for `res` stopped for `why` (the watcher fills the numbers).
#[allow(clippy::too_many_arguments)]
pub fn new_event(
    id: &str,
    unit: &str,
    class: &str,
    repo: Option<String>,
    work_id: Option<String>,
    why: StopReason,
    detail: String,
    memory_kib: u64,
    reserved_kib: u64,
) -> StopEvent {
    StopEvent {
        ts: peaks::utc_now_iso8601(),
        id: id.to_string(),
        unit: unit.to_string(),
        class: class.to_string(),
        repo,
        work_id,
        why,
        detail,
        memory_kib,
        memory_current_kib: None,
        memory_peak_kib: None,
        reserved_kib,
        pids_current: None,
        pids_max: 0,
        requeued: false,
        restart_blocked: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str) -> TempDir {
            let n = NEXT.fetch_add(1, Ordering::SeqCst);
            let dir = std::env::temp_dir().join(format!(
                "cida-admit-requeue-{}-{name}-{n}",
                std::process::id()
            ));
            crate::testsupport::gone_with_the_test(&dir);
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

    fn event(work_id: &str, why: StopReason) -> StopEvent {
        let mut e = new_event(
            "abc123",
            "cida-admit-abc123.scope",
            "builder",
            Some("example/repo".to_string()),
            Some(work_id.to_string()),
            why,
            "detail text".to_string(),
            4096,
            2048,
        );
        e.memory_current_kib = Some(3000);
        e.memory_peak_kib = Some(5000);
        e.pids_current = Some(42);
        e.pids_max = 2500;
        e
    }

    #[test]
    fn stop_event_round_trips() {
        let e = event("step-1", StopReason::PressureYoungest);
        let line = e.to_value().to_string();
        assert_eq!(StopEvent::parse(&line), Some(e));
        assert_eq!(StopReason::PidsCeiling.as_str(), "pids_ceiling");
        assert_eq!(
            StopReason::from_wire("pressure_over_reservation"),
            Some(StopReason::PressureOverReservation)
        );
        // The guard's pause/resume reasons round-trip; the legacy pressure
        // strings still parse so an old stops.jsonl stays readable.
        assert_eq!(StopReason::PausedActiveSwap.as_str(), "paused_active_swap");
        assert_eq!(
            StopReason::from_wire("paused_active_swap"),
            Some(StopReason::PausedActiveSwap)
        );
        assert_eq!(StopReason::ResumedSwapQuiet.as_str(), "resumed_swap_quiet");
        assert_eq!(
            StopReason::from_wire("resumed_swap_quiet"),
            Some(StopReason::ResumedSwapQuiet)
        );
        assert_eq!(
            StopReason::from_wire("pressure_youngest"),
            Some(StopReason::PressureYoungest)
        );
        let legacy = r#"{"ts":"2026-01-01T00:00:00Z","id":"abc","unit":"cida-admit-abc.scope","class":"builder","repo":null,"work_id":null,"why":"pressure_youngest","detail":"old","memory_kib":4096,"reserved_kib":2048}"#;
        let parsed = StopEvent::parse(legacy).expect("old line parses");
        assert_eq!(parsed.why, StopReason::PressureYoungest);
        assert_eq!(StopReason::from_wire("nonsense"), None);
        assert_eq!(StopEvent::parse("{}"), None);
        assert_eq!(StopEvent::parse("not json"), None);
    }

    #[test]
    fn a_half_line_does_not_take_the_next_record_with_it() {
        let t = TempDir::new("torn");
        let path = t.path().join("stops.jsonl");
        append_stop_event(&path, &event("w1", StopReason::PidsCeiling)).expect("append 1");
        let mut raw = std::fs::read(&path).expect("read");
        raw.extend_from_slice(b"{\"why\":\"half");
        std::fs::write(&path, raw).expect("tear");
        append_stop_event(&path, &event("w2", StopReason::OverReservation)).expect("append 2");
        let got = read_stop_events(&path);
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(got[1].work_id.as_deref(), Some("w2"));
    }

    #[test]
    fn append_and_read_skips_malformed_lines() {
        let t = TempDir::new("jsonl");
        let path = t.path().join("nested").join("stops.jsonl");
        assert!(
            read_stop_events(&path).is_empty(),
            "missing file reads empty"
        );
        append_stop_event(&path, &event("w1", StopReason::PidsCeiling)).expect("append 1");
        // A malformed line in the middle is skipped, never a panic.
        use std::io::Write as _;
        let mut raw = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open");
        writeln!(raw, "garbage line").expect("w");
        drop(raw);
        append_stop_event(&path, &event("w2", StopReason::OverReservation)).expect("append 2");
        let got = read_stop_events(&path);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].work_id.as_deref(), Some("w1"));
        assert_eq!(got[0].why, StopReason::PidsCeiling);
        assert_eq!(got[1].why, StopReason::OverReservation);
        // The settings override points at the same file.
        let settings = Settings {
            stops_events_file: Some(path.to_string_lossy().into_owned()),
            ..Settings::default()
        };
        assert_eq!(stops_events_path(&settings, t.path()), path);
        let defaulted = Settings::default();
        assert_eq!(
            stops_events_path(&defaulted, t.path()),
            t.path().join("stops.jsonl")
        );
    }

    #[test]
    fn first_stop_requeues_second_stop_blocks() {
        let t = TempDir::new("marks");
        let (requeued, blocked) = record_stop_mark(
            t.path(),
            "step-9",
            &event("step-9", StopReason::PidsCeiling),
        )
        .expect("stop 1");
        assert!(requeued && !blocked);
        let entries = peek_requeue(t.path());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].status, RequeueStatus::Requeued);
        assert_eq!(entries[0].stop_count, 1);
        assert_eq!(entries[0].last_why, StopReason::PidsCeiling);
        assert_eq!(entries[0].repo.as_deref(), Some("example/repo"));
        assert_eq!(entries[0].last_pids_current, Some(42));

        let (requeued, blocked) = record_stop_mark(
            t.path(),
            "step-9",
            &event("step-9", StopReason::PressureYoungest),
        )
        .expect("stop 2");
        assert!(!requeued && blocked);
        let entries = peek_requeue(t.path());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].status, RequeueStatus::Blocked);
        assert_eq!(entries[0].stop_count, 2);
        assert_eq!(entries[0].last_why, StopReason::PressureYoungest);
    }

    #[test]
    fn admission_matrix() {
        let t = TempDir::new("admit-matrix");
        // No mark: always admitted.
        assert_eq!(check_admission(t.path(), "w", false), Ok(()));
        assert_eq!(check_admission(t.path(), "w", true), Ok(()));
        record_stop_mark(t.path(), "w", &event("w", StopReason::OverReservation)).expect("stop");
        // Requeued: blind refused, --from-requeue admitted.
        assert_eq!(
            check_admission(t.path(), "w", false),
            Err("stop-marked".to_string())
        );
        assert_eq!(check_admission(t.path(), "w", true), Ok(()));
        // Consume: Retrying admitted either way.
        assert!(consume_requeue(t.path(), "w").expect("consume"));
        assert!(!consume_requeue(t.path(), "w").expect("consume again"));
        assert_eq!(check_admission(t.path(), "w", false), Ok(()));
        assert_eq!(peek_requeue(t.path())[0].status, RequeueStatus::Retrying);
        // Second stop blocks: refused even with --from-requeue.
        record_stop_mark(t.path(), "w", &event("w", StopReason::PidsCeiling)).expect("stop 2");
        assert_eq!(
            check_admission(t.path(), "w", true),
            Err("stop-marked".to_string())
        );
        assert_eq!(
            check_admission(t.path(), "w", false),
            Err("stop-marked".to_string())
        );
        // Clear removes the mark entirely.
        assert!(clear_mark(t.path(), "w").expect("clear"));
        assert!(!clear_mark(t.path(), "w").expect("clear again"));
        assert_eq!(check_admission(t.path(), "w", false), Ok(()));
        assert!(peek_requeue(t.path()).is_empty());
    }

    #[test]
    fn corrupt_file_moved_aside_on_write_peek_keeps_it() {
        let t = TempDir::new("corrupt");
        std::fs::write(requeue_path(t.path()), "garbage").expect("w");
        // Lock-free peek: empty, and the corrupt file is left alone.
        assert!(peek_requeue(t.path()).is_empty());
        assert!(requeue_path(t.path()).exists());
        // The locked write moves it aside and starts fresh.
        record_stop_mark(t.path(), "w", &event("w", StopReason::PidsCeiling)).expect("stop");
        assert_eq!(
            std::fs::read_to_string(t.path().join("requeue.json.bad")).expect("bad"),
            "garbage"
        );
        assert_eq!(peek_requeue(t.path()).len(), 1);
    }

    #[test]
    fn marks_round_trip_through_the_file() {
        let t = TempDir::new("roundtrip");
        record_stop_mark(
            t.path(),
            "step-3",
            &event("step-3", StopReason::OverReservation),
        )
        .expect("stop");
        let text = std::fs::read_to_string(requeue_path(t.path())).expect("read");
        let doc: Value = serde_json::from_str(&text).expect("json");
        assert_eq!(doc["entries"][0]["status"], serde_json::json!("requeued"));
        assert_eq!(doc["entries"][0]["work_id"], serde_json::json!("step-3"));
        assert_eq!(
            doc["entries"][0]["last_why"],
            serde_json::json!("over_reservation")
        );
    }
}
