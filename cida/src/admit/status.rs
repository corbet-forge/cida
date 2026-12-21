//! `cida status`: the one fast, lock-free state reading, for a human and for the
//! desktop bar (`cbar`). Live admitted workers (kind, repository, work id, reservation,
//! current/committed/peak memory, process count against its ceiling, state), the system
//! memory facts (free memory, ARC credit, total reserved, budget, guard floor,
//! PSI pressure), today's stops, and the requeued/blocked work waiting. The
//! budget follows the admission policy (owner policy 2026-12-21): available +
//! credited ARC − reserved, with no reserve subtracted; `reserve_kib` is still
//! reported, now always 0, for JSON compatibility.
//!
//! Lock-free and sleep-free by construction: the probe is called with a zero window
//! (never sleeps), reservations and the requeue marks are read with the lock-free
//! `peek` snapshots (never `reservations.lock`), and every file is read directly with
//! `std::fs`. An unreadable memory reading is reported in the report itself
//! (`memory.unreadable`), never a panic: the bar still sees the workers and stops.

use crate::admit::peaks;
use crate::admit::probe::{Probe as _, ProcProbe};
use crate::admit::requeue::{self, RequeueEntry, StopEvent};
use crate::admit::reservations::{self, ResState, Reservation};
use crate::admit::{format_gib, Settings};
use std::io::Write as _;
use std::path::Path;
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
    pub unreadable: Option<String>,
}

/// The whole state report: one reading, one timestamp.
#[derive(Debug, Clone, PartialEq)]
pub struct StatusReport {
    /// ISO-8601 UTC timestamp of the reading (`now_epoch`).
    pub timestamp: String,
    /// `YYYY-MM-DD`, the first 10 bytes of `timestamp`.
    pub today_utc: String,
    pub memory: MemoryStatus,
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

fn worker_status(
    r: &Reservation,
    settings: &Settings,
    now_epoch: i64,
    cgroup_root: &Path,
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
            unreadable: Some(reason),
        },
    };

    let workers: Vec<WorkerStatus> = res
        .items
        .iter()
        .map(|r| worker_status(r, settings, now_epoch, cgroup_root))
        .collect();
    let stops_today: Vec<StopEvent> =
        requeue::read_stop_events(&requeue::stops_events_path(settings, state_dir))
            .into_iter()
            .filter(|ev| ev.ts.starts_with(&today_utc))
            .collect();
    let mut requeue_entries = requeue::peek_requeue(state_dir);
    requeue_entries.sort_by(|a, b| a.work_id.cmp(&b.work_id));

    StatusReport {
        timestamp,
        today_utc,
        memory,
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
                "unreadable": match &m.unreadable {
                    Some(r) => serde_json::json!(r),
                    None => serde_json::Value::Null,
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
            out.push_str(&format!(
                "memory: free {}, reserved {}, budget {} (guard floor {}), pressure avg10 {:.2} % avg60 {:.2} %\n",
                format_gib(m.mem_available_kib.unwrap_or(0)),
                format_gib(m.reserved_kib),
                crate::admit::format_gib_signed(m.budget_kib.unwrap_or(0)),
                format_gib(m.guard_floor_kib),
                m.psi_some_avg10.unwrap_or(0.0),
                m.psi_some_avg60.unwrap_or(0.0),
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
            out.push_str(&format!(
                "  {label} {}{} {} reserved {} current {} committed {} peak {} pids {}\n",
                w.class,
                repo,
                w.state,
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

const STATUS_USAGE: &str = "usage: cida status [--json] [--state-dir <dir>] [--config <path>] [--proc-root <dir>] [--cgroup-root <dir>] [settings flags]\nusage: cida guard status [--json] [--state-dir <dir>] [--config <path>] [--proc-root <dir>] [--cgroup-root <dir>] [settings flags]";

fn status_usage_err(msg: &str) -> i32 {
    eprintln!("cida status: {msg}");
    eprintln!("{STATUS_USAGE}");
    2
}

/// `cida status [--json]` (also `cida guard status [--json]`): one fast,
/// lock-free reading of the memory gate state. Exit 0 when the memory reading
/// is readable, 1 when it is unreadable (the report is still printed), 2 on
/// usage error. Accepts the standard settings flags plus the hidden
/// `--proc-root`, `--cgroup-root` and `--now-epoch <secs>` test seams.
pub fn status_main(args: &[String]) -> i32 {
    let parsed = match crate::admit::parse_args(args, "status") {
        Ok(p) => p,
        Err(e) => return status_usage_err(&e),
    };
    let json = parsed.json;
    let settings = parsed.settings.clone();
    let state_dir = crate::admit::state_dir_from(parsed.state_dir_flag.as_ref());
    let proc_root = crate::admit::proc_root_of(&parsed);
    let cgroup_root = crate::admit::cgroup_root_of(&parsed);
    let now = parsed.now_epoch.unwrap_or_else(reservations::now_epoch);
    let report = collect_status(&settings, &state_dir, &proc_root, &cgroup_root, now);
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
        let handle = std::thread::spawn(move || {
            let _ = reservations::with_reservations(&state_path, "b", |_| {
                started2.store(true, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(300));
            });
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !started.load(Ordering::SeqCst) {
            assert!(std::time::Instant::now() < deadline, "writer never started");
            std::thread::sleep(Duration::from_millis(2));
        }
        let settings = Settings::default();
        let started_at = std::time::Instant::now();
        let report = collect_status(&settings, state.path(), proc.path(), cg.path(), NOW);
        let elapsed = started_at.elapsed();
        assert_eq!(report.workers.len(), 1);
        assert!(
            elapsed < Duration::from_millis(100),
            "collect_status took {elapsed:?} while the lock was held"
        );
        handle.join().expect("writer");
    }
}
