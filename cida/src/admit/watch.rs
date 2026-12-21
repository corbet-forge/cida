//! `cida admit watch`: the one long-running watcher unit. It stops ONLY scopes that
//! `cida admit run` itself created (see [`crate::admit::reservations`]): a reservation can
//! name nothing else, and at the moment of every signal the watcher's identity check must
//! still match — unit name, boot id, InvocationID, ControlGroup, Description, cgroup inode,
//! owner uid, and the watcher not being inside the target scope. Anything else: nothing is
//! sent, one `not stopping` line is logged.
//!
//! Event-driven, no polling interval and no cron: inotify on the state directory and on each
//! armed scope's `memory.events` (memory.high is set to the stop threshold at scope creation,
//! so a crossing wakes the watcher), plus a blocking `poll` whose timeout is the next real
//! deadline — a pending expiry, a confirm re-check while a scope is over its threshold, or
//! the shared TERM→KILL grace. When nothing is armed and nothing pending, it blocks without
//! timeout. Samples live only in memory; nothing about them is persisted.

use crate::admit::events::{Event, Waiter};
use crate::admit::peaks;
use crate::admit::requeue::{self, StopReason};
use crate::admit::reservations::{self, ResState, Reservation};
use crate::admit::units::{Signal, Units};
use crate::admit::Settings;
use std::collections::HashMap;
use std::io::Write;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Everything the watcher needs from its surroundings, so tests can fake it all.
pub struct Watcher {
    pub settings: Settings,
    pub state_dir: PathBuf,
    pub cgroup_root: PathBuf,
    pub proc_root: PathBuf,
    pub boot_id: String,
    pub dry_run: bool,
    /// Extra log file (`--log`), appended one line per stop like the stops file.
    pub extra_log: Option<PathBuf>,
    /// Register the kernel PSI trigger (`/proc/pressure/memory`, `POLLPRI`): `true`
    /// for `cida guard`, `false` for legacy `admit watch` (whose fake proc roots
    /// hold regular files that cannot take a trigger) and with `--no-psi`.
    pub enable_psi: bool,
}

/// The stops file: the `stops_file` setting, else `<state_dir>/stops.log`.
pub fn stops_path(settings: &Settings, state_dir: &Path) -> PathBuf {
    match &settings.stops_file {
        Some(p) if !p.trim().is_empty() => PathBuf::from(p),
        _ => state_dir.join("stops.log"),
    }
}

fn gib1(kib: u64) -> String {
    format!("{:.1} GiB", kib as f64 / 1048576.0)
}

/// One pressure-victim candidate: a verified stoppable scope and what it has committed.
#[derive(Debug, Clone)]
pub struct VictimCandidate<'a> {
    pub res: &'a Reservation,
    pub committed_kib: u64,
}

/// The scope a PSI pressure event below the guard floor stops.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PressureChoice {
    OverReservation {
        id: String,
        excess_kib: u64,
        committed_kib: u64,
    },
    Youngest {
        id: String,
        committed_kib: u64,
    },
}

/// Pick the victim for a memory-pressure stop. Only armed, stoppable (`stop_kib > 0`)
/// scopes are considered. A scope over its own reservation (`committed_kib > peak_kib`)
/// wins by the largest excess (tie-break: youngest armed, then smallest id); when none
/// exceeds its reservation, the youngest stoppable scope goes (tie-break: latest
/// `granted_at`, then smallest id).
pub fn select_pressure_victim(candidates: &[VictimCandidate<'_>]) -> Option<PressureChoice> {
    let stoppable: Vec<&VictimCandidate<'_>> = candidates
        .iter()
        .filter(|c| c.res.state == ResState::Armed && c.res.stop_kib > 0)
        .collect();
    if stoppable.is_empty() {
        return None;
    }
    let over: Vec<&&VictimCandidate<'_>> = stoppable
        .iter()
        .filter(|c| c.committed_kib > c.res.peak_kib)
        .collect();
    if !over.is_empty() {
        let best = over
            .iter()
            .max_by(|a, b| {
                let excess_a = a.committed_kib - a.res.peak_kib;
                let excess_b = b.committed_kib - b.res.peak_kib;
                excess_a
                    .cmp(&excess_b)
                    .then_with(|| {
                        a.res
                            .armed_at
                            .unwrap_or(a.res.granted_at)
                            .cmp(&b.res.armed_at.unwrap_or(b.res.granted_at))
                    })
                    .then_with(|| b.res.id.cmp(&a.res.id))
            })
            .expect("non-empty over list");
        return Some(PressureChoice::OverReservation {
            id: best.res.id.clone(),
            excess_kib: best.committed_kib - best.res.peak_kib,
            committed_kib: best.committed_kib,
        });
    }
    let youngest = stoppable
        .iter()
        .max_by(|a, b| {
            a.res
                .armed_at
                .unwrap_or(a.res.granted_at)
                .cmp(&b.res.armed_at.unwrap_or(b.res.granted_at))
                .then_with(|| a.res.granted_at.cmp(&b.res.granted_at))
                .then_with(|| b.res.id.cmp(&a.res.id))
        })
        .expect("non-empty stoppable list");
    Some(PressureChoice::Youngest {
        id: youngest.res.id.clone(),
        committed_kib: youngest.committed_kib,
    })
}

/// The ordinary over-threshold stop item: why `over_reservation`, one shared detail.
fn over_item(res: Reservation, usage_kib: u64, samples: u32) -> StopItem {
    StopItem {
        res,
        usage_kib,
        samples,
        why: StopReason::OverReservation,
        detail: "over its stop threshold".to_string(),
    }
}

/// `MemAvailable` in KiB from `<proc_root>/meminfo`; `None` when unreadable.
fn mem_available_kib(proc_root: &Path) -> Option<u64> {
    let content = std::fs::read_to_string(proc_root.join("meminfo")).ok()?;
    for line in content.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() == Some("MemAvailable:") {
            return fields.next()?.parse::<u64>().ok();
        }
    }
    None
}

/// The stop line (and, dry, the would-stop line): one line per stopped scope.
#[allow(clippy::too_many_arguments)]
pub fn stop_line(
    verb: &str,
    class: &str,
    id: &str,
    usage_kib: u64,
    peak_kib: u64,
    factor: u64,
    samples: u32,
    grace_s: u64,
) -> String {
    format!(
        "cida-admit: {verb} {class} {id} at {} committed (anon+shmem+swap) of declared {} (factor {factor} %, {samples} samples), TERM then KILL after {grace_s} s",
        gib1(usage_kib),
        gib1(peak_kib)
    )
}

/// Is `path` equal to or inside the cgroup `scope`?
fn inside(path: &str, scope: &str) -> bool {
    let scope = scope.trim_end_matches('/');
    path == scope || path.starts_with(&format!("{scope}/"))
}

/// The identity check at the moment of every signal. `Ok(())` only when every recorded fact
/// still matches the live unit and the watcher's own situation; otherwise `Err(what differs)`
/// and nothing may be sent for this reservation.
pub fn verify_identity(
    res: &Reservation,
    units: &dyn Units,
    cgroup_root: &Path,
    current_boot: &str,
    watcher_uid: u32,
    own_cgroup: &str,
) -> Result<(), String> {
    if res.state != ResState::Armed {
        return Err("reservation is not armed".to_string());
    }
    if res.boot_id != current_boot {
        return Err("boot id differs".to_string());
    }
    if res.unit != reservations::unit_for(&res.id) {
        return Err("unit is not cida-admit-<id>.scope for its own id".to_string());
    }
    let Some(recorded_invocation) = res.invocation_id.as_deref() else {
        return Err("no invocation id recorded".to_string());
    };
    let Some(recorded_cgroup) = res.cgroup.as_deref() else {
        return Err("no cgroup recorded".to_string());
    };
    let Some(recorded_inode) = res.cgroup_inode else {
        return Err("no cgroup inode recorded".to_string());
    };
    let facts = units.show(&res.unit)?;
    if facts.invocation_id != recorded_invocation {
        return Err("invocation id differs".to_string());
    }
    let last = facts
        .control_group
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_string();
    if last != res.unit || facts.control_group != recorded_cgroup {
        return Err("control group differs".to_string());
    }
    if facts.description != reservations::expected_description(&res.id, &res.class) {
        return Err("description differs".to_string());
    }
    if facts.active_state != "active" {
        return Err(format!("active state is '{}'", facts.active_state));
    }
    let dir = reservations::cgroup_dir(cgroup_root, recorded_cgroup);
    let inode = std::fs::metadata(&dir)
        .map(|m| m.ino())
        .map_err(|_| "cgroup directory differs (gone)".to_string())?;
    if inode != recorded_inode {
        return Err("cgroup inode differs".to_string());
    }
    if res.owner_uid != watcher_uid {
        return Err("owner uid differs".to_string());
    }
    if inside(own_cgroup, recorded_cgroup) {
        return Err("the watcher is inside the target scope".to_string());
    }
    Ok(())
}

/// A scope collected for stopping, kept across the shared grace period.
#[allow(dead_code)]
struct PendingKill {
    res: Reservation,
    usage_kib: u64,
    samples: u32,
    deadline: Instant,
}

/// One scope TERM-stopped by [`Engine::stop_group_term`], with why it was stopped.
struct StopItem {
    res: Reservation,
    usage_kib: u64,
    samples: u32,
    why: StopReason,
    detail: String,
}

pub struct Engine<'a> {
    pub watcher: &'a Watcher,
    pub units: &'a dyn Units,
    pub log: &'a mut dyn Write,
    /// Consecutive over-threshold evaluations per reservation id (memory only).
    over: HashMap<String, u32>,
    confirm_at: HashMap<String, Instant>,
    pending_kills: Vec<PendingKill>,
    /// Per reservation id, the watch descriptors of its `memory.events` and
    /// `pids.events` files (either may be absent when that watch failed).
    watch_wd: HashMap<String, (Option<i32>, Option<i32>)>,
    /// Reservations whose `memory.events` watch failed (already logged + evaluated once).
    watch_failed: std::collections::HashSet<String>,
}

impl<'a> Engine<'a> {
    pub fn new(watcher: &'a Watcher, units: &'a dyn Units, log: &'a mut dyn Write) -> Self {
        Engine {
            watcher,
            units,
            log,
            over: HashMap::new(),
            confirm_at: HashMap::new(),
            pending_kills: Vec::new(),
            watch_wd: HashMap::new(),
            watch_failed: std::collections::HashSet::new(),
        }
    }

    fn watcher_uid(&self) -> u32 {
        reservations::self_uid(&self.watcher.proc_root)
    }

    fn own_cgroup(&self) -> String {
        reservations::own_cgroup(&self.watcher.proc_root)
    }

    fn verify(&self, res: &Reservation) -> Result<(), String> {
        verify_identity(
            res,
            self.units,
            &self.watcher.cgroup_root,
            &self.watcher.boot_id,
            self.watcher_uid(),
            &self.own_cgroup(),
        )
    }

    /// Load the reservation table lock-free: the file is replaced by atomic rename, so a
    /// lock-free read is consistent. Other-boot entries are dropped in memory only; the
    /// file is never rewritten by a read. Only the watcher's writes take the lock.
    fn load(&self) -> Vec<Reservation> {
        reservations::peek_reservations(&self.watcher.state_dir, &self.watcher.boot_id).items
    }

    /// One-time loop startup step, factored out for tests: make the state directory exist
    /// (so an inotify watch on it can be armed before anything else reads it), then arm
    /// the state-directory watch. In dry-run a missing directory is refused instead (the
    /// loop must not block forever without a way to learn about the directory) and
    /// nothing is created. A failed `add_watch` on the state directory is an error the
    /// caller reports and exits 1 on (the unit restarts the watcher) — never ignored.
    pub fn setup_loop(&mut self, waiter: &mut dyn Waiter) -> Result<(), String> {
        if self.watcher.dry_run {
            if !self.watcher.state_dir.exists() {
                return Err(format!(
                    "state directory {} does not exist (dry-run creates nothing); refusing to start the watcher loop",
                    self.watcher.state_dir.display()
                ));
            }
        } else {
            std::fs::create_dir_all(&self.watcher.state_dir).map_err(|e| {
                format!(
                    "cannot create state directory {}: {e}",
                    self.watcher.state_dir.display()
                )
            })?;
        }
        waiter.add_watch(&self.watcher.state_dir).ok_or_else(|| {
            format!(
                "cannot watch the state directory {}",
                self.watcher.state_dir.display()
            )
        })?;
        if self.watcher.enable_psi {
            waiter.watch_pressure(
                &self.watcher.proc_root.join("pressure/memory"),
                self.watcher.settings.psi_trigger_stall_us,
                self.watcher.settings.psi_trigger_window_us,
            )?;
        }
        Ok(())
    }

    /// Remove a reservation under the lock (never in dry-run).
    fn remove(&self, id: &str) {
        if !self.watcher.dry_run {
            let _ = reservations::remove_id(&self.watcher.state_dir, &self.watcher.boot_id, id);
        }
        // samples are forgotten by the caller where relevant
        let _ = id;
    }

    fn log_line(&mut self, line: &str) {
        let _ = writeln!(self.log, "{line}");
    }

    fn forget(&mut self, id: &str) {
        self.over.remove(id);
        self.confirm_at.remove(id);
    }

    /// One evaluation of one armed reservation: count a sample when over the threshold
    /// (identity re-verified first), reset when below. Returns `Some((usage, samples))` when
    /// the stop condition is reached, `Some` only then; `None` otherwise.
    /// `gone` tells the caller the cgroup vanished (reservation dropped).
    fn evaluate_one(&mut self, res: &Reservation) -> (Option<(u64, u32)>, bool) {
        if res.stop_kib == 0 || res.state != ResState::Armed {
            return (None, false);
        }
        // Already being stopped this wake (e.g. by the ceiling sweep): never
        // stop the same scope twice in one wake.
        if self.pending_kills.iter().any(|p| p.res.id == res.id) {
            return (None, false);
        }
        let Some(cgroup) = res.cgroup.as_deref() else {
            return (None, false);
        };
        let dir = reservations::cgroup_dir(&self.watcher.cgroup_root, cgroup);
        if !dir.exists() {
            self.forget(&res.id);
            self.remove(&res.id);
            return (None, true);
        }
        let usage = reservations::committed_kib(&dir).unwrap_or(0);
        if usage < res.stop_kib {
            self.over.insert(res.id.clone(), 0);
            self.confirm_at.remove(&res.id);
            return (None, false);
        }
        // Over the threshold: re-verify identity before this sample may count toward a stop.
        match self.verify(res) {
            Ok(()) => {}
            Err(why) => {
                self.log_line(&format!("cida-admit: not stopping {}: {why}", res.id));
                self.over.insert(res.id.clone(), 0);
                self.confirm_at.remove(&res.id);
                // A unit systemctl can no longer show is gone: drop the reservation.
                if self.units.show(&res.unit).is_err() {
                    self.remove(&res.id);
                    self.forget(&res.id);
                    return (None, true);
                }
                return (None, false);
            }
        }
        let samples = self.over.get(&res.id).copied().unwrap_or(0) + 1;
        self.over.insert(res.id.clone(), samples);
        if samples >= self.watcher.settings.stop_samples {
            self.confirm_at.remove(&res.id);
            (Some((usage, samples)), false)
        } else {
            self.confirm_at.insert(
                res.id.clone(),
                Instant::now() + Duration::from_millis(self.watcher.settings.confirm_interval_ms),
            );
            (None, false)
        }
    }

    /// Stop a collected group: TERM every verified scope first, one shared grace, then KILL
    /// the survivors (identity re-verified again). In loop mode the grace is a deadline of
    /// the event loop instead (`stop_group_term` + `fire_due_kills`); in `--once` this waits
    /// the grace through the waiter once.
    fn stop_group(&mut self, group: Vec<(Reservation, u64, u32)>, waiter: &mut dyn Waiter) {
        let items: Vec<StopItem> = group
            .into_iter()
            .map(|(res, usage, samples)| StopItem {
                res,
                usage_kib: usage,
                samples,
                why: StopReason::OverReservation,
                detail: "over its stop threshold".to_string(),
            })
            .collect();
        let termed = self.stop_group_term(items);
        if termed.is_empty() {
            return;
        }
        let grace = Duration::from_secs(self.watcher.settings.grace_s);
        // One shared grace for all of them: a single wait, not a sleep per scope.
        // A wait error here is logged; the KILL still fires (never silently skipped).
        if let Err(e) = waiter.wait(Some(grace)) {
            let _ = writeln!(self.log, "cida admit: waiting out the grace failed: {e}");
        }
        self.pending_kills.extend(termed);
        self.fire_due_kills(true);
    }

    /// TERM phase of a stop group; returns the scopes now inside their grace period.
    /// Dry-run prints `would stop` lines and sends nothing, and writes neither
    /// `stops.jsonl` nor `requeue.json`. Every real stop appends one structured
    /// [`requeue::StopEvent`] to `stops.jsonl`, records the observed peak under the
    /// scope's (class, repo), and — for a `--work-id` scope — writes the
    /// requeue-once mark whose outcome lands in the event.
    fn stop_group_term(&mut self, group: Vec<StopItem>) -> Vec<PendingKill> {
        let settings = &self.watcher.settings;
        let mut pending: Vec<PendingKill> = Vec::new();
        for item in group {
            let StopItem {
                res,
                usage_kib: usage,
                samples,
                why,
                detail,
            } = item;
            // Re-verify identity immediately before the signal.
            match self.verify(&res) {
                Ok(()) => {}
                Err(msg) => {
                    self.log_line(&format!("cida-admit: not stopping {}: {msg}", res.id));
                    if self.units.show(&res.unit).is_err() {
                        self.remove(&res.id);
                    }
                    self.forget(&res.id);
                    continue;
                }
            }
            let line = stop_line(
                if self.watcher.dry_run {
                    "would stop"
                } else {
                    "stopped"
                },
                &res.class,
                &res.id,
                usage,
                res.peak_kib,
                settings.stop_factor_percent,
                samples,
                settings.grace_s,
            );
            if self.watcher.dry_run {
                self.log_line(&line);
                continue;
            }
            // Snapshot the scope metrics BEFORE the TERM: with `--collect` the
            // cgroup may be gone by the time the stop record is written.
            let cg_dir = res
                .cgroup
                .as_deref()
                .map(|cg| reservations::cgroup_dir(&self.watcher.cgroup_root, cg));
            let snap_memory_current = cg_dir.as_deref().and_then(reservations::memory_current_kib);
            let snap_memory_peak = cg_dir.as_deref().and_then(reservations::memory_peak_kib);
            let snap_pids_current = cg_dir.as_deref().and_then(reservations::pids_current);
            let snap_pids_max = cg_dir
                .as_deref()
                .and_then(reservations::pids_max)
                .unwrap_or(res.tasks_max);
            // Observed peak just before the TERM (a failure never prevents the stop).
            let peak_kib = res.cgroup.as_deref().and_then(|cg| {
                peaks::peak_from_cgroup(&reservations::cgroup_dir(&self.watcher.cgroup_root, cg))
                    .ok()
            });
            // Under memory.high the kernel swaps, so memory.peak stops near the threshold:
            // the observed size is at least what was committed when the stop was decided.
            let peak_kib = Some(peak_kib.map_or(usage, |p| p.max(usage)));
            if let Err(e) = self.units.kill(&res.unit, Signal::Term) {
                let _ = writeln!(self.log, "cida admit: TERM for {} failed: {e}", res.id);
            }
            self.log_line(&line);
            // Stops file: same line with an ISO-8601 UTC timestamp in front.
            let stops = stops_path(settings, &self.watcher.state_dir);
            let stamped = format!("{} {line}", peaks::utc_now_iso8601());
            if let Some(parent) = stops.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            use std::io::Write as _;
            match std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&stops)
            {
                Ok(mut f) => {
                    let _ = writeln!(f, "{stamped}");
                }
                Err(e) => {
                    let _ = writeln!(
                        self.log,
                        "cida admit: cannot append to {}: {e}",
                        stops.display()
                    );
                }
            }
            if let Some(extra) = &self.watcher.extra_log {
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(extra)
                {
                    let _ = writeln!(f, "{line}");
                }
            }
            // Optional notifier: the line as its single argument.
            if let Some(cmd) = settings.notify_cmd.as_deref() {
                if !cmd.trim().is_empty() {
                    match std::process::Command::new(cmd).arg(&line).status() {
                        Ok(s) if s.success() => {}
                        Ok(_) => {
                            let _ = writeln!(self.log, "cida admit: notifier '{cmd}' failed");
                        }
                        Err(e) => {
                            let _ = writeln!(
                                self.log,
                                "cida admit: notifier '{cmd}' could not run: {e}"
                            );
                        }
                    }
                }
            }
            if let Some(peak) = peak_kib {
                if let Err(e) = peaks::record_and_save_for(
                    &self.watcher.state_dir,
                    &res.class,
                    res.repo.as_deref(),
                    peak,
                    settings,
                ) {
                    let _ = writeln!(self.log, "cida admit: recording peak failed: {e}");
                }
            }
            // Structured stop record + requeue-once mark (never in dry-run: handled
            // above). The mark is written first so its outcome lands in the record.
            // Metrics are the pre-TERM snapshot taken above.
            let mut event = requeue::new_event(
                &res.id,
                &res.unit,
                &res.class,
                res.repo.clone(),
                res.work_id.clone(),
                why,
                detail.clone(),
                usage,
                res.peak_kib,
            );
            event.memory_current_kib = snap_memory_current;
            event.memory_peak_kib = snap_memory_peak;
            event.pids_current = snap_pids_current;
            event.pids_max = snap_pids_max;
            if let Some(work_id) = res.work_id.as_deref() {
                match requeue::record_stop_mark(&self.watcher.state_dir, work_id, &event) {
                    Ok((requeued, restart_blocked)) => {
                        event.requeued = requeued;
                        event.restart_blocked = restart_blocked;
                    }
                    Err(e) => {
                        let _ = writeln!(self.log, "cida admit: requeue mark failed: {e}");
                    }
                }
            }
            let events_path = requeue::stops_events_path(settings, &self.watcher.state_dir);
            if let Err(e) = requeue::append_stop_event(&events_path, &event) {
                let _ = writeln!(
                    self.log,
                    "cida admit: cannot append to {}: {e}",
                    events_path.display()
                );
            }
            self.remove(&res.id);
            self.forget(&res.id);
            pending.push(PendingKill {
                res,
                usage_kib: usage,
                samples,
                deadline: Instant::now() + Duration::from_secs(settings.grace_s),
            });
        }
        pending
    }

    /// KILL phase: for each scope whose grace expired (or all when `force`, the `--once`
    /// path after its single grace wait), re-verify identity and send KILL only then.
    fn fire_due_kills(&mut self, force: bool) {
        let now = Instant::now();
        let mut due: Vec<PendingKill> = Vec::new();
        let mut keep: Vec<PendingKill> = Vec::new();
        for p in std::mem::take(&mut self.pending_kills) {
            if force || p.deadline <= now {
                due.push(p);
            } else {
                keep.push(p);
            }
        }
        self.pending_kills = keep;
        for p in due {
            match self.verify(&p.res) {
                Ok(()) => {
                    if let Err(e) = self.units.kill(&p.res.unit, Signal::Kill) {
                        let _ = writeln!(self.log, "cida admit: KILL for {} failed: {e}", p.res.id);
                    }
                }
                Err(why) => {
                    self.log_line(&format!("cida-admit: not stopping {}: {why}", p.res.id));
                }
            }
        }
    }

    /// Evaluate every armed reservation once; collect and stop those that reached the stop
    /// condition. With `confirm_now`, an over-threshold scope short of `stop_samples` is
    /// re-evaluated back to back (no deadline wait) until it stops or drops below.
    pub fn evaluate_all(
        &mut self,
        table: &[Reservation],
        confirm_now: bool,
        waiter: &mut dyn Waiter,
    ) {
        let mut group: Vec<(Reservation, u64, u32)> = Vec::new();
        for res in table {
            if res.state != ResState::Armed {
                continue;
            }
            let (mut hit, _gone) = self.evaluate_one(res);
            if confirm_now {
                let mut guard = 0u32;
                while hit.is_none() {
                    guard += 1;
                    if guard > self.watcher.settings.stop_samples {
                        break;
                    }
                    if self.over.get(&res.id).copied().unwrap_or(0) == 0 {
                        break;
                    }
                    let (h, _) = self.evaluate_one(res);
                    hit = h;
                }
            }
            if let Some((usage, samples)) = hit {
                group.push((res.clone(), usage, samples));
            }
        }
        if !group.is_empty() {
            self.stop_group(group, waiter);
        }
    }

    /// The process-ceiling check for one armed reservation, in one sample: hit when
    /// `pids.events` shows the `max` counter above zero, or `pids.current` exceeds the
    /// reservation's `tasks_max`. Identity is re-verified first (a mismatch logs
    /// `not stopping` and never signals). Returns `(pids_events_max, pids_current)`
    /// readings for the stop record when hit. No `stop_samples` confirmation: a fork
    /// bomb does not wait.
    fn evaluate_pids_ceiling(&mut self, res: &Reservation) -> Option<(u64, Option<u64>)> {
        if res.state != ResState::Armed || res.tasks_max == 0 {
            return None;
        }
        if self.pending_kills.iter().any(|p| p.res.id == res.id) {
            return None;
        }
        let cgroup = res.cgroup.as_deref()?;
        let dir = reservations::cgroup_dir(&self.watcher.cgroup_root, cgroup);
        let events_max = reservations::pids_events_max(&dir);
        let current = reservations::pids_current(&dir);
        let hit =
            events_max.is_some_and(|n| n > 0) || current.is_some_and(|cur| cur > res.tasks_max);
        if !hit {
            return None;
        }
        if let Err(why) = self.verify(res) {
            self.log_line(&format!("cida-admit: not stopping {}: {why}", res.id));
            return None;
        }
        Some((events_max.unwrap_or(0), current))
    }

    /// Stop every armed scope currently over its process ceiling (the PSI-event sweep,
    /// and the `pids.events` wake). Returns how many were stopped.
    fn sweep_pids_ceilings(&mut self, table: &[Reservation]) -> usize {
        let mut items: Vec<StopItem> = Vec::new();
        let mut stopped_ids: Vec<String> = Vec::new();
        for res in table {
            let Some((events_max, current)) = self.evaluate_pids_ceiling(res) else {
                continue;
            };
            let detail = match current {
                Some(cur) => format!(
                    "pids.current {cur} over tasks_max {}; pids.events max {events_max}",
                    res.tasks_max
                ),
                None => format!(
                    "pids.events max {events_max} over tasks_max {}",
                    res.tasks_max
                ),
            };
            let usage = res.cgroup.as_deref().map_or(0, |cg| {
                reservations::committed_kib(&reservations::cgroup_dir(
                    &self.watcher.cgroup_root,
                    cg,
                ))
                .unwrap_or(0)
            });
            items.push(StopItem {
                res: res.clone(),
                usage_kib: usage,
                samples: 1,
                why: StopReason::PidsCeiling,
                detail,
            });
            stopped_ids.push(res.id.clone());
        }
        if items.is_empty() {
            return 0;
        }
        let termed = self.stop_group_term(items);
        let count = termed.len();
        self.pending_kills.extend(termed);
        let _ = stopped_ids;
        count
    }

    /// Handle one PSI pressure event: sweep process ceilings first (a fork bomb under
    /// pressure goes at once), then — when `MemAvailable` is below the guard floor —
    /// stop the one verified victim [`select_pressure_victim`] chooses.
    fn handle_pressure_event(&mut self, table: &[Reservation]) {
        self.sweep_pids_ceilings(table);
        let floor_kib = self.watcher.settings.guard_floor_mib.saturating_mul(1024);
        let Some(available) = mem_available_kib(&self.watcher.proc_root) else {
            return;
        };
        if available >= floor_kib {
            return;
        }
        // Collect verified stoppable candidates; identity failures are logged, never stopped.
        let mut owned: Vec<(Reservation, u64)> = Vec::new();
        for res in table {
            if res.state != ResState::Armed || res.stop_kib == 0 {
                continue;
            }
            if self.pending_kills.iter().any(|p| p.res.id == res.id) {
                continue;
            }
            let Some(cgroup) = res.cgroup.as_deref() else {
                continue;
            };
            let dir = reservations::cgroup_dir(&self.watcher.cgroup_root, cgroup);
            if !dir.exists() {
                continue;
            }
            if let Err(why) = self.verify(res) {
                self.log_line(&format!("cida-admit: not stopping {}: {why}", res.id));
                continue;
            }
            let committed = reservations::committed_kib(&dir).unwrap_or(0);
            owned.push((res.clone(), committed));
        }
        let candidates: Vec<VictimCandidate<'_>> = owned
            .iter()
            .map(|(res, committed)| VictimCandidate {
                res,
                committed_kib: *committed,
            })
            .collect();
        let Some(choice) = select_pressure_victim(&candidates) else {
            self.log_line(
                "cida-guard: memory pressure below floor but no stoppable factory scope is running",
            );
            return;
        };
        let (id, why, detail, committed) = match &choice {
            PressureChoice::OverReservation {
                id,
                excess_kib,
                committed_kib,
            } => (
                id.clone(),
                StopReason::PressureOverReservation,
                format!(
                    "memory pressure below guard floor; committed {committed_kib} KiB exceeds its reservation by {excess_kib} KiB"
                ),
                *committed_kib,
            ),
            PressureChoice::Youngest { id, committed_kib } => (
                id.clone(),
                StopReason::PressureYoungest,
                format!(
                    "memory pressure below guard floor; youngest stoppable scope at {committed_kib} KiB committed"
                ),
                *committed_kib,
            ),
        };
        let Some((victim, _)) = owned.iter().find(|(res, _)| res.id == id).cloned() else {
            return;
        };
        let termed = self.stop_group_term(vec![StopItem {
            res: victim,
            usage_kib: committed,
            samples: 1,
            why,
            detail,
        }]);
        self.pending_kills.extend(termed);
    }

    /// The next real deadline: pending expiry, confirm re-check, or grace expiry.
    fn next_deadline(&self, table: &[Reservation]) -> Option<Instant> {
        let now = Instant::now();
        let mut best: Option<Instant> = None;
        let ttl = self.watcher.settings.reservation_ttl_s as i64;
        let now_epoch = reservations::now_epoch();
        for r in table {
            if r.state == ResState::Pending {
                let remain = (r.granted_at + ttl) - now_epoch;
                let d = if remain <= 0 {
                    now
                } else {
                    now + Duration::from_secs(remain as u64)
                };
                if best.is_none_or(|b| d < b) {
                    best = Some(d);
                }
            }
        }
        for d in self.confirm_at.values() {
            if best.is_none_or(|b| *d < b) {
                best = Some(*d);
            }
        }
        for p in &self.pending_kills {
            if best.is_none_or(|b| p.deadline < b) {
                best = Some(p.deadline);
            }
        }
        best
    }

    /// Fire the earliest due deadline after a `wait` timeout (the waiter contract: an empty
    /// return means the deadline it was given expired).
    fn fire_earliest_deadline(&mut self, table: &mut Vec<Reservation>) {
        // Grace expiry first if it is the earliest or already due.
        let now = Instant::now();
        let grace_due = self.pending_kills.iter().any(|p| p.deadline <= now);
        // Confirm re-checks that are the earliest deadline this wake.
        let earliest_confirm = self
            .confirm_at
            .iter()
            .min_by_key(|(_, d)| *d)
            .map(|(id, d)| (id.clone(), *d));
        // Pending expiries.
        let now_epoch = reservations::now_epoch();
        let ttl = self.watcher.settings.reservation_ttl_s as i64;
        let expired_pending: Vec<String> = table
            .iter()
            .filter(|r| {
                r.state == ResState::Pending && now_epoch.saturating_sub(r.granted_at) > ttl
            })
            .map(|r| r.id.clone())
            .collect();
        if !expired_pending.is_empty() && (earliest_confirm.is_none() || grace_due) {
            // handled below together with confirm/grace checks
        }
        let mut fired = false;
        if grace_due {
            self.fire_due_kills(false);
            fired = true;
        }
        if let Some((id, deadline)) = &earliest_confirm {
            if deadline <= &now || !grace_due {
                if let Some(res) = table.iter().find(|r| &r.id == id).cloned() {
                    self.confirm_at.remove(id);
                    let (hit, _gone) = self.evaluate_one(&res);
                    if let Some((usage, samples)) = hit {
                        let termed =
                            self.stop_group_term(vec![over_item(res.clone(), usage, samples)]);
                        self.pending_kills.extend(termed);
                    }
                    fired = true;
                }
            }
        }
        if !expired_pending.is_empty() && !fired {
            // Pending expiry is the reason we woke.
            if !self.watcher.dry_run {
                let expired = expired_pending.clone();
                let _ = reservations::with_reservations(
                    &self.watcher.state_dir,
                    &self.watcher.boot_id,
                    |r| {
                        r.items
                            .retain(|x| !(x.state == ResState::Pending && expired.contains(&x.id)));
                    },
                );
            }
            table.retain(|r| !expired_pending.contains(&r.id));
            fired = true;
        }
        let _ = fired;
    }

    fn sync_watches(&mut self, waiter: &mut dyn Waiter, table: &[Reservation]) {
        let wanted: Vec<String> = table
            .iter()
            .filter(|r| r.state == ResState::Armed)
            .map(|r| r.id.clone())
            .collect();
        // Remove watches for reservations no longer armed/present.
        let stale: Vec<String> = self
            .watch_wd
            .keys()
            .filter(|id| !wanted.contains(*id))
            .cloned()
            .collect();
        for id in stale {
            if let Some((memory_wd, pids_wd)) = self.watch_wd.remove(&id) {
                if let Some(wd) = memory_wd {
                    waiter.remove_watch(wd);
                }
                if let Some(wd) = pids_wd {
                    waiter.remove_watch(wd);
                }
            }
            self.watch_failed.remove(&id);
            self.forget(&id);
        }
        let mut failed_now: Vec<Reservation> = Vec::new();
        for r in table {
            if r.state != ResState::Armed
                || self.watch_wd.contains_key(&r.id)
                || self.watch_failed.contains(&r.id)
            {
                continue;
            }
            let Some(cgroup) = r.cgroup.as_deref() else {
                continue;
            };
            let dir = reservations::cgroup_dir(&self.watcher.cgroup_root, cgroup);
            let events_file = dir.join("memory.events");
            // Watch BOTH event files: memory.high crossings wake on memory.events,
            // process-ceiling hits on pids.events.
            let memory_wd = waiter.add_watch(&events_file);
            let pids_wd = waiter.add_watch(&dir.join("pids.events"));
            match memory_wd {
                Some(wd) => {
                    self.watch_wd.insert(r.id.clone(), (Some(wd), pids_wd));
                }
                // Not fatal: the scope may have just ended. Log one line, evaluate this
                // reservation once immediately (drops it if its cgroup is gone).
                None => {
                    // The pids watch was already added above: remove it now
                    // or it leaks (never tracked, never removed).
                    if let Some(wd) = pids_wd {
                        waiter.remove_watch(wd);
                    }
                    self.log_line(&format!(
                        "cida-admit: cannot watch {} for {}",
                        events_file.display(),
                        r.id
                    ));
                    self.watch_failed.insert(r.id.clone());
                    failed_now.push(r.clone());
                }
            }
        }
        for r in failed_now {
            let _ = self.evaluate_one(&r);
        }
    }

    /// `--once`: evaluate every armed reservation once (with `--confirm-now`, back to back)
    /// and exit. Does not wait for events, but does wait out one grace for any scope
    /// still pending a KILL when the pass ends (the ceiling sweep parks its victims in
    /// `pending_kills` without firing; `evaluate_all` only fires KILLs for the
    /// over-reservation group it stops itself).
    pub fn run_once(&mut self, waiter: &mut dyn Waiter, confirm_now: bool) {
        let table = self.load();
        // Ceilings first: `guard --once` must catch pids-ceiling hits too,
        // not only over-reservation stops.
        self.sweep_pids_ceilings(&table);
        let table = self.load();
        self.evaluate_all(&table, confirm_now, waiter);
        if !self.pending_kills.is_empty() {
            // Survivors of the ceiling sweep (or of a stop `evaluate_all`
            // collected but whose group path left them pending): one shared
            // grace wait through the waiter, then KILL — the same single-wait
            // shape `stop_group` uses for over-reservation stops.
            let grace = Duration::from_secs(self.watcher.settings.grace_s);
            if let Err(e) = waiter.wait(Some(grace)) {
                let _ = writeln!(self.log, "cida admit: waiting out the grace failed: {e}");
            }
            self.fire_due_kills(true);
        }
    }

    /// The event loop (forever, or `max_steps` iterations for tests). Blocks in `wait` with
    /// the next real deadline — forever when nothing is armed and nothing is pending.
    /// The loop body, split out so startup success/failure is a value: returns `Err` when
    /// the watcher must exit 1 (setup failed, or a wait failed — never treated as a timeout).
    /// Bounded by `max_steps` in tests; in production the caller passes `None` and the
    /// loop ends only on error.
    pub fn run_loop_inner(
        &mut self,
        waiter: &mut dyn Waiter,
        max_steps: Option<usize>,
    ) -> Result<(), String> {
        self.setup_loop(waiter)?;
        let mut table = self.load();
        // Catch scopes already over their process ceiling before watches are
        // armed (a `pids.events` wake may never come for a pre-existing hit).
        self.sweep_pids_ceilings(&table);
        table = self.load();
        self.sync_watches(waiter, &table);
        // Evaluate every armed scope once at start.
        self.evaluate_all(&table, false, waiter);
        let mut steps = 0usize;
        loop {
            if let Some(max) = max_steps {
                if steps >= max {
                    break;
                }
            }
            steps += 1;
            let deadline = self.next_deadline(&table);
            let timeout = deadline.map(|d| d.saturating_duration_since(Instant::now()));
            // A wait failure is an error the loop exits on, never "no events".
            let events: Vec<Event> = waiter.wait(timeout)?;
            if events.is_empty() {
                if deadline.is_none() {
                    // Nothing armed and nothing pending: a real waiter blocks forever
                    // here, so an empty return means the deadline count above changed
                    // under us or (tests, fake waiter) the queue ran dry. In production
                    // (`max_steps` is `None`) the loop must NOT exit 0: reload (a state
                    // change we may have missed) and keep waiting. With a step budget
                    // (tests) the iteration ends normally.
                    if max_steps.is_none() {
                        table = self.load();
                        self.sync_watches(waiter, &table);
                        continue;
                    }
                    break;
                }
                self.fire_earliest_deadline(&mut table);
                // A pending prune or a vanished scope changes the watch set.
                self.sync_watches(waiter, &table);
                continue;
            }
            let mut state_changed = false;
            let mut touched: Vec<String> = Vec::new();
            let mut ceiling_touched: Vec<String> = Vec::new();
            let mut pressure_fired = false;
            for ev in &events {
                if ev.pressure {
                    pressure_fired = true;
                    continue;
                }
                if ev.path == self.watcher.state_dir
                    || ev.path.parent() == Some(self.watcher.state_dir.as_path())
                {
                    let name = ev
                        .path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned());
                    if name.as_deref() == Some("reservations.json") {
                        state_changed = true;
                    }
                    continue;
                }
                // A memory.events / pids.events wake for one armed scope: match by
                // the watched path stored for this reservation.
                for r in table.clone() {
                    if r.state != ResState::Armed {
                        continue;
                    }
                    let Some(cgroup) = r.cgroup.as_deref() else {
                        continue;
                    };
                    let dir = reservations::cgroup_dir(&self.watcher.cgroup_root, cgroup);
                    if ev.path == dir.join("memory.events") {
                        touched.push(r.id.clone());
                    }
                    if ev.path == dir.join("pids.events") {
                        ceiling_touched.push(r.id.clone());
                    }
                    if ev.ignored && r.id.len() == 32 && ev.path.to_string_lossy().contains(&r.id) {
                        touched.push(r.id.clone());
                    }
                }
            }
            if pressure_fired {
                // PSI trigger: process ceilings first, then the floor victim.
                self.handle_pressure_event(&table);
                table = self.load();
                self.sync_watches(waiter, &table);
            }
            if ceiling_touched.is_empty() && !pressure_fired {
                // (the pressure sweep above already covered ceilings this wake)
            }
            for id in &ceiling_touched {
                if let Some(res) = table.iter().find(|r| &r.id == id).cloned() {
                    // One sample, no confirmation delay: a ceiling hit stops at once.
                    if self.evaluate_pids_ceiling(&res).is_some() {
                        let _ = self.sweep_pids_ceilings(&[res]);
                    }
                }
            }
            if !ceiling_touched.is_empty() || pressure_fired {
                // Ceiling stops removed their reservations: reload before any
                // further evaluation this wake so a scope is never stopped twice.
                table = self.load();
            }
            if state_changed {
                table = self.load();
                self.sync_watches(waiter, &table);
                // A newly armed scope may already be over its process ceiling.
                self.sweep_pids_ceilings(&table);
                table = self.load();
                // Evaluate every armed scope whenever the reservation file changes.
                self.evaluate_all(&table, false, waiter);
                // Drop watches/samples of vanished reservations is handled by sync.
                table = self.load();
                self.sync_watches(waiter, &table);
                continue;
            }
            touched.sort();
            touched.dedup();
            for id in touched {
                if let Some(res) = table.iter().find(|r| r.id == id).cloned() {
                    let (hit, _gone) = self.evaluate_one(&res);
                    if let Some((usage, samples)) = hit {
                        let termed =
                            self.stop_group_term(vec![over_item(res.clone(), usage, samples)]);
                        self.pending_kills.extend(termed);
                    }
                }
            }
            // Fire grace deadlines that passed while events were processed.
            if self
                .pending_kills
                .iter()
                .any(|p| p.deadline <= Instant::now())
            {
                self.fire_due_kills(false);
            }
            // Cleanups: expired pendings and vanished cgroups are refreshed on the next load;
            // resync watches in case a scope vanished (evaluate_one dropped it).
            let before: Vec<String> = table.iter().map(|r| r.id.clone()).collect();
            let fresh = self.load();
            let after: Vec<String> = fresh.iter().map(|r| r.id.clone()).collect();
            if before != after {
                table = fresh;
            }
            self.sync_watches(waiter, &table);
        }
        Ok(())
    }

    /// The event loop (forever, or `max_steps` iterations for tests). Blocks in `wait` with
    /// the next real deadline — forever when nothing is armed and nothing is pending.
    /// Kept for callers/tests that ignore the result; `run_loop_inner` reports failures.
    pub fn run_loop(&mut self, waiter: &mut dyn Waiter, max_steps: Option<usize>) {
        let _ = self.run_loop_inner(waiter, max_steps);
    }
}

/// Run the watcher forever (the systemd unit restarts it).
pub fn run_watch_forever(
    watcher: &Watcher,
    units: &dyn Units,
    waiter: &mut dyn Waiter,
    log: &mut dyn Write,
) -> Result<(), String> {
    let mut engine = Engine::new(watcher, units, log);
    engine.run_loop_inner(waiter, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admit::events::FakeWaiter;
    use crate::admit::reservations::{self, ResState, Reservation};
    use crate::admit::units::{FakeUnits, Signal, UnitFacts};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    struct World {
        root: PathBuf,
        state: PathBuf,
        cg_root: PathBuf,
        proc_root: PathBuf,
    }

    impl World {
        fn new(name: &str) -> World {
            let n = NEXT.fetch_add(1, Ordering::SeqCst);
            let root = std::env::temp_dir().join(format!(
                "cida-admit-watch-{}-{name}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&root);
            let state = root.join("state");
            let cg_root = root.join("cgroup");
            let proc_root = root.join("proc");
            std::fs::create_dir_all(&state).expect("mkdir");
            std::fs::create_dir_all(&cg_root).expect("mkdir");
            std::fs::create_dir_all(proc_root.join("self")).expect("mkdir");
            std::fs::create_dir_all(proc_root.join("sys/kernel/random")).expect("mkdir");
            std::fs::write(proc_root.join("sys/kernel/random/boot_id"), "boot-test\n").expect("w");
            std::fs::write(
                proc_root.join("self/cgroup"),
                "0::/user.slice/user-1000.slice/watcher.scope\n",
            )
            .expect("w");
            World {
                root,
                state,
                cg_root,
                proc_root,
            }
        }
        fn uid(&self) -> u32 {
            reservations::self_uid(&self.proc_root)
        }
        fn cgroup_dir(&self, rel: &str) -> PathBuf {
            let d = self.cg_root.join(rel.trim_start_matches('/'));
            std::fs::create_dir_all(&d).expect("mkdir");
            d
        }
        fn make_scope(&self, id: &str, anon_bytes: u64) -> (String, u64, PathBuf) {
            let unit = reservations::unit_for(id);
            let cg = format!("/user.slice/user-1000.slice/{unit}");
            let dir = self.cgroup_dir(&cg);
            std::fs::write(
                dir.join("memory.stat"),
                format!("anon {anon_bytes}\nshmem 0\n"),
            )
            .expect("w");
            std::fs::write(dir.join("memory.current"), format!("{anon_bytes}\n")).expect("w");
            std::fs::write(dir.join("memory.peak"), format!("{anon_bytes}\n")).expect("w");
            std::fs::write(dir.join("memory.events"), "").expect("w");
            let inode = std::fs::metadata(&dir).expect("meta").ino();
            (cg, inode, dir)
        }
        #[allow(clippy::too_many_arguments)]
        fn armed(
            &self,
            id: &str,
            class: &str,
            peak_kib: u64,
            stop_kib: u64,
            cg: &str,
            inode: u64,
            inv: &str,
        ) -> Reservation {
            Reservation {
                id: id.to_string(),
                class: class.to_string(),
                peak_kib,
                stop_kib,
                owner_uid: self.uid(),
                boot_id: "boot-test".to_string(),
                unit: reservations::unit_for(id),
                granted_at: 1000,
                state: ResState::Armed,
                invocation_id: Some(inv.to_string()),
                cgroup: Some(cg.to_string()),
                cgroup_inode: Some(inode),
                armed_at: Some(1000),
                repo: None,
                work_id: None,
                tasks_max: 0,
            }
        }
        fn facts_for(&self, res: &Reservation) -> UnitFacts {
            UnitFacts {
                invocation_id: res.invocation_id.clone().unwrap_or_default(),
                control_group: res.cgroup.clone().unwrap_or_default(),
                description: reservations::expected_description(&res.id, &res.class),
                active_state: "active".to_string(),
            }
        }
        fn save(&self, items: Vec<Reservation>) {
            reservations::save(
                &self.state,
                &reservations::Reservations {
                    boot_id: "boot-test".to_string(),
                    last_admitted_at: None,
                    items,
                },
            )
            .expect("save");
        }
        fn watcher(&self, dry: bool) -> Watcher {
            let settings = Settings {
                grace_s: 0, // tests: the grace deadline is already due
                ..Settings::default()
            };
            Watcher {
                settings,
                state_dir: self.state.clone(),
                cgroup_root: self.cg_root.clone(),
                proc_root: self.proc_root.clone(),
                boot_id: "boot-test".to_string(),
                dry_run: dry,
                extra_log: None,
                enable_psi: false,
            }
        }
        fn snapshot_tree(&self) -> Vec<(String, Vec<u8>)> {
            fn walk(dir: &Path, base: &Path, out: &mut Vec<(String, Vec<u8>)>) {
                for e in std::fs::read_dir(dir).expect("dir") {
                    let e = e.expect("entry");
                    let p = e.path();
                    let rel = p
                        .strip_prefix(base)
                        .expect("rel")
                        .to_string_lossy()
                        .into_owned();
                    if p.is_dir() {
                        walk(&p, base, out);
                    } else {
                        out.push((rel, std::fs::read(&p).expect("read")));
                    }
                }
            }
            let mut out = Vec::new();
            if self.state.exists() {
                walk(&self.state, &self.state, &mut out);
            }
            out.sort();
            out
        }
    }
    impl Drop for World {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn two_sample_engine<'a>(
        w: &'a Watcher,
        units: &'a FakeUnits,
        log: &'a mut Vec<u8>,
    ) -> Engine<'a> {
        Engine::new(w, units, log)
    }

    #[test]
    fn compositor_and_identity_mismatches_refuse() {
        // (a) a hand-written reservation naming a pre-existing session scope
        {
            let w = World::new("compositor");
            let mut res = w.armed(
                "a".repeat(32).as_str(),
                "builder",
                2048 * 1024,
                3072 * 1024,
                "/user.slice/user-1000.slice/session-c1.scope",
                1,
                "inv",
            );
            // point it at the session scope: unit/cgroup mismatch by construction
            res.unit = "session-c1.scope".to_string();
            res.cgroup = Some("/user.slice/user-1000.slice/session-c1.scope".to_string());
            let dir = w.cgroup_dir("/user.slice/user-1000.slice/session-c1.scope");
            std::fs::write(
                dir.join("memory.stat"),
                format!("anon {}\nshmem 0\n", 8u64 * 1024 * 1024 * 1024),
            )
            .expect("w");
            w.save(vec![res.clone()]);
            let mut units = FakeUnits::new();
            units.set(
                "session-c1.scope",
                UnitFacts {
                    invocation_id: "inv".into(),
                    control_group: "/user.slice/user-1000.slice/session-c1.scope".into(),
                    description: "x".into(),
                    active_state: "active".into(),
                },
            );
            let watcher = w.watcher(false);
            let mut log: Vec<u8> = Vec::new();
            let mut waiter = FakeWaiter::new();
            let mut eng = two_sample_engine(&watcher, &units, &mut log);
            eng.run_once(&mut waiter, true);
            assert!(
                units.kill_calls().is_empty(),
                "kills: {:?}",
                units.kill_calls()
            );
            assert!(
                String::from_utf8_lossy(&log).contains("not stopping"),
                "{}",
                String::from_utf8_lossy(&log)
            );
        }
        // (b)-(f) each single-field mismatch on an otherwise real scope
        let cases: [&str; 5] = ["invocation", "description", "inode", "boot", "uid"];
        for case in cases {
            let w = World::new(&format!("mismatch-{case}"));
            let id = "b".repeat(32);
            let (cg, inode, _dir) = w.make_scope(&id, 8 * 1024 * 1024 * 1024);
            let mut res = w.armed(
                &id,
                "builder",
                2048 * 1024,
                3072 * 1024,
                &cg,
                inode,
                "inv-1",
            );
            match case {
                "invocation" => {
                    res.invocation_id = Some("other".to_string());
                }
                "boot" => {
                    res.boot_id = "other-boot".to_string();
                }
                "uid" => {
                    res.owner_uid += 1;
                }
                "inode" => {
                    res.cgroup_inode = Some(inode + 999);
                }
                _ => {}
            }
            let mut facts = w.facts_for(&res);
            if case == "description" {
                facts.description = "something else".to_string();
            }
            if case == "invocation" {
                facts.invocation_id = "inv-1".to_string();
            }
            w.save(vec![res.clone()]);
            let mut units = FakeUnits::new();
            units.set(&res.unit, facts);
            let watcher = w.watcher(false);
            let mut log: Vec<u8> = Vec::new();
            let mut waiter = FakeWaiter::new();
            let mut eng = two_sample_engine(&watcher, &units, &mut log);
            eng.run_once(&mut waiter, true);
            assert!(
                units.kill_calls().is_empty(),
                "{case}: kills {:?}",
                units.kill_calls()
            );
        }
    }

    #[test]
    fn over_limit_stops_after_stop_samples_with_shared_grace() {
        let w = World::new("overlimit");
        let id1 = "c".repeat(32);
        let id2 = "d".repeat(32);
        let (cg1, ino1, _) = w.make_scope(&id1, 8 * 1024 * 1024 * 1024);
        let (cg2, ino2, _) = w.make_scope(&id2, 8 * 1024 * 1024 * 1024);
        let r1 = w.armed(
            &id1,
            "builder",
            2048 * 1024,
            3072 * 1024,
            &cg1,
            ino1,
            "inv-1",
        );
        let r2 = w.armed(
            &id2,
            "builder",
            2048 * 1024,
            3072 * 1024,
            &cg2,
            ino2,
            "inv-2",
        );
        w.save(vec![r1.clone(), r2.clone()]);
        let mut units = FakeUnits::new();
        units.set(&r1.unit, w.facts_for(&r1));
        units.set(&r2.unit, w.facts_for(&r2));
        let watcher = w.watcher(false);
        let mut log: Vec<u8> = Vec::new();
        let mut waiter = FakeWaiter::new();
        let mut eng = two_sample_engine(&watcher, &units, &mut log);
        eng.run_once(&mut waiter, true);
        let kills = units.kill_calls();
        // Both TERMed before the first KILL (one shared grace then KILLs).
        let term_at: Vec<usize> = kills
            .iter()
            .enumerate()
            .filter(|(_, (_, s))| *s == Signal::Term)
            .map(|(i, _)| i)
            .collect();
        let kill_at: Vec<usize> = kills
            .iter()
            .enumerate()
            .filter(|(_, (_, s))| *s == Signal::Kill)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(term_at.len(), 2, "{kills:?}");
        assert_eq!(kill_at.len(), 2, "{kills:?}");
        assert!(
            term_at.iter().max().unwrap() < kill_at.iter().min().unwrap(),
            "{kills:?}"
        );
        // reservations removed; stops file exactly one line per scope
        let left = reservations::with_reservations(&w.state, "boot-test", |r| r.items.len())
            .expect("load");
        assert_eq!(left, 0);
        let stops = std::fs::read_to_string(w.state.join("stops.log")).expect("stops");
        assert_eq!(stops.lines().count(), 2, "{stops}");
        assert!(
            stops
                .lines()
                .all(|l| l.contains("cida-admit: stopped builder")),
            "{stops}"
        );
        let text = String::from_utf8_lossy(&log);
        assert_eq!(
            text.lines()
                .filter(|l| l.starts_with("cida-admit: stopped"))
                .count(),
            2,
            "{text}"
        );
    }

    #[test]
    fn spike_resets_the_count() {
        let w = World::new("spike");
        let id = "e".repeat(32);
        let (cg, ino, dir) = w.make_scope(&id, 8 * 1024 * 1024 * 1024); // over
        let r = w.armed(&id, "builder", 2048 * 1024, 3072 * 1024, &cg, ino, "inv");
        w.save(vec![r.clone()]);
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        let watcher = w.watcher(false);
        let mut log: Vec<u8> = Vec::new();
        let mut waiter = FakeWaiter::new();
        let mut eng = two_sample_engine(&watcher, &units, &mut log);
        eng.run_once(&mut waiter, false); // one over sample
        assert!(units.kill_calls().is_empty());
        // drops below: resets
        std::fs::write(dir.join("memory.stat"), "anon 0\nshmem 0\n").expect("w");
        eng.run_once(&mut waiter, false);
        assert!(units.kill_calls().is_empty());
        // over again once: still only 1 consecutive sample -> no stop
        std::fs::write(
            dir.join("memory.stat"),
            format!("anon {}\nshmem 0\n", 8u64 * 1024 * 1024 * 1024),
        )
        .expect("w");
        eng.run_once(&mut waiter, false);
        assert!(units.kill_calls().is_empty(), "{:?}", units.kill_calls());
        // and the second consecutive over sample stops
        eng.run_once(&mut waiter, false);
        assert!(!units.kill_calls().is_empty());
    }

    #[test]
    fn below_threshold_takes_no_sample() {
        let w = World::new("below");
        let id = "f".repeat(32);
        let (cg, ino, _) = w.make_scope(&id, 1024 * 1024);
        let r = w.armed(&id, "builder", 2048 * 1024, 3072 * 1024, &cg, ino, "inv");
        w.save(vec![r.clone()]);
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        let watcher = w.watcher(false);
        let mut log: Vec<u8> = Vec::new();
        let mut waiter = FakeWaiter::new();
        let mut eng = two_sample_engine(&watcher, &units, &mut log);
        eng.run_once(&mut waiter, true);
        assert!(units.kill_calls().is_empty());
        assert!(eng.over.get(&id).copied().unwrap_or(9) == 0);
    }

    #[test]
    fn dry_run_changes_no_state() {
        let w = World::new("dry");
        let id = "1".repeat(32);
        let (cg, ino, _) = w.make_scope(&id, 8 * 1024 * 1024 * 1024);
        let r = w.armed(&id, "builder", 2048 * 1024, 3072 * 1024, &cg, ino, "inv");
        w.save(vec![r.clone()]);
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        let before = w.snapshot_tree();
        let watcher = w.watcher(true);
        let mut log: Vec<u8> = Vec::new();
        let mut waiter = FakeWaiter::new();
        let mut eng = two_sample_engine(&watcher, &units, &mut log);
        eng.run_once(&mut waiter, true);
        assert!(units.kill_calls().is_empty());
        let text = String::from_utf8_lossy(&log);
        assert!(text.contains("would stop builder"), "{text}");
        let after = w.snapshot_tree();
        assert_eq!(before, after, "dry run must not change the state dir");
    }

    #[test]
    fn stops_file_and_notify_once_per_stop() {
        let w = World::new("notify");
        let id = "2".repeat(32);
        let (cg, ino, _) = w.make_scope(&id, 8 * 1024 * 1024 * 1024);
        let r = w.armed(&id, "builder", 2048 * 1024, 3072 * 1024, &cg, ino, "inv");
        w.save(vec![r.clone()]);
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        let notify_log = w.root.join("notify.log");
        let notify_script = w.root.join("notify.sh");
        std::fs::write(
            &notify_script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"{}\"\n",
                notify_log.display()
            ),
        )
        .expect("w");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&notify_script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
        let mut watcher = w.watcher(false);
        watcher.settings.notify_cmd = Some(notify_script.to_string_lossy().into_owned());
        let mut log: Vec<u8> = Vec::new();
        let mut waiter = FakeWaiter::new();
        let mut eng = two_sample_engine(&watcher, &units, &mut log);
        eng.run_once(&mut waiter, true);
        assert_eq!(units.kill_calls().len(), 2);
        let notified = std::fs::read_to_string(&notify_log).expect("notify log");
        assert_eq!(notified.lines().count(), 1, "{notified}");
        assert!(
            notified.contains("cida-admit: stopped builder"),
            "{notified}"
        );
        let stops = std::fs::read_to_string(w.state.join("stops.log")).expect("stops");
        assert_eq!(stops.lines().count(), 1);
    }

    #[test]
    fn vanished_cgroup_is_removed_nothing_signalled() {
        let w = World::new("gone");
        let id = "3".repeat(32);
        let (cg, ino, dir) = w.make_scope(&id, 8 * 1024 * 1024 * 1024);
        let r = w.armed(&id, "builder", 2048 * 1024, 3072 * 1024, &cg, ino, "inv");
        w.save(vec![r.clone()]);
        std::fs::remove_dir_all(&dir).expect("rm");
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        let watcher = w.watcher(false);
        let mut log: Vec<u8> = Vec::new();
        let mut waiter = FakeWaiter::new();
        let mut eng = two_sample_engine(&watcher, &units, &mut log);
        eng.run_once(&mut waiter, true);
        assert!(units.kill_calls().is_empty());
        let left = reservations::with_reservations(&w.state, "boot-test", |x| x.items.len())
            .expect("load");
        assert_eq!(left, 0, "vanished scope's reservation removed");
    }

    #[test]
    fn watcher_inside_target_is_refused() {
        let w = World::new("selfinside");
        let id = "4".repeat(32);
        let (cg, ino, _) = w.make_scope(&id, 8 * 1024 * 1024 * 1024);
        let r = w.armed(&id, "builder", 2048 * 1024, 3072 * 1024, &cg, ino, "inv");
        w.save(vec![r.clone()]);
        // the watcher's own cgroup IS the target scope
        std::fs::write(w.proc_root.join("self/cgroup"), format!("0::{cg}\n")).expect("w");
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        let watcher = w.watcher(false);
        let mut log: Vec<u8> = Vec::new();
        let mut waiter = FakeWaiter::new();
        let mut eng = two_sample_engine(&watcher, &units, &mut log);
        eng.run_once(&mut waiter, true);
        assert!(units.kill_calls().is_empty());
    }

    /// A waiter whose `add_watch` always fails (for the state-dir failure test).
    struct FailingWaiter;
    impl Waiter for FailingWaiter {
        fn add_watch(&mut self, _path: &Path) -> Option<i32> {
            None
        }
        fn remove_watch(&mut self, _wd: i32) {}
        fn wait(&mut self, _deadline: Option<Duration>) -> Result<Vec<Event>, String> {
            Ok(Vec::new())
        }
    }

    #[test]
    fn state_dir_watch_failure_is_an_error_not_a_silent_block() {
        let w = World::new("statewatchfail");
        let watcher = w.watcher(false);
        let units = FakeUnits::new();
        let mut log: Vec<u8> = Vec::new();
        let mut eng = Engine::new(&watcher, &units, &mut log);
        let mut waiter = FailingWaiter;
        let err = eng
            .run_loop_inner(&mut waiter, Some(1))
            .expect_err("must fail");
        assert!(err.contains("cannot watch"), "{err}");
    }

    #[test]
    fn missing_state_dir_is_created_and_later_file_creation_wakes() {
        // Real inotify: setup on a not-yet-existing state dir creates it, and a
        // reservation file created afterwards wakes the waiter.
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "cida-admit-watch-missing-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let state = root.join("state-does-not-exist-yet");
        assert!(!state.exists());
        let cg_root = root.join("cgroup");
        let proc_root = root.join("proc");
        std::fs::create_dir_all(&cg_root).expect("mkdir");
        std::fs::create_dir_all(proc_root.join("self")).expect("mkdir");
        std::fs::create_dir_all(proc_root.join("sys/kernel/random")).expect("mkdir");
        std::fs::write(proc_root.join("sys/kernel/random/boot_id"), "boot-test\n").expect("w");
        std::fs::write(
            proc_root.join("self/cgroup"),
            "0::/user.slice/user-1000.slice/watcher.scope\n",
        )
        .expect("w");
        let watcher = Watcher {
            settings: Settings::default(),
            state_dir: state.clone(),
            cgroup_root: cg_root,
            proc_root,
            boot_id: "boot-test".to_string(),
            dry_run: false,
            extra_log: None,
            enable_psi: false,
        };
        let units = FakeUnits::new();
        let mut log: Vec<u8> = Vec::new();
        let mut eng = Engine::new(&watcher, &units, &mut log);
        let mut waiter = crate::admit::events::InotifyWaiter::new().expect("waiter");
        eng.setup_loop(&mut waiter).expect("setup");
        assert!(state.exists(), "state dir must exist after setup");
        // A reservation file created later wakes the waiter.
        let state2 = state.clone();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            reservations::save(
                &state2,
                &reservations::Reservations {
                    boot_id: "boot-test".to_string(),
                    last_admitted_at: None,
                    items: Vec::new(),
                },
            )
            .expect("save");
        });
        let mut got = Vec::new();
        for _ in 0..20 {
            let evs = waiter.wait(Some(Duration::from_millis(500))).expect("wait");
            if evs.iter().any(|e| {
                e.path
                    .file_name()
                    .map(|n| n == "reservations.json")
                    .unwrap_or(false)
            }) {
                got = evs;
                break;
            }
        }
        writer.join().expect("writer");
        assert!(
            got.iter().any(|e| {
                e.path
                    .file_name()
                    .map(|n| n == "reservations.json")
                    .unwrap_or(false)
            }),
            "create must wake the waiter: {got:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dry_run_loop_refuses_a_missing_state_dir() {
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "cida-admit-watch-drymissing-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let state = root.join("nope");
        let watcher = Watcher {
            settings: Settings::default(),
            state_dir: state.clone(),
            cgroup_root: root.join("cgroup"),
            proc_root: root.join("proc"),
            boot_id: "boot-test".to_string(),
            dry_run: true,
            extra_log: None,
            enable_psi: false,
        };
        let units = FakeUnits::new();
        let mut log: Vec<u8> = Vec::new();
        let mut eng = Engine::new(&watcher, &units, &mut log);
        let mut waiter = FailingWaiter;
        let err = eng.setup_loop(&mut waiter).expect_err("must refuse");
        assert!(err.contains("does not exist"), "{err}");
        assert!(!state.exists(), "dry-run setup must create nothing");
    }

    #[test]
    fn other_boot_reservation_never_signalled() {
        let w = World::new("otherboot");
        let id = "5".repeat(32);
        let (cg, ino, _) = w.make_scope(&id, 8 * 1024 * 1024 * 1024);
        let mut r = w.armed(&id, "builder", 2048 * 1024, 3072 * 1024, &cg, ino, "inv");
        r.boot_id = "someone-elses-boot".to_string();
        w.save(vec![r.clone()]);
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        let watcher = w.watcher(false);
        let mut log: Vec<u8> = Vec::new();
        let mut waiter = FakeWaiter::new();
        let mut eng = two_sample_engine(&watcher, &units, &mut log);
        eng.run_once(&mut waiter, true);
        assert!(units.kill_calls().is_empty());
    }

    #[test]
    fn pressure_victim_picks_largest_excess_over_reservation() {
        let w = World::new("victim-excess");
        let mib = 1024u64;
        let big = w.armed(
            &"a".repeat(32),
            "builder",
            2 * 1024 * mib,
            3 * 1024 * mib,
            "/x",
            1,
            "i",
        );
        let small_over = w.armed(
            &"b".repeat(32),
            "builder",
            2 * 1024 * mib,
            3 * 1024 * mib,
            "/x",
            1,
            "i",
        );
        let under = w.armed(
            &"c".repeat(32),
            "builder",
            2 * 1024 * mib,
            3 * 1024 * mib,
            "/x",
            1,
            "i",
        );
        let cands = vec![
            VictimCandidate {
                res: Box::leak(Box::new(under)),
                committed_kib: 1024 * mib,
            },
            VictimCandidate {
                res: Box::leak(Box::new(small_over)),
                committed_kib: 2 * 1024 * mib + 500 * mib,
            },
            VictimCandidate {
                res: Box::leak(Box::new(big)),
                committed_kib: 2 * 1024 * mib + 2 * 1024 * mib,
            },
        ];
        assert_eq!(
            select_pressure_victim(&cands),
            Some(PressureChoice::OverReservation {
                id: "a".repeat(32),
                excess_kib: 2 * 1024 * mib,
                committed_kib: 4 * 1024 * mib,
            })
        );
    }

    #[test]
    fn pressure_victim_picks_youngest_when_none_over() {
        let w = World::new("victim-youngest");
        let mut old = w.armed(
            &"a".repeat(32),
            "builder",
            4096 * 1024,
            6144 * 1024,
            "/x",
            1,
            "i",
        );
        old.armed_at = Some(1000);
        let mut young = w.armed(
            &"b".repeat(32),
            "builder",
            4096 * 1024,
            6144 * 1024,
            "/x",
            1,
            "i",
        );
        young.armed_at = Some(3000);
        young.granted_at = 2900;
        let cands = vec![
            VictimCandidate {
                res: Box::leak(Box::new(old)),
                committed_kib: 1024 * 1024,
            },
            VictimCandidate {
                res: Box::leak(Box::new(young)),
                committed_kib: 1024 * 1024,
            },
        ];
        assert_eq!(
            select_pressure_victim(&cands),
            Some(PressureChoice::Youngest {
                id: "b".repeat(32),
                committed_kib: 1024 * 1024,
            })
        );
    }

    #[test]
    fn pressure_victim_skips_unstoppable_pending_and_empty() {
        let w = World::new("victim-skip");
        let mut unstoppable = w.armed(&"a".repeat(32), "builder", 1024 * 1024, 0, "/x", 1, "i");
        unstoppable.armed_at = Some(9000);
        let mut pending = w.armed(
            &"b".repeat(32),
            "builder",
            1024 * 1024,
            2048 * 1024,
            "/x",
            1,
            "i",
        );
        pending.state = ResState::Pending;
        let cands = vec![
            VictimCandidate {
                res: Box::leak(Box::new(unstoppable)),
                committed_kib: 8 * 1024 * 1024,
            },
            VictimCandidate {
                res: Box::leak(Box::new(pending)),
                committed_kib: 8 * 1024 * 1024,
            },
        ];
        assert_eq!(select_pressure_victim(&cands), None);
        assert_eq!(select_pressure_victim(&[]), None);
    }

    fn meminfo(w: &World, available_kib: u64) {
        std::fs::create_dir_all(w.proc_root.join("pressure")).expect("mkdir");
        std::fs::write(
            w.proc_root.join("meminfo"),
            format!("MemAvailable: {available_kib} kB\n"),
        )
        .expect("meminfo");
    }

    fn pressure_watcher(w: &World, dry: bool) -> Watcher {
        let mut watcher = w.watcher(dry);
        watcher.enable_psi = true;
        watcher.settings.guard_floor_mib = 1024;
        watcher.settings.stop_samples = 5;
        watcher
    }

    #[test]
    fn pressure_event_below_floor_stops_right_victim_only() {
        let w = World::new("pressure-stop");
        meminfo(&w, 512 * 1024); // below the 1024 MiB floor
        let gib = 1024u64 * 1024; // 1 GiB in KiB (reservation fields are KiB)
        let (cg_a, ino_a, dir_a) = w.make_scope(&"a".repeat(32), 3 * gib * 1024);
        let (cg_b, ino_b, _dir_b) = w.make_scope(&"b".repeat(32), gib * 1024);
        let mut ra = w.armed(
            &"a".repeat(32),
            "builder",
            2 * gib,
            3 * gib,
            &cg_a,
            ino_a,
            "inv-a",
        );
        ra.armed_at = Some(1000);
        let mut rb = w.armed(
            &"b".repeat(32),
            "builder",
            2 * gib,
            3 * gib,
            &cg_b,
            ino_b,
            "inv-b",
        );
        rb.armed_at = Some(2000);
        rb.work_id = Some("step-pressure".to_string());
        w.save(vec![ra.clone(), rb.clone()]);
        let mut units = FakeUnits::new();
        units.set(&ra.unit, w.facts_for(&ra));
        units.set(&rb.unit, w.facts_for(&rb));
        let watcher = pressure_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let mut waiter = FakeWaiter::new();
        waiter.push(vec![Event::pressure(w.proc_root.join("pressure/memory"))]);
        let mut eng = Engine::new(&watcher, &units, &mut log);
        eng.run_loop_inner(&mut waiter, Some(2)).expect("loop");
        assert_eq!(
            waiter.pressure_watches,
            vec![(
                w.proc_root.join("pressure/memory"),
                watcher.settings.psi_trigger_stall_us,
                watcher.settings.psi_trigger_window_us
            )]
        );
        // a exceeds its 2 GiB reservation by 1 GiB; b is under: only a stops.
        let kills = units.kill_calls();
        assert!(kills.iter().all(|(u, _)| u == &ra.unit), "{kills:?}");
        assert!(kills.iter().any(|(_, s)| *s == Signal::Term));
        let events = requeue::read_stop_events(&w.state.join("stops.jsonl"));
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].id, ra.id);
        assert_eq!(events[0].why.as_str(), "pressure_over_reservation");
        assert_eq!(events[0].reserved_kib, 2 * gib);
        assert_eq!(events[0].memory_kib, 3 * gib);
        assert!(w.state.join("stops.log").exists());
        // b untouched: reservation still there, no mark (it had the work-id).
        let left = reservations::peek_reservations(&w.state, "boot-test");
        assert_eq!(left.items.len(), 1);
        assert_eq!(left.items[0].id, rb.id);
        assert!(requeue::peek_requeue(&w.state).is_empty());
        let _ = dir_a;
    }

    #[test]
    fn pressure_event_above_floor_stops_nothing() {
        let w = World::new("pressure-above");
        meminfo(&w, 8192 * 1024); // above the floor
        let gib = 1024u64 * 1024;
        let (cg, ino, _) = w.make_scope(&"c".repeat(32), 4 * gib * 1024);
        let r = w.armed(
            &"c".repeat(32),
            "builder",
            2 * gib,
            3 * gib,
            &cg,
            ino,
            "inv",
        );
        w.save(vec![r.clone()]);
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        let watcher = pressure_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let mut waiter = FakeWaiter::new();
        waiter.push(vec![Event::pressure(w.proc_root.join("pressure/memory"))]);
        let mut eng = Engine::new(&watcher, &units, &mut log);
        eng.run_loop_inner(&mut waiter, Some(2)).expect("loop");
        assert!(units.kill_calls().is_empty(), "{:?}", units.kill_calls());
        assert!(!w.state.join("stops.jsonl").exists());
    }

    #[test]
    fn pressure_event_never_stops_non_factory_scope() {
        let w = World::new("pressure-foreign");
        meminfo(&w, 512 * 1024);
        let gib = 1024u64 * 1024;
        let mut r = w.armed(&"d".repeat(32), "builder", 2 * gib, 3 * gib, "/x", 1, "inv");
        r.unit = "session-c1.scope".to_string();
        r.cgroup = Some("/user.slice/user-1000.slice/session-c1.scope".to_string());
        let dir = w.cgroup_dir("/user.slice/user-1000.slice/session-c1.scope");
        std::fs::write(
            dir.join("memory.stat"),
            format!("anon {}\nshmem 0\n", 8 * gib * 1024),
        )
        .expect("w");
        std::fs::write(dir.join("memory.events"), "").expect("w");
        w.save(vec![r.clone()]);
        let mut units = FakeUnits::new();
        units.set(
            "session-c1.scope",
            UnitFacts {
                invocation_id: "inv".into(),
                control_group: "/user.slice/user-1000.slice/session-c1.scope".into(),
                description: "x".into(),
                active_state: "active".into(),
            },
        );
        let watcher = pressure_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let mut waiter = FakeWaiter::new();
        waiter.push(vec![Event::pressure(w.proc_root.join("pressure/memory"))]);
        let mut eng = Engine::new(&watcher, &units, &mut log);
        eng.run_loop_inner(&mut waiter, Some(2)).expect("loop");
        assert!(units.kill_calls().is_empty(), "{:?}", units.kill_calls());
        assert!(
            String::from_utf8_lossy(&log).contains("not stopping"),
            "{}",
            String::from_utf8_lossy(&log)
        );
        assert!(!w.state.join("stops.jsonl").exists());
    }

    #[test]
    fn pids_ceiling_stops_at_once_in_one_sample() {
        let w = World::new("pids-ceiling");
        let gib = 1024u64 * 1024;
        let (cg, ino, dir) = w.make_scope(&"e".repeat(32), gib * 1024);
        std::fs::write(dir.join("pids.events"), "max 1\n").expect("w");
        std::fs::write(dir.join("pids.current"), "999\n").expect("w");
        let mut r = w.armed(
            &"e".repeat(32),
            "builder",
            2 * gib,
            3 * gib,
            &cg,
            ino,
            "inv",
        );
        r.tasks_max = 2500;
        r.work_id = Some("step-fork".to_string());
        w.save(vec![r.clone()]);
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        let watcher = pressure_watcher(&w, false); // stop_samples = 5
        let mut log: Vec<u8> = Vec::new();
        let mut waiter = FakeWaiter::new();
        let pids_file = dir.join("pids.events");
        waiter.push(vec![Event {
            path: pids_file,
            modify: true,
            ignored: false,
            create: false,
            moved_to: false,
            delete: false,
            close_write: false,
            pressure: false,
        }]);
        let mut eng = Engine::new(&watcher, &units, &mut log);
        eng.run_loop_inner(&mut waiter, Some(2)).expect("loop");
        let kills = units.kill_calls();
        assert!(
            kills
                .iter()
                .any(|(u, s)| u == &r.unit && *s == Signal::Term),
            "{kills:?}"
        );
        let events = requeue::read_stop_events(&w.state.join("stops.jsonl"));
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].why.as_str(), "pids_ceiling");
        assert_eq!(events[0].pids_current, Some(999));
        assert!(
            events[0].requeued && !events[0].restart_blocked,
            "{events:?}"
        );
        let marks = requeue::peek_requeue(&w.state);
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].work_id, "step-fork");
        assert_eq!(marks[0].status.as_str(), "requeued");
    }

    #[test]
    fn dry_run_pressure_stop_writes_no_records() {
        let w = World::new("dry-pressure");
        meminfo(&w, 512 * 1024);
        let gib = 1024u64 * 1024;
        let (cg, ino, dir) = w.make_scope(&"f".repeat(32), 4 * gib * 1024);
        std::fs::write(dir.join("pids.events"), "max 3\n").expect("w");
        let mut r = w.armed(
            &"f".repeat(32),
            "builder",
            2 * gib,
            3 * gib,
            &cg,
            ino,
            "inv",
        );
        r.tasks_max = 2500;
        r.work_id = Some("step-dry".to_string());
        w.save(vec![r.clone()]);
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        let watcher = pressure_watcher(&w, true);
        let mut log: Vec<u8> = Vec::new();
        let mut waiter = FakeWaiter::new();
        waiter.push(vec![Event::pressure(w.proc_root.join("pressure/memory"))]);
        let mut eng = Engine::new(&watcher, &units, &mut log);
        eng.run_loop_inner(&mut waiter, Some(2)).expect("loop");
        assert!(units.kill_calls().is_empty(), "{:?}", units.kill_calls());
        assert!(
            !w.state.join("stops.jsonl").exists(),
            "dry-run writes no stops.jsonl"
        );
        assert!(
            !w.state.join("requeue.json").exists(),
            "dry-run writes no requeue.json"
        );
        assert!(
            String::from_utf8_lossy(&log).contains("would stop"),
            "{}",
            String::from_utf8_lossy(&log)
        );
    }

    /// A `Units` that deletes the scope's cgroup metrics on TERM, like a
    /// `--collect` scope vanishing after the signal.
    struct VanishingUnits {
        inner: FakeUnits,
        dir: PathBuf,
    }
    impl crate::admit::units::Units for VanishingUnits {
        fn show(&self, unit: &str) -> Result<UnitFacts, String> {
            self.inner.show(unit)
        }
        fn kill(&self, unit: &str, signal: Signal) -> Result<(), String> {
            let out = self.inner.kill(unit, signal);
            if signal == Signal::Term {
                let _ = std::fs::remove_dir_all(&self.dir);
            }
            out
        }
    }

    #[test]
    fn stop_snapshots_metrics_before_term_with_tasks_max_fallback() {
        let w = World::new("snapshot-before-term");
        let gib = 1024u64 * 1024;
        let (cg, ino, dir) = w.make_scope(&"g".repeat(32), 4 * gib * 1024);
        std::fs::write(dir.join("pids.events"), "max 1\n").expect("w");
        std::fs::write(dir.join("pids.current"), "999\n").expect("w");
        std::fs::write(dir.join("pids.max"), "2500\n").expect("w");
        std::fs::write(dir.join("memory.current"), format!("{}\n", 4 * gib * 1024)).expect("w");
        let mut r = w.armed(
            &"g".repeat(32),
            "builder",
            2 * gib,
            3 * gib,
            &cg,
            ino,
            "inv",
        );
        r.tasks_max = 2500;
        r.work_id = Some("step-snap".to_string());
        w.save(vec![r.clone()]);
        let mut inner = FakeUnits::new();
        inner.set(&r.unit, w.facts_for(&r));
        let units = VanishingUnits {
            inner,
            dir: dir.clone(),
        };
        let watcher = pressure_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let mut waiter = FakeWaiter::new();
        waiter.push(vec![Event {
            path: dir.join("pids.events"),
            modify: true,
            ignored: false,
            create: false,
            moved_to: false,
            delete: false,
            close_write: false,
            pressure: false,
        }]);
        let mut eng = Engine::new(&watcher, &units, &mut log);
        eng.run_loop_inner(&mut waiter, Some(2)).expect("loop");
        let events = requeue::read_stop_events(&w.state.join("stops.jsonl"));
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].pids_current, Some(999), "{events:?}");
        assert_eq!(events[0].pids_max, 2500, "{events:?}");
        assert!(
            events[0].memory_current_kib.is_some_and(|v| v > 0),
            "{events:?}"
        );
        assert!(
            events[0].memory_peak_kib.is_some_and(|v| v > 0),
            "{events:?}"
        );
    }

    #[test]
    fn pids_max_falls_back_to_tasks_max_when_unreadable() {
        let w = World::new("pids-max-fallback");
        let gib = 1024u64 * 1024;
        let (cg, ino, dir) = w.make_scope(&"h".repeat(32), 4 * gib * 1024);
        std::fs::write(dir.join("pids.events"), "max 1\n").expect("w");
        std::fs::write(dir.join("pids.current"), "999\n").expect("w");
        // No pids.max file at all.
        let mut r = w.armed(
            &"h".repeat(32),
            "builder",
            2 * gib,
            3 * gib,
            &cg,
            ino,
            "inv",
        );
        r.tasks_max = 2500;
        r.work_id = Some("step-fallback".to_string());
        w.save(vec![r.clone()]);
        let units = VanishingUnits {
            inner: {
                let mut u = FakeUnits::new();
                u.set(&r.unit, w.facts_for(&r));
                u
            },
            dir: dir.clone(),
        };
        let watcher = pressure_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let mut waiter = FakeWaiter::new();
        waiter.push(vec![Event {
            path: dir.join("pids.events"),
            modify: true,
            ignored: false,
            create: false,
            moved_to: false,
            delete: false,
            close_write: false,
            pressure: false,
        }]);
        let mut eng = Engine::new(&watcher, &units, &mut log);
        eng.run_loop_inner(&mut waiter, Some(2)).expect("loop");
        let events = requeue::read_stop_events(&w.state.join("stops.jsonl"));
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].pids_max, 2500, "{events:?}");
    }

    #[test]
    fn run_once_stops_pids_ceiling_hits() {
        let w = World::new("run-once-pids");
        let gib = 1024u64 * 1024;
        let (cg, ino, dir) = w.make_scope(&"i".repeat(32), gib * 1024);
        std::fs::write(dir.join("pids.events"), "max 1\n").expect("w");
        std::fs::write(dir.join("pids.current"), "999\n").expect("w");
        let mut r = w.armed(
            &"i".repeat(32),
            "builder",
            2 * gib,
            3 * gib,
            &cg,
            ino,
            "inv",
        );
        r.tasks_max = 2500;
        r.work_id = Some("step-once".to_string());
        w.save(vec![r.clone()]);
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        let mut watcher = pressure_watcher(&w, false);
        // A nonzero grace distinct from the default (10s): the `--once` KILL
        // path must wait exactly this long through the waiter, once.
        watcher.settings.grace_s = 7;
        let mut log: Vec<u8> = Vec::new();
        let mut waiter = FakeWaiter::new();
        let mut eng = Engine::new(&watcher, &units, &mut log);
        eng.run_once(&mut waiter, true);
        let kills = units.kill_calls();
        assert!(
            kills
                .iter()
                .any(|(u, s)| u == &r.unit && *s == Signal::Term),
            "TERM expected: {kills:?}"
        );
        // The sweep only TERMs and parks the scope in `pending_kills`; `--once`
        // must wait the grace and then KILL survivors (review defect: `run_once`
        // dropped the SIGKILL when no over-reservation stop followed).
        assert!(
            kills
                .iter()
                .any(|(u, s)| u == &r.unit && *s == Signal::Kill),
            "KILL expected after the grace wait: {kills:?}"
        );
        let grace_waits: Vec<_> = waiter
            .wait_calls
            .iter()
            .filter(|d| d.is_some_and(|dt| dt == Duration::from_secs(7)))
            .collect();
        assert_eq!(
            grace_waits.len(),
            1,
            "exactly one grace wait expected: {:?}",
            waiter.wait_calls
        );
        // The ceiling stop, not an over-reservation one: the scope is well
        // under its stop threshold (1 GiB committed vs 2 GiB stop_kib).
        let events = requeue::read_stop_events(&w.state.join("stops.jsonl"));
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].why, StopReason::PidsCeiling, "{events:?}");
    }

    #[test]
    fn startup_sweep_stops_pids_ceiling_before_watch_arming() {
        let w = World::new("startup-pids");
        let gib = 1024u64 * 1024;
        let (cg, ino, dir) = w.make_scope(&"j".repeat(32), gib * 1024);
        std::fs::write(dir.join("pids.events"), "max 1\n").expect("w");
        std::fs::write(dir.join("pids.current"), "999\n").expect("w");
        let mut r = w.armed(
            &"j".repeat(32),
            "builder",
            2 * gib,
            3 * gib,
            &cg,
            ino,
            "inv",
        );
        r.tasks_max = 2500;
        r.work_id = Some("step-startup".to_string());
        w.save(vec![r.clone()]);
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        let watcher = pressure_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let mut waiter = FakeWaiter::new();
        // No events: startup must catch the ceiling hit already present.
        let mut eng = Engine::new(&watcher, &units, &mut log);
        eng.run_loop_inner(&mut waiter, Some(1)).expect("loop");
        assert!(
            units
                .kill_calls()
                .iter()
                .any(|(u, s)| u == &r.unit && *s == Signal::Term),
            "{:?}",
            units.kill_calls()
        );
    }

    /// A waiter that materializes a pids-ceiling hit on its FIRST `wait`, i.e.
    /// after `setup_loop`, the startup sweep, watch sync and the startup
    /// evaluation have all run. Deferred-write tests use it so the hit can only
    /// be caught by the wake under test, never by the startup sweep.
    struct CeilingOnFirstWait {
        inner: FakeWaiter,
        cg_dir: PathBuf,
        wrote: bool,
    }

    impl CeilingOnFirstWait {
        fn new(cg_dir: PathBuf) -> CeilingOnFirstWait {
            CeilingOnFirstWait {
                inner: FakeWaiter::new(),
                cg_dir,
                wrote: false,
            }
        }
    }

    impl Waiter for CeilingOnFirstWait {
        fn add_watch(&mut self, path: &Path) -> Option<i32> {
            self.inner.add_watch(path)
        }
        fn remove_watch(&mut self, wd: i32) {
            self.inner.remove_watch(wd)
        }
        fn watch_pressure(
            &mut self,
            path: &Path,
            stall_us: u64,
            window_us: u64,
        ) -> Result<(), String> {
            self.inner.watch_pressure(path, stall_us, window_us)
        }
        fn wait(&mut self, deadline: Option<Duration>) -> Result<Vec<Event>, String> {
            if !self.wrote {
                self.wrote = true;
                std::fs::write(self.cg_dir.join("pids.events"), "max 1\n").expect("w");
                std::fs::write(self.cg_dir.join("pids.current"), "999\n").expect("w");
            }
            self.inner.wait(deadline)
        }
    }

    #[test]
    fn state_changed_sweep_stops_new_pids_ceiling_hit() {
        let w = World::new("state-changed-pids");
        let gib = 1024u64 * 1024;
        let (cg, ino, dir) = w.make_scope(&"k".repeat(32), gib * 1024);
        let mut r = w.armed(
            &"k".repeat(32),
            "builder",
            2 * gib,
            3 * gib,
            &cg,
            ino,
            "inv",
        );
        r.tasks_max = 2500;
        r.work_id = Some("step-state".to_string());
        w.save(vec![r.clone()]);
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        let watcher = pressure_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        // The ceiling hit materializes on the first `wait`, after the startup
        // sweep: only the state_changed branch's own sweep can stop it.
        let mut waiter = CeilingOnFirstWait::new(dir.clone());
        waiter.inner.push(vec![Event {
            path: w.state.join("reservations.json"),
            modify: true,
            ignored: false,
            create: false,
            moved_to: true,
            delete: false,
            close_write: true,
            pressure: false,
        }]);
        let mut eng = Engine::new(&watcher, &units, &mut log);
        eng.run_loop_inner(&mut waiter, Some(1)).expect("loop");
        assert!(
            units
                .kill_calls()
                .iter()
                .any(|(u, s)| u == &r.unit && *s == Signal::Term),
            "{:?}",
            units.kill_calls()
        );
    }

    #[test]
    fn ceiling_and_memory_wake_stops_once_not_twice() {
        let w = World::new("double-stop");
        let gib = 1024u64 * 1024;
        // Over memory threshold AND over pids ceiling: one wake with both
        // event files must stop once (requeued, not blocked). The ceiling hit
        // materializes on the first `wait` (after the startup sweep), so the
        // stop is attributable to the wake under test.
        let (cg, ino, dir) = w.make_scope(&"l".repeat(32), 8 * gib * 1024);
        let mut r = w.armed(
            &"l".repeat(32),
            "builder",
            2 * gib,
            3 * gib,
            &cg,
            ino,
            "inv",
        );
        r.tasks_max = 2500;
        r.work_id = Some("step-double".to_string());
        w.save(vec![r.clone()]);
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        // stop_samples = 1 so evaluate_one hits on the first sample.
        let mut watcher = pressure_watcher(&w, false);
        watcher.settings.stop_samples = 1;
        let mut log: Vec<u8> = Vec::new();
        let mut waiter = CeilingOnFirstWait::new(dir.clone());
        waiter.inner.push(vec![
            Event {
                path: dir.join("pids.events"),
                modify: true,
                ignored: false,
                create: false,
                moved_to: false,
                delete: false,
                close_write: false,
                pressure: false,
            },
            Event {
                path: dir.join("memory.events"),
                modify: true,
                ignored: false,
                create: false,
                moved_to: false,
                delete: false,
                close_write: false,
                pressure: false,
            },
        ]);
        let mut eng = Engine::new(&watcher, &units, &mut log);
        eng.run_loop_inner(&mut waiter, Some(1)).expect("loop");
        let events = requeue::read_stop_events(&w.state.join("stops.jsonl"));
        assert_eq!(events.len(), 1, "{events:?}");
        assert!(
            events[0].requeued && !events[0].restart_blocked,
            "{events:?}"
        );
        let terms = units
            .kill_calls()
            .iter()
            .filter(|(_, s)| *s == Signal::Term)
            .count();
        assert_eq!(terms, 1, "{:?}", units.kill_calls());
    }

    /// A waiter that fails `add_watch` only for `memory.events`.
    struct MemoryEventsFailWaiter {
        inner: FakeWaiter,
    }
    impl Waiter for MemoryEventsFailWaiter {
        fn add_watch(&mut self, path: &Path) -> Option<i32> {
            if path.ends_with("memory.events") {
                return None;
            }
            self.inner.add_watch(path)
        }
        fn remove_watch(&mut self, wd: i32) {
            self.inner.remove_watch(wd)
        }
        fn wait(&mut self, deadline: Option<Duration>) -> Result<Vec<Event>, String> {
            self.inner.wait(deadline)
        }
    }

    #[test]
    fn sync_watches_removes_pids_watch_when_memory_watch_fails() {
        let w = World::new("sync-leak");
        let gib = 1024u64 * 1024;
        let (cg, ino, _dir) = w.make_scope(&"m".repeat(32), gib * 1024);
        let r = w.armed(
            &"m".repeat(32),
            "builder",
            2 * gib,
            3 * gib,
            &cg,
            ino,
            "inv",
        );
        w.save(vec![r.clone()]);
        let units = FakeUnits::new();
        let watcher = w.watcher(false);
        let mut log: Vec<u8> = Vec::new();
        let mut eng = Engine::new(&watcher, &units, &mut log);
        let mut waiter = MemoryEventsFailWaiter {
            inner: FakeWaiter::new(),
        };
        eng.sync_watches(&mut waiter, std::slice::from_ref(&r));
        assert!(
            waiter.inner.watches.is_empty(),
            "pids watch leaked: {:?}",
            waiter.inner.watched_paths()
        );
    }
}
