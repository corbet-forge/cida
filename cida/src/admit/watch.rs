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
use crate::admit::probe::{Probe, RollingProbe, Snapshot};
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
    /// for `cida guard` and `cida admit watch` unless `--no-psi` or `--once` is set.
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

/// One raw counter reading for the sustained-active-swap history: when it was taken
/// and the `pswpin` / `workingset_refault_anon` counters from that wake's snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwapSample {
    pub at: Instant,
    pub pswpin: Option<u64>,
    pub refault_anon: Option<u64>,
}

/// How far back the engine keeps counter samples: the last ~5 minutes.
const SWAP_HISTORY_KEEP_S: u64 = 300;

/// While a scope is paused, the bounded interval between resume re-checks when
/// no other wake arrives first.
const RESUME_RECHECK_S: u64 = 30;

/// The lookback baseline's young edge: the baseline sample must be at least
/// this old, so the measured span always covers a real lookback (the stopgap's
/// 60–180 s lookback shape) and never a just-taken reading.
const SWAP_LOOKBACK_YOUNG_EDGE_S: u64 = 10;

/// The swap-in rate from raw `pswpin` counters, measured from the lookback
/// baseline — the oldest sample in `[now-window_s, now-10s]` — to now (the
/// newest history sample, `history.last()`), and whether anon refaults
/// advanced over the same span. Ending at now (not at the newest in-band
/// sample) keeps the span honest: a brief burst long ago followed by idle
/// swap dilutes to its true average instead of posing as a sustained rate
/// over a tiny elapsed span, and two wakes `window_s` apart still span the
/// full window. `None` when there is no baseline at least 10 s old within
/// the window, no newest reading pair (a cold start or a counter reset), or
/// the span is not positive.
fn swap_lookback_rates(history: &[SwapSample], now: Instant, window_s: u64) -> Option<(f64, bool)> {
    let window = Duration::from_secs(window_s.max(1));
    let young_edge = Duration::from_secs(SWAP_LOOKBACK_YOUNG_EDGE_S);
    let baseline = history
        .iter()
        .filter(|s| {
            let age = now.checked_duration_since(s.at).unwrap_or(Duration::MAX);
            age >= young_edge && age <= window
        })
        .min_by_key(|s| s.at)?;
    // Now is the newest sample the engine appended (see `swap_sustained_rate`).
    let newest = history.last()?;
    let elapsed = newest.at.checked_duration_since(baseline.at)?;
    let secs = elapsed.as_secs_f64();
    if secs <= 0.0 {
        return None;
    }
    let (Some(a), Some(b)) = (baseline.pswpin, newest.pswpin) else {
        return None;
    };
    if b < a {
        return None; // counter reset: no rate over this span
    }
    let rate = (b - a) as f64 / secs;
    let anon_advanced = match (baseline.refault_anon, newest.refault_anon) {
        (Some(x), Some(y)) => y > x,
        _ => false,
    };
    Some((rate, anon_advanced))
}

/// Whether swap is sustained-active at `snapshot_now` given the engine history:
/// the `pswpin` rate from the `[now-window, now-10s]` lookback baseline to now
/// at or above `guard_swapin_gate_per_s`, confirmed by PSI `full` avg10 at or
/// above `pressure_full_gate` at this wake or by anon refaults advancing over
/// the same span. A
/// too-young history (no baseline at least 10 s old within the window) is
/// false: the guard does nothing on a cold start.
pub fn swap_actively_sustained(
    snapshot_now: &Snapshot,
    history: &[SwapSample],
    settings: &Settings,
) -> bool {
    swap_sustained_rate(snapshot_now, history, settings).is_some()
}

/// [`swap_actively_sustained`] with the measured lookback rate, for the pause record.
pub fn swap_sustained_rate(
    snapshot_now: &Snapshot,
    history: &[SwapSample],
    settings: &Settings,
) -> Option<f64> {
    let now = history.last().map(|s| s.at).unwrap_or_else(Instant::now);
    // The current wake's own reading is the span's end in production (the
    // engine appends it); the baseline is the oldest sample at least 10 s old
    // within the window, so the rate always measures baseline-to-now.
    let (rate, anon_advanced) = swap_lookback_rates(history, now, settings.guard_swapin_window_s)?;
    if rate < settings.guard_swapin_gate_per_s {
        return None;
    }
    if snapshot_now.psi_full_avg10 >= settings.pressure_full_gate || anon_advanced {
        Some(rate)
    } else {
        None
    }
}

/// The scope a pause should wait: the youngest verified pause candidate. Pure
/// selection over reservations (the caller verifies identity): armed, not
/// already paused by this guard, not in `pending_kills`, regardless of
/// `stop_kib` and regardless of class. Youngest by `armed_at` (fallback
/// `granted_at`); tie-break smallest id. Older workers are deliberately left
/// alone — they are the ones about to finish.
/// Identity verification itself is the caller's job: [`Engine`] verifies each
/// structural candidate youngest-first and pauses the first that passes
/// (see `pause_youngest_verified`), so an unverifiable youngest scope never
/// masks an older verified one.
pub fn select_pause_candidate<'a>(
    table: &'a [Reservation],
    paused_ids: &std::collections::HashSet<String>,
    pending_kill_ids: &std::collections::HashSet<String>,
) -> Option<&'a Reservation> {
    table
        .iter()
        .filter(|r| {
            r.state == ResState::Armed
                && !paused_ids.contains(&r.id)
                && !pending_kill_ids.contains(&r.id)
        })
        .max_by(|a, b| {
            let age_a = a.armed_at.unwrap_or(a.granted_at);
            let age_b = b.armed_at.unwrap_or(b.granted_at);
            age_a
                .cmp(&age_b)
                .then_with(|| a.granted_at.cmp(&b.granted_at))
                .then_with(|| b.id.cmp(&a.id))
        })
}

/// What the guard recorded when it paused a scope, kept until it resumes (or the
/// scope vanishes). A pause is not a stop: the reservation stays armed and no
/// requeue mark is written.
#[derive(Debug, Clone)]
pub struct PausedInfo {
    pub unit: String,
    pub ts: Instant,
    pub work_id: Option<String>,
    pub class: String,
    pub repo: Option<String>,
    pub committed_kib: u64,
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

/// Why nothing may be sent for a reservation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unverified {
    /// `systemctl` gave no answer: nothing is known, and it is asked again.
    Unknown(String),
    /// The scope is not the recorded one.
    Differs(String),
}

impl std::fmt::Display for Unverified {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unverified::Unknown(why) | Unverified::Differs(why) => f.write_str(why),
        }
    }
}

/// The identity check at the moment of every signal. `Ok(())` only when every recorded fact
/// still matches the live unit and the watcher's own situation; otherwise nothing may be sent
/// for this reservation.
pub fn verify_identity(
    res: &Reservation,
    units: &dyn Units,
    cgroup_root: &Path,
    current_boot: &str,
    watcher_uid: u32,
    own_cgroup: &str,
) -> Result<(), Unverified> {
    use Unverified::Differs;
    if res.state != ResState::Armed {
        return Err(Differs("reservation is not armed".to_string()));
    }
    if res.boot_id != current_boot {
        return Err(Differs("boot id differs".to_string()));
    }
    if res.unit != reservations::unit_for(&res.id) {
        return Err(Differs(
            "unit is not cida-admit-<id>.scope for its own id".to_string(),
        ));
    }
    let Some(recorded_invocation) = res.invocation_id.as_deref() else {
        return Err(Differs("no invocation id recorded".to_string()));
    };
    let Some(recorded_cgroup) = res.cgroup.as_deref() else {
        return Err(Differs("no cgroup recorded".to_string()));
    };
    let Some(recorded_inode) = res.cgroup_inode else {
        return Err(Differs("no cgroup inode recorded".to_string()));
    };
    let facts = units.show(&res.unit).map_err(Unverified::Unknown)?;
    if facts.invocation_id != recorded_invocation {
        return Err(Differs("invocation id differs".to_string()));
    }
    let last = facts
        .control_group
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_string();
    if last != res.unit || facts.control_group != recorded_cgroup {
        return Err(Differs("control group differs".to_string()));
    }
    if facts.description != reservations::expected_description(&res.id, &res.class) {
        return Err(Differs("description differs".to_string()));
    }
    if facts.active_state != "active" {
        return Err(Differs(format!("active state is '{}'", facts.active_state)));
    }
    let dir = reservations::cgroup_dir(cgroup_root, recorded_cgroup);
    let inode = std::fs::metadata(&dir)
        .map(|m| m.ino())
        .map_err(|_| Differs("cgroup directory differs (gone)".to_string()))?;
    if inode != recorded_inode {
        return Err(Differs("cgroup inode differs".to_string()));
    }
    if res.owner_uid != watcher_uid {
        return Err(Differs("owner uid differs".to_string()));
    }
    if inside(own_cgroup, recorded_cgroup) {
        return Err(Differs(
            "the watcher is inside the target scope".to_string(),
        ));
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
    /// How often the KILL of a reservation could not be verified.
    kill_retries: HashMap<String, u32>,
    /// Per reservation id, the watch descriptors of its `memory.events` and
    /// `pids.events` files (either may be absent when that watch failed).
    watch_wd: HashMap<String, (Option<i32>, Option<i32>)>,
    /// Reservations whose `memory.events` watch failed (already logged + evaluated once).
    watch_failed: std::collections::HashSet<String>,
    /// The rolling (never sleeping) probe for the guard's swap readings: kept
    /// across wakes so the instantaneous rates have a previous counter to
    /// measure against, and so every wake's raw counters land in `history`.
    rolling: RollingProbe,
    /// Raw `pswpin` / anon-refault counter readings with timestamps, pruned to
    /// the last ~5 minutes on each wake, for [`swap_actively_sustained`].
    history: Vec<SwapSample>,
    /// Scopes this guard has paused (SIGSTOP) for sustained active swap, by id.
    paused: HashMap<String, PausedInfo>,
    /// When the last pause action was attempted (the cooldown clock).
    last_pause_at: Option<Instant>,
    /// The clock seam for tests: `paused` timestamps and the pause cooldown read
    /// `now()`; production is [`Instant::now`].
    now_fn: Box<dyn Fn() -> Instant + Send + Sync>,
}

impl<'a> Engine<'a> {
    pub fn new(watcher: &'a Watcher, units: &'a dyn Units, log: &'a mut dyn Write) -> Self {
        Engine::with_clock(
            watcher,
            units,
            log,
            Box::new(Instant::now),
            RollingProbe::new(watcher.proc_root.clone(), watcher.cgroup_root.clone()),
        )
    }

    /// An engine with an injected clock and rolling probe (tests drive the
    /// sustained-swap history by hand; no sleeps, no real machine state).
    pub fn with_clock(
        watcher: &'a Watcher,
        units: &'a dyn Units,
        log: &'a mut dyn Write,
        now_fn: Box<dyn Fn() -> Instant + Send + Sync>,
        rolling: RollingProbe,
    ) -> Self {
        let mut engine = Engine {
            watcher,
            units,
            log,
            over: HashMap::new(),
            confirm_at: HashMap::new(),
            pending_kills: Vec::new(),
            kill_retries: HashMap::new(),
            watch_wd: HashMap::new(),
            watch_failed: std::collections::HashSet::new(),
            rolling,
            history: Vec::new(),
            paused: HashMap::new(),
            last_pause_at: None,
            now_fn,
        };
        engine.recover_paused();
        engine
    }

    /// Rebuild the in-memory paused set from the stops events file, so a pause
    /// made by a previous guard process (which the restarted systemd unit
    /// replaced) survives the restart: the existing resume path then resumes
    /// the recovered scope when swap is quiet, exactly as if no restart had
    /// happened, instead of leaving it SIGSTOPped forever.
    ///
    /// The events are read with the status rule ([`requeue::paused_events_by_id`]):
    /// an id is paused iff its latest pause/resume-relevant event is
    /// `paused_active_swap` with no later `resumed_swap_quiet`. A missing or
    /// unreadable events file starts empty (one log line) — recovery never
    /// fails startup. An entry survives only when a live reservation with
    /// that id is armed right now, the event's unit is that reservation's
    /// unit, and the scope still verifies (the same
    /// `verify_identity` + `Units::show` checks `resume_paused` applies
    /// before signalling); a pause for a gone, pending, mismatched, or
    /// unverifiable scope is dropped silently (one log line, no event, no
    /// signal). The stored and later signalled unit is always the verified
    /// reservation's unit, never the unverified event's. Recovery itself
    /// sends no signal and writes no event — signals happen only through
    /// the existing resume/pause paths, and recovered entries are excluded
    /// from re-pause exactly like live ones.
    pub fn recover_paused(&mut self) {
        let events_path =
            requeue::stops_events_path(&self.watcher.settings, &self.watcher.state_dir);
        // A missing file starts empty with one log line; an existing but
        // unreadable file (permissions, a directory in its place) also
        // starts empty but logs its error — recovery never fails startup.
        if !events_path.exists() {
            self.log_line(&format!(
                "cida-guard: no stops events file at {} to recover pauses from; starting with none paused",
                events_path.display()
            ));
            return;
        }
        let events = match requeue::read_stop_events_result(&events_path) {
            Ok(events) => events,
            Err(e) => {
                self.log_line(&format!(
                    "cida-guard: cannot read stops events file at {} to recover pauses from ({e}); starting with none paused",
                    events_path.display()
                ));
                return;
            }
        };
        let paused_events = requeue::paused_events_by_id(&events);
        if paused_events.is_empty() {
            return;
        }
        let table = self.load();
        // Deterministic order: recovered and dropped lines read in file
        // order, not hash order.
        let mut ids: Vec<&String> = paused_events.keys().collect();
        ids.sort_by_key(|id| {
            events
                .iter()
                .rposition(|e| &e.id == *id && e.why == StopReason::PausedActiveSwap)
                .unwrap_or(usize::MAX)
        });
        for id in ids {
            let ev = &paused_events[id];
            let res = table.iter().find(|r| &r.id == id);
            // The event's unit must be the reservation's unit: recovery
            // verifies (and later signals) the reservation's unit, so a
            // mismatched event unit is never trusted or stored.
            let survives = match res {
                // An unanswered question drops nothing: a dropped pause stays stopped for ever.
                Some(res) => {
                    ev.unit == res.unit
                        && res.state == ResState::Armed
                        && !matches!(self.verify(res), Err(Unverified::Differs(_)))
                }
                None => false,
            };
            if !survives {
                self.log_line(&format!(
                    "cida-guard: dropped recovered pause of {} ({}) from before restart; scope gone, not armed, unit mismatch, or no longer verifiable",
                    ev.unit, ev.class
                ));
                continue;
            }
            let res = res.expect("verified survivor");
            let info = PausedInfo {
                unit: res.unit.clone(),
                ts: self.now(),
                work_id: ev.work_id.clone(),
                class: ev.class.clone(),
                repo: ev.repo.clone(),
                committed_kib: ev.memory_kib,
            };
            self.paused.insert(ev.id.clone(), info);
            self.log_line(&format!(
                "cida-guard: recovered pause of {} ({}) from before restart",
                res.unit, ev.class
            ));
        }
    }

    fn now(&self) -> Instant {
        (self.now_fn)()
    }

    fn watcher_uid(&self) -> u32 {
        reservations::self_uid(&self.watcher.proc_root)
    }

    fn own_cgroup(&self) -> String {
        reservations::own_cgroup(&self.watcher.proc_root)
    }

    /// Whether the reservation's cgroup is there: its absence is certain, no question needed.
    fn scope_exists(&self, res: &Reservation) -> bool {
        res.cgroup.as_deref().is_some_and(|cgroup| {
            reservations::cgroup_dir(&self.watcher.cgroup_root, cgroup).exists()
        })
    }

    fn verify(&self, res: &Reservation) -> Result<(), Unverified> {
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
        if !self.watcher.settings.stop_over_reservation
            || res.stop_kib == 0
            || res.state != ResState::Armed
        {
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
                match why {
                    // Nothing is known: the samples counted so far stand, and it is asked again.
                    Unverified::Unknown(_) => {
                        self.confirm_at.insert(
                            res.id.clone(),
                            Instant::now()
                                + Duration::from_millis(self.watcher.settings.confirm_interval_ms),
                        );
                    }
                    Unverified::Differs(_) => {
                        self.over.insert(res.id.clone(), 0);
                        self.confirm_at.remove(&res.id);
                    }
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
                Err(why) => {
                    self.log_line(&format!("cida-admit: not stopping {}: {why}", res.id));
                    if matches!(why, Unverified::Differs(_)) {
                        self.forget(&res.id);
                    }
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
                    self.kill_retries.remove(&p.res.id);
                    if let Err(e) = self.units.kill(&p.res.unit, Signal::Kill) {
                        let _ = writeln!(self.log, "cida admit: KILL for {} failed: {e}", p.res.id);
                    }
                }
                // Told to end and perhaps still there: asked again, after a growing wait.
                Err(Unverified::Unknown(why)) if self.scope_exists(&p.res) => {
                    let tries = self.kill_retries.entry(p.res.id.clone()).or_insert(0);
                    *tries += 1;
                    let wait = Duration::from_secs(1 << (*tries).min(6));
                    self.log_line(&format!("cida-admit: not stopping {} yet: {why}", p.res.id));
                    self.pending_kills.push(PendingKill {
                        deadline: Instant::now() + wait,
                        ..p
                    });
                }
                Err(why) => {
                    self.kill_retries.remove(&p.res.id);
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
        if !self.watcher.settings.stop_over_reservation {
            return;
        }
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

    /// Take a fresh (never sleeping) snapshot from the engine's rolling probe,
    /// append its raw counters to the history (pruned to the last ~5 minutes),
    /// and return it. `Err` only when the base reading is unreadable; the pause
    /// and resume legs then simply do nothing this wake.
    fn fresh_snapshot(&mut self) -> Result<Snapshot, String> {
        let snap = self.rolling.snapshot(Duration::ZERO)?;
        let now = self.now();
        // Raw counters for the lookback: re-read `vmstat` directly, because the
        // snapshot carries only rates (and a reset makes those `None`). When the
        // file is unreadable the sample simply has no counters.
        let vmstat = std::fs::read_to_string(self.watcher.proc_root.join("vmstat")).ok();
        let sample = SwapSample {
            at: now,
            pswpin: vmstat
                .as_deref()
                .and_then(crate::admit::probe::parse_vmstat_pswpin),
            refault_anon: vmstat
                .as_deref()
                .and_then(crate::admit::probe::parse_vmstat_refault_anon),
        };
        self.history.push(sample);
        let keep = Duration::from_secs(SWAP_HISTORY_KEEP_S)
            + Duration::from_secs(self.watcher.settings.guard_swapin_window_s);
        self.history.retain(|s| {
            now.checked_duration_since(s.at)
                .is_some_and(|age| age <= keep)
        });
        Ok(snap)
    }

    /// Whether swap goes quiet at this snapshot for resume purposes: swap-in
    /// below the resume bound (or first becoming `None` after a counter reset,
    /// treated as quiet only together with the full check) and PSI `full` avg10
    /// below `pressure_full_gate` (the one PSI-full gate admission, the pause
    /// leg and `cida status` all read).
    fn swap_is_quiet(&self, snap: &Snapshot) -> bool {
        if snap.psi_full_avg10 >= self.watcher.settings.pressure_full_gate {
            return false;
        }
        match snap.swapin_per_s {
            Some(rate) => rate < self.watcher.settings.guard_resume_swapin_per_s,
            None => true,
        }
    }

    /// Resume every paused scope that the current snapshot allows (swap quiet),
    /// and silently drop paused entries whose scope has vanished (reservation
    /// gone, or its unit no longer shows). A vanished scope is never signalled.
    /// Runs on every wake, before any new pause is considered.
    fn resume_paused(&mut self, table: &[Reservation], snap: &Snapshot) {
        if self.paused.is_empty() {
            return;
        }
        let ids: Vec<String> = self.paused.keys().cloned().collect();
        for id in ids {
            let Some(info) = self.paused.get(&id).cloned() else {
                continue;
            };
            let Some(res) = table.iter().find(|r| r.id == id) else {
                // Reservation removed: the scope is gone. Drop silently (one log line).
                self.paused.remove(&id);
                self.log_line(&format!(
                    "cida-guard: paused scope {} is gone; dropping it without a signal",
                    info.unit
                ));
                continue;
            };
            // The stored unit must be the reservation's own unit. A drifted
            // entry (unit no longer matches the reservation this id now
            // resolves to) is dropped without a signal: `verify` below
            // checks `res.unit`, so signalling `info.unit` unchecked would
            // SIGCONT an unverified scope.
            if info.unit != res.unit {
                self.paused.remove(&id);
                self.log_line(&format!(
                    "cida-guard: paused scope {} no longer matches reservation {}; dropping it without a signal",
                    info.unit, res.unit
                ));
                continue;
            }
            if res.state != ResState::Armed || !self.scope_exists(res) {
                self.paused.remove(&id);
                self.log_line(&format!(
                    "cida-guard: paused scope {} is gone; dropping it without a signal",
                    res.unit
                ));
                continue;
            }
            if !self.swap_is_quiet(snap) {
                continue;
            }
            // Same identity gate as every signal: a paused scope (including
            // one recovered from before a restart) is continued only while
            // it still verifies as the factory scope it was paused as. A
            // scope that no longer verifies is dropped without a signal —
            // identity drift (a reused unit, a moved cgroup) must never be
            // SIGCONTed on faith.
            match self.verify(res) {
                Ok(()) => {}
                Err(Unverified::Unknown(why)) => {
                    self.log_line(&format!(
                        "cida-guard: paused scope {} cannot be verified yet ({why}); it stays paused and is asked about again",
                        res.unit
                    ));
                    continue;
                }
                Err(Unverified::Differs(why)) => {
                    self.paused.remove(&id);
                    self.log_line(&format!(
                        "cida-guard: paused scope {} no longer verifies ({why}); dropping it without a signal",
                        res.unit
                    ));
                    continue;
                }
            }
            if self.watcher.dry_run {
                self.log_line(&format!(
                    "cida-guard: would resume {} (swap quiet)",
                    res.unit
                ));
                continue;
            }
            match self.units.kill(&res.unit, Signal::Cont) {
                Ok(()) => {
                    self.paused.remove(&id);
                    let line = format!("cida-guard: resumed {} (swap quiet)", res.unit);
                    self.log_line(&line);
                    let mut event = requeue::new_event(
                        &id,
                        &res.unit,
                        &info.class,
                        info.repo.clone(),
                        info.work_id.clone(),
                        StopReason::ResumedSwapQuiet,
                        "swap went quiet; resumed".to_string(),
                        info.committed_kib,
                        res.peak_kib,
                    );
                    let cg_dir = res
                        .cgroup
                        .as_deref()
                        .map(|cg| reservations::cgroup_dir(&self.watcher.cgroup_root, cg));
                    if let Some(dir) = cg_dir.as_deref() {
                        event.pids_current = reservations::pids_current(dir);
                        event.pids_max = reservations::pids_max(dir).unwrap_or(res.tasks_max);
                    }
                    event.requeued = false;
                    event.restart_blocked = false;
                    let events_path =
                        requeue::stops_events_path(&self.watcher.settings, &self.watcher.state_dir);
                    if let Err(e) = requeue::append_stop_event(&events_path, &event) {
                        let _ = writeln!(
                            self.log,
                            "cida guard: cannot append to {}: {e}",
                            events_path.display()
                        );
                    }
                }
                Err(e) => {
                    let _ = writeln!(self.log, "cida-guard: resuming {} failed: {e}", res.unit);
                    // Keep the entry: a later wake retries the resume.
                }
            }
        }
    }

    /// Handle one PSI pressure event: sweep process ceilings first (a fork bomb
    /// under pressure goes at once, unchanged), then the sustained-active-swap
    /// leg — the normal case does nothing (quiet swap: nothing recorded, nothing
    /// signalled); only sustained active swap pauses the youngest verified
    /// factory scope (SIGSTOP, never a kill), subject to the pause cooldown.
    fn handle_pressure_event(&mut self, table: &[Reservation]) {
        self.sweep_pids_ceilings(table);
        let refreshed = self.load();
        let table: &[Reservation] = if refreshed.is_empty() && !table.is_empty() {
            table
        } else {
            &refreshed
        };
        let owned: Vec<Reservation> = table.to_vec();
        self.guard_pass(&owned);
    }

    /// One guard pass: resume what swap-quiet allows, then pause the youngest
    /// when swap is sustained-active. False predicate is the normal case:
    /// nothing recorded, nothing signalled. Shared by the pressure wake and
    /// `guard --once`.
    fn guard_pass(&mut self, table: &[Reservation]) {
        let Ok(snap) = self.fresh_snapshot() else {
            return;
        };
        // Resume first (§4): a scope this guard paused is continued as soon as
        // swap goes quiet, before any new pause is considered — never
        // SIGSTOPped and immediately SIGCONTed on the same wake. A snapshot
        // that is still active keeps paused scopes paused.
        self.resume_paused(table, &snap);
        // Sustained-active-swap predicate over the engine history (§2). False
        // is the normal case for the pause leg: no pause this wake.
        let sustained = swap_sustained_rate(&snap, &self.history, &self.watcher.settings);
        // Cooldown: at most one pause action per `guard_pause_cooldown_s`. A
        // failed pause attempt still arms the cooldown (no retry storm), but
        // an empty verified candidate set — nothing to attempt on — does not.
        let now = self.now();
        let cooldown_allows = self.last_pause_at.is_none_or(|last| {
            now.checked_duration_since(last).is_some_and(|age| {
                age >= Duration::from_secs(self.watcher.settings.guard_pause_cooldown_s)
            })
        });
        if let Some(rate) = sustained {
            if cooldown_allows {
                let _ = self.pause_youngest_verified(table, rate, &snap, now);
            }
        }
    }

    /// Pick the youngest *verified* pause candidate and pause it. Identity is
    /// verified before picking, so one stale or unverifiable youngest
    /// reservation can never mask every older verified factory scope on
    /// every wake. The pause cooldown is armed only on an actual pause
    /// attempt (a verified candidate exists), never on an empty candidate
    /// set. Returns whether a scope was paused.
    fn pause_youngest_verified(
        &mut self,
        table: &[Reservation],
        rate: f64,
        snap: &Snapshot,
        now: Instant,
    ) -> bool {
        let paused_ids: std::collections::HashSet<String> = self.paused.keys().cloned().collect();
        let pending_ids: std::collections::HashSet<String> = self
            .pending_kills
            .iter()
            .map(|p| p.res.id.clone())
            .collect();
        // Youngest-first over the structural candidates (armed, not paused/pending,
        // regardless of stop_kib or class), verifying each until one passes:
        // the pick is the youngest verified factory scope, and no unverifiable
        // scope masks an older verified one.
        let mut candidates: Vec<Reservation> = table
            .iter()
            .filter(|r| {
                r.state == ResState::Armed
                    && !paused_ids.contains(&r.id)
                    && !pending_ids.contains(&r.id)
            })
            .cloned()
            .collect();
        candidates.sort_by(|a, b| {
            let age_b = b.armed_at.unwrap_or(b.granted_at);
            let age_a = a.armed_at.unwrap_or(a.granted_at);
            age_b
                .cmp(&age_a)
                .then_with(|| b.granted_at.cmp(&a.granted_at))
                .then_with(|| a.id.cmp(&b.id))
        });
        for candidate in candidates {
            if let Err(why) = self.verify(&candidate) {
                self.log_line(&format!("cida-admit: not stopping {}: {why}", candidate.id));
                continue;
            }
            // A verified candidate exists: this is an actual pause attempt,
            // so the cooldown arms now (a failed signal still arms it).
            self.last_pause_at = Some(now);
            return self.pause_candidate(&candidate, rate, snap, now);
        }
        false
    }

    /// Pause one verified candidate (SIGSTOP + event record). Returns whether
    /// the scope was paused. Identity is re-verified immediately before the
    /// signal; a failure logs `not stopping` and pauses nothing.
    fn pause_candidate(
        &mut self,
        candidate: &Reservation,
        rate: f64,
        snap: &Snapshot,
        now: Instant,
    ) -> bool {
        if let Err(why) = self.verify(candidate) {
            self.log_line(&format!("cida-admit: not stopping {}: {why}", candidate.id));
            return false;
        }
        let cg_dir = candidate
            .cgroup
            .as_deref()
            .map(|cg| reservations::cgroup_dir(&self.watcher.cgroup_root, cg));
        let committed = cg_dir
            .as_deref()
            .and_then(reservations::committed_kib)
            .unwrap_or(0);
        if self.watcher.dry_run {
            self.log_line(&format!(
                "cida-guard: would pause {} (swap active for over {}s, {:.0} pages/s read back, PSI full {:.2} %)",
                candidate.unit,
                self.watcher.settings.guard_swapin_window_s,
                rate,
                snap.psi_full_avg10
            ));
            return false;
        }
        // Written down before the signal, and kept whatever `systemctl` says about it: a guard
        // that dies right after, or a signal that was sent and not confirmed, must never leave a
        // stopped scope nobody resumes. Resuming one that was never stopped does nothing.
        self.paused.insert(
            candidate.id.clone(),
            PausedInfo {
                unit: candidate.unit.clone(),
                ts: now,
                work_id: candidate.work_id.clone(),
                class: candidate.class.clone(),
                repo: candidate.repo.clone(),
                committed_kib: committed,
            },
        );
        let detail = format!(
            "swap active for over {}s ({:.0} pages/s read back, PSI full {:.2} %); youngest worker waits so older ones can finish",
            self.watcher.settings.guard_swapin_window_s,
            rate,
            snap.psi_full_avg10
        );
        let mut event = requeue::new_event(
            &candidate.id,
            &candidate.unit,
            &candidate.class,
            candidate.repo.clone(),
            candidate.work_id.clone(),
            StopReason::PausedActiveSwap,
            detail.clone(),
            committed,
            candidate.peak_kib,
        );
        if let Some(dir) = cg_dir.as_deref() {
            event.memory_current_kib = reservations::memory_current_kib(dir);
            event.memory_peak_kib = reservations::memory_peak_kib(dir);
            event.pids_current = reservations::pids_current(dir);
            event.pids_max = reservations::pids_max(dir).unwrap_or(candidate.tasks_max);
        }
        event.requeued = false;
        event.restart_blocked = false;
        let events_path =
            requeue::stops_events_path(&self.watcher.settings, &self.watcher.state_dir);
        if let Err(e) = requeue::append_stop_event(&events_path, &event) {
            let _ = writeln!(
                self.log,
                "cida guard: cannot append to {}: {e}",
                events_path.display()
            );
        }
        match self.units.kill(&candidate.unit, Signal::Stop) {
            Ok(()) => self.log_line(&format!("cida-guard: paused {} ({detail})", candidate.unit)),
            Err(e) => {
                let _ = writeln!(
                    self.log,
                    "cida-guard: pausing {} was not confirmed ({e}); it counts as paused and is resumed like one",
                    candidate.unit
                );
            }
        }
        true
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
        // While a scope is paused, a bounded re-check so a quieting swap resumes
        // it even without any other wake: at most the resume recheck interval.
        if !self.paused.is_empty() {
            let d = now + Duration::from_secs(RESUME_RECHECK_S);
            if best.is_none_or(|b| d < b) {
                best = Some(d);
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
        // One guard pass (resume, then pause on sustained active swap) — the
        // same evaluation a pressure wake runs. With a cold history the
        // predicate is false, so `--once` on a fresh engine pauses nothing.
        self.guard_pass(&table);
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
        // Resume what swap-quiet allows before anything else at startup, so
        // a pause recovered from before a restart (or any pause already
        // held) is continued on this first pass — the same resume-first
        // order `guard_pass` uses. Ceiling sweeps and over-reservation
        // stops below then never act on a scope that was about to resume.
        if !self.paused.is_empty() {
            let table_now = table.clone();
            if let Ok(snap) = self.fresh_snapshot() {
                self.resume_paused(&table_now, &snap);
            }
        }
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
            // A pressure-fd POLLERR/POLLNVAL arrives here as an Err: the guard
            // is deaf, so say why once and exit 1 (the unit restarts it with a
            // fresh trigger). Paused scopes are left as they are: the
            // restarted guard recovers and resumes them, and a guard dying
            // because pressure vanished must not guess a SIGCONT.
            let events: Vec<Event> = match waiter.wait(timeout) {
                Ok(events) => events,
                Err(e) if e.contains("pressure") => {
                    self.log_line(&format!(
                        "cida-guard: pressure trigger lost ({e}); exiting so the unit restarts it"
                    ));
                    return Err(format!(
                        "pressure trigger lost ({e}); exiting so the unit restarts it"
                    ));
                }
                Err(e) => return Err(e),
            };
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
                // A deadline wake also runs the resume check (and keeps the
                // swap history fed while paused).
                if !self.paused.is_empty() {
                    let table_now = table.clone();
                    if let Ok(snap) = self.fresh_snapshot() {
                        self.resume_paused(&table_now, &snap);
                    }
                }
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
                // PSI trigger: process ceilings first, then pause/resume.
                self.handle_pressure_event(&table);
                table = self.load();
                self.sync_watches(waiter, &table);
            } else if !self.paused.is_empty() {
                // A cgroup-events wake: the resume check runs on every wake.
                if let Ok(snap) = self.fresh_snapshot() {
                    let table_now = table.clone();
                    self.resume_paused(&table_now, &snap);
                }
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

    /// Settings with the swap gate/window the sustained tests use (gate 1000/s,
    /// window 60 s) so a fixture's lookback rate is the only variable.
    fn gate_settings(pressure_full_gate: f64) -> Settings {
        Settings {
            guard_swapin_gate_per_s: 1000.0,
            guard_swapin_window_s: 60,
            pressure_full_gate,
            ..Settings::default()
        }
    }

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
            crate::testsupport::gone_with_the_test(&root);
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
        fn opt_in_watcher(&self, dry: bool) -> Watcher {
            let mut w = self.watcher(dry);
            w.settings.stop_over_reservation = true;
            w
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

    fn write_swap_reading_and_snapshot(w: &World, eng: &mut Engine<'_>) -> Snapshot {
        write_swap_reading(w, 0, 0, 0.0);
        eng.fresh_snapshot().expect("snapshot")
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
            let watcher = w.opt_in_watcher(false);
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
            let watcher = w.opt_in_watcher(false);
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
        let watcher = w.opt_in_watcher(false);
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
        let watcher = w.opt_in_watcher(false);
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
        let watcher = w.opt_in_watcher(false);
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
        let watcher = w.opt_in_watcher(true);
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
        crate::test_exe::make_executable(&notify_script);
        let mut watcher = w.opt_in_watcher(false);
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
        let watcher = w.opt_in_watcher(false);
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
        let watcher = w.opt_in_watcher(false);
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
        crate::testsupport::gone_with_the_test(&root);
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
        crate::testsupport::gone_with_the_test(&root);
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
        let watcher = w.opt_in_watcher(false);
        let mut log: Vec<u8> = Vec::new();
        let mut waiter = FakeWaiter::new();
        let mut eng = two_sample_engine(&watcher, &units, &mut log);
        eng.run_once(&mut waiter, true);
        assert!(units.kill_calls().is_empty());
    }

    fn meminfo(w: &World, available_kib: u64) {
        std::fs::write(
            w.proc_root.join("meminfo"),
            format!("MemAvailable: {available_kib} kB\n"),
        )
        .expect("meminfo");
    }

    fn pressure_watcher(w: &World, dry: bool) -> Watcher {
        let mut watcher = w.watcher(dry);
        watcher.enable_psi = true;
        watcher.settings.stop_samples = 5;
        watcher
    }

    /// Write the fake `/proc` reading the guard's swap legs consume: a pressure
    /// file with the given `full` avg10 and a `vmstat` with the given counters.
    fn write_swap_reading(w: &World, pswpin: u64, refault_anon: u64, psi_full_avg10: f64) {
        std::fs::create_dir_all(w.proc_root.join("pressure")).expect("mkdir");
        std::fs::write(
            w.proc_root.join("pressure/memory"),
            format!(
                "some avg10=0.00 avg60=0.00 avg300=0.00 total=1\nfull avg10={psi_full_avg10:.2} avg60=0.00 avg300=0.00 total=0\n"
            ),
        )
        .expect("pressure");
        std::fs::write(
            w.proc_root.join("vmstat"),
            format!("pswpin {pswpin}\nworkingset_refault_anon {refault_anon}\n"),
        )
        .expect("vmstat");
    }

    /// An engine whose clock stands still unless the test advances it, with a
    /// rolling probe sharing that clock: the guard history is driven by hand.
    struct GuardClock {
        now: std::sync::Arc<std::sync::Mutex<Instant>>,
    }

    fn guard_engine<'a>(
        w: &World,
        watcher: &'a Watcher,
        units: &'a FakeUnits,
        log: &'a mut Vec<u8>,
    ) -> (Engine<'a>, GuardClock) {
        let start = Instant::now();
        let held = std::sync::Arc::new(std::sync::Mutex::new(start));
        let clock_held = held.clone();
        let probe_held = held.clone();
        let rolling = crate::admit::probe::RollingProbe::with_clock(
            w.proc_root.clone(),
            w.cg_root.clone(),
            Box::new(move || *probe_held.lock().expect("clock")),
        );
        let eng = Engine::with_clock(
            watcher,
            units,
            log,
            Box::new(move || *clock_held.lock().expect("clock")),
            rolling,
        );
        (eng, GuardClock { now: held })
    }

    impl GuardClock {
        fn advance(&self, secs: u64) {
            let mut guard = self.now.lock().expect("clock");
            *guard += Duration::from_secs(secs);
        }
    }

    fn pause_watcher(w: &World, dry: bool) -> Watcher {
        let mut watcher = pressure_watcher(w, dry);
        // Short windows/cooldown so tests advance the clock by seconds.
        watcher.settings.guard_swapin_gate_per_s = 1000.0;
        watcher.settings.guard_swapin_window_s = 60;
        watcher.settings.guard_resume_swapin_per_s = 100.0;
        watcher.settings.guard_pause_cooldown_s = 90;
        watcher
    }

    fn snap_now(psi_full_avg10: f64) -> Snapshot {
        Snapshot {
            mem_available: 1024 * 1024,
            arc_size: None,
            arc_c_min: None,
            psi_some_avg10: 0.0,
            psi_some_avg60: 0.0,
            psi_full_avg10,
            psi_full_avg60: 0.0,
            refaults_per_s: None,
            refault_anon_per_s: None,
            swapout_per_s: None,
            swapin_per_s: None,
            caller_current: None,
            caller_limit: None,
            caller_cgroup_path: None,
        }
    }

    fn samples(start: Instant, rows: &[(u64, u64, u64)]) -> Vec<SwapSample> {
        // (age_seconds_ago is NOT used; rows are (offset_s, pswpin, refault_anon))
        rows.iter()
            .map(|(off, pswpin, anon)| SwapSample {
                at: start + Duration::from_secs(*off),
                pswpin: Some(*pswpin),
                refault_anon: Some(*anon),
            })
            .collect()
    }

    #[test]
    fn sustained_predicate_false_on_young_history() {
        let w = World::new("sustained-young");
        let watcher = pause_watcher(&w, false);
        let start = Instant::now();
        // Only samples younger than the 10 s young edge: no lookback pair.
        let hist = samples(start, &[(0, 0, 0), (2, 999_999, 999_999)]);
        assert!(!swap_actively_sustained(
            &snap_now(9.0),
            &hist,
            &watcher.settings
        ));
        // Empty history is false too (cold start does nothing).
        assert!(!swap_actively_sustained(
            &snap_now(9.0),
            &[],
            &watcher.settings
        ));
        // A single sample in the band cannot span a rate.
        let single = samples(start, &[(30, 500_000, 500_000)]);
        assert!(!swap_actively_sustained(
            &snap_now(9.0),
            &single,
            &watcher.settings
        ));
    }

    #[test]
    fn sustained_predicate_rate_gate_boundaries() {
        let w = World::new("sustained-gate");
        let watcher = pause_watcher(&w, false); // gate 1000/s, window 60 s
        let start = Instant::now();
        // Baseline-to-now: the baseline is the t+0 sample (60 s old at the
        // t+60 wake) and now is the t+60 sample. Delta 59400 over 60 s =
        // 990/s: below the gate.
        let below = samples(start, &[(0, 0, 0), (50, 49_500, 0), (60, 59_400, 0)]);
        assert!(!swap_actively_sustained(
            &snap_now(5.0),
            &below,
            &watcher.settings
        ));
        // Exactly at the gate: 60000 over 60 s = 1000/s with full pressure -> true.
        let at_gate = samples(start, &[(0, 0, 0), (50, 50_000, 0), (60, 60_000, 0)]);
        assert!(swap_actively_sustained(
            &snap_now(5.0),
            &at_gate,
            &watcher.settings
        ));
        // Exactly at the gate but PSI full below 1.0 and anon refaults flat: false.
        let unconfirmed = samples(start, &[(0, 0, 0), (50, 50_000, 0), (60, 60_000, 0)]);
        assert!(!swap_actively_sustained(
            &snap_now(0.5),
            &unconfirmed,
            &watcher.settings
        ));
        // Above the gate with anon refaults advancing baseline-to-now (PSI
        // full quiet): true.
        let anon = samples(start, &[(0, 0, 0), (50, 50_000, 0), (60, 70_000, 25)]);
        assert!(swap_actively_sustained(
            &snap_now(0.0),
            &anon,
            &watcher.settings
        ));
        // Above the gate with PSI full at exactly 1.0: true.
        assert!(swap_actively_sustained(
            &snap_now(1.0),
            &at_gate,
            &watcher.settings
        ));
        // A counter reset inside the band gives no rate: false.
        let reset = samples(start, &[(0, 50_000, 0), (50, 10, 0), (60, 20, 0)]);
        assert!(!swap_actively_sustained(
            &snap_now(9.0),
            &reset,
            &watcher.settings
        ));
    }

    #[test]
    fn sustained_predicate_reads_pressure_full_gate_setting() {
        // One fixture per case; the settings' pressure_full_gate is the only
        // variable. Rate 1000/s (at the pause gate), anon refaults flat.
        let start = Instant::now();
        let hist = samples(start, &[(0, 0, 0), (50, 50_000, 0), (60, 60_000, 0)]);
        // PSI full 1.5: below a 2.0 gate -> no pause; at the default 1.0 -> pause.
        assert!(!swap_actively_sustained(
            &snap_now(1.5),
            &hist,
            &gate_settings(2.0)
        ));
        assert!(swap_actively_sustained(
            &snap_now(1.5),
            &hist,
            &gate_settings(1.0)
        ));
        // PSI full 2.5: at or above a 2.0 gate -> pause.
        assert!(swap_actively_sustained(
            &snap_now(2.5),
            &hist,
            &gate_settings(2.0)
        ));
        // The anon-refault confirm arm is unchanged by the gate: with anon
        // advancing over the span, a 1.5 reading under a 2.0 gate still pauses.
        let anon = samples(start, &[(0, 0, 0), (50, 50_000, 0), (60, 70_000, 25)]);
        assert!(swap_actively_sustained(
            &snap_now(1.5),
            &anon,
            &gate_settings(2.0)
        ));
    }

    #[test]
    fn sustained_rate_gate_takes_precedence_over_psi() {
        // Swap-in below the pause gate is never sustained, however high PSI
        // full is: only the PSI-full half became data, the rate gate did not.
        let start = Instant::now();
        let slow = samples(start, &[(0, 0, 0), (60, 59_400, 0)]); // 990/s < 1000/s
        assert!(!swap_actively_sustained(
            &snap_now(9.0),
            &slow,
            &gate_settings(1.0)
        ));
        assert!(!swap_actively_sustained(
            &snap_now(9.0),
            &slow,
            &gate_settings(2.0)
        ));
    }

    #[test]
    fn sustained_predicate_measures_baseline_to_now() {
        let w = World::new("sustained-baseline-now");
        let watcher = pause_watcher(&w, false); // gate 1000/s, window 60 s
        let start = Instant::now();
        // Two wakes one window apart: the baseline sample is 60 s old and the
        // rate runs from it to now (the newest sample): 60000/60 = 1000/s,
        // exactly the gate, PSI full confirms -> true.
        let sparse = samples(start, &[(0, 0, 0), (60, 60_000, 0)]);
        assert!(swap_actively_sustained(
            &snap_now(5.0),
            &sparse,
            &watcher.settings
        ));
        // A 2 s burst 60 s ago, then idle: baseline-to-now is 12000/60 =
        // 200/s -> false, even though the burst itself ran at 6000/s.
        let burst_idle = samples(start, &[(0, 0, 0), (2, 12_000, 0), (60, 12_000, 0)]);
        assert!(!swap_actively_sustained(
            &snap_now(5.0),
            &burst_idle,
            &watcher.settings
        ));
    }

    #[test]
    fn resume_runs_before_pause_on_a_quiet_but_sustained_wake() {
        let (w, ra, rb) = two_builder_world("resume-before-pause");
        meminfo(&w, 512 * 1024);
        let mut units = FakeUnits::new();
        units.set(&ra.unit, w.facts_for(&ra));
        units.set(&rb.unit, w.facts_for(&rb));
        let watcher = pause_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let (mut eng, clock) = guard_engine(&w, &watcher, &units, &mut log);
        let table = eng.load();
        // t=0: quiet baseline sample. t=+50: burst confirms via PSI full and
        // pauses the youngest (rb).
        write_swap_reading(&w, 0, 0, 5.0);
        eng.guard_pass(&table);
        clock.advance(50);
        write_swap_reading(&w, 60_000, 10, 5.0);
        eng.guard_pass(&table);
        assert_eq!(units.kill_calls(), vec![(rb.unit.clone(), Signal::Stop)]);
        // Idle feeding wakes under PSI full pressure (resume blocked there)
        // keep rb paused without any new pause.
        clock.advance(50);
        write_swap_reading(&w, 60_060, 10, 5.0);
        eng.guard_pass(&table);
        clock.advance(100);
        write_swap_reading(&w, 60_060, 10, 5.0);
        eng.guard_pass(&table);
        assert!(eng.paused.contains_key(&rb.id));
        // t=+250: a burst read back with PSI full quiet and anon refaults
        // flat: unconfirmed (no pause), and the instant rate is far above
        // the resume bound (no resume).
        clock.advance(50);
        write_swap_reading(&w, 120_060, 10, 0.0);
        eng.guard_pass(&table);
        assert_eq!(
            units.kill_calls(),
            vec![(rb.unit.clone(), Signal::Stop)],
            "{:?}",
            units.kill_calls()
        );
        // t=+260: idle again — instant swap-in ~5/s and PSI full 0 (quiet) —
        // but baseline-to-now (the t=+200 sample) is ~1000/s with anon
        // refaults advanced: sustained. Resume must run before any new
        // pause is considered, so rb is continued first and only then
        // re-paused as the youngest; it is never stopped-then-continued
        // on this wake.
        clock.advance(10);
        write_swap_reading(&w, 120_110, 11, 0.0);
        eng.guard_pass(&table);
        assert_eq!(
            units.kill_calls(),
            vec![
                (rb.unit.clone(), Signal::Stop),
                (rb.unit.clone(), Signal::Cont),
                (rb.unit.clone(), Signal::Stop),
            ],
            "{:?}",
            units.kill_calls()
        );
        assert!(eng.paused.contains_key(&rb.id));
        assert!(!eng.paused.contains_key(&ra.id));
        assert!(
            units.kill_calls().iter().all(|(u, _)| u != &ra.unit),
            "oldest scope never signalled: {:?}",
            units.kill_calls()
        );
    }

    #[test]
    fn unverifiable_youngest_never_masks_verified_older_or_burns_cooldown() {
        let (w, ra, rb) = two_builder_world("pause-verify-first");
        meminfo(&w, 512 * 1024);
        let mut units = FakeUnits::new();
        units.set(&ra.unit, w.facts_for(&ra)); // rb deliberately has no facts: unverifiable
        let watcher = pause_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let (mut eng, clock) = guard_engine(&w, &watcher, &units, &mut log);
        // t=0 -> t=+50: sustained swap, but the only scope on the table is
        // the unverifiable youngest. Nothing is signalled and the pause
        // cooldown must not be armed by the empty verified candidate set.
        write_swap_reading(&w, 0, 0, 5.0);
        eng.guard_pass(std::slice::from_ref(&rb));
        clock.advance(50);
        write_swap_reading(&w, 60_000, 0, 5.0);
        eng.guard_pass(std::slice::from_ref(&rb));
        assert!(
            units.kill_calls().is_empty(),
            "unverifiable scope never signalled: {:?}",
            units.kill_calls()
        );
        assert!(
            eng.last_pause_at.is_none(),
            "no verified candidate: cooldown must not burn"
        );
        // t=+60: sustained swap continues on the full table. The verified
        // older scope is the youngest *verified* candidate and must pause
        // now — rb must never mask it.
        clock.advance(10);
        write_swap_reading(&w, 72_000, 0, 5.0);
        let table = eng.load();
        eng.guard_pass(&table);
        assert_eq!(
            units.kill_calls(),
            vec![(ra.unit.clone(), Signal::Stop)],
            "{:?}",
            units.kill_calls()
        );
        assert!(eng.paused.contains_key(&ra.id));
        assert!(!eng.paused.contains_key(&rb.id));
    }

    /// Two verified builder scopes; writes the quiet baseline counters.
    fn two_builder_world(name: &str) -> (World, Reservation, Reservation) {
        let w = World::new(name);
        let gib = 1024u64 * 1024;
        let (cg_a, ino_a, _) = w.make_scope(&"a".repeat(32), gib * 1024);
        let (cg_b, ino_b, _) = w.make_scope(&"b".repeat(32), gib * 1024);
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
        rb.work_id = Some("step-youngest".to_string());
        w.save(vec![ra.clone(), rb.clone()]);
        (w, ra, rb)
    }

    #[test]
    fn pressure_event_with_quiet_swap_pauses_nothing_and_writes_no_event() {
        // The normal case, pinned: a pressure wake with quiet swap signals
        // nothing and writes no event, even with MemAvailable far below the
        // (deprecated) guard floor.
        let w = World::new("quiet-normal");
        meminfo(&w, 512 * 1024);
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
        // Quiet counters, no history yet (cold start).
        write_swap_reading(&w, 1000, 1000, 0.0);
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        let watcher = pause_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let mut waiter = FakeWaiter::new();
        waiter.push(vec![Event::pressure(w.proc_root.join("pressure/memory"))]);
        let mut eng = Engine::new(&watcher, &units, &mut log);
        eng.run_loop_inner(&mut waiter, Some(1)).expect("loop");
        assert!(units.kill_calls().is_empty(), "{:?}", units.kill_calls());
        assert!(
            !w.state.join("stops.jsonl").exists(),
            "quiet swap writes no event"
        );
        assert!(!w.state.join("stops.log").exists());
    }

    #[test]
    fn sustained_active_swap_pauses_youngest_only() {
        let (w, ra, rb) = two_builder_world("pause-youngest");
        meminfo(&w, 512 * 1024);
        let mut units = FakeUnits::new();
        units.set(&ra.unit, w.facts_for(&ra));
        units.set(&rb.unit, w.facts_for(&rb));
        let watcher = pause_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let (mut eng, clock) = guard_engine(&w, &watcher, &units, &mut log);
        let table = eng.load();
        // t=0: quiet baseline; t+=50: pswpin +60000 (1200/s baseline-to-now)
        // with PSI full 5.0 -> sustained. Pause must hit the youngest (rb).
        write_swap_reading(&w, 0, 0, 5.0);
        eng.guard_pass(&table);
        assert!(
            units.kill_calls().is_empty(),
            "cold history: {:?}",
            units.kill_calls()
        );
        clock.advance(50);
        write_swap_reading(&w, 60_000, 0, 5.0);
        eng.guard_pass(&table);
        clock.advance(10);
        write_swap_reading(&w, 72_000, 0, 5.0);
        eng.guard_pass(&table);
        let calls = units.kill_calls();
        assert_eq!(
            calls,
            vec![(rb.unit.clone(), Signal::Stop)],
            "youngest paused, oldest untouched: {calls:?}"
        );
        assert!(eng.paused.contains_key(&rb.id));
        assert!(!eng.paused.contains_key(&ra.id));
        // Pause is not a stop: both reservations stay armed, no requeue mark.
        let left = reservations::peek_reservations(&w.state, "boot-test");
        assert_eq!(left.items.len(), 2, "paused worker keeps its reservation");
        assert!(
            requeue::peek_requeue(&w.state).is_empty(),
            "no requeue mark for a pause"
        );
        let events = requeue::read_stop_events(&w.state.join("stops.jsonl"));
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].why, StopReason::PausedActiveSwap);
        assert_eq!(events[0].id, rb.id);
        assert_eq!(events[0].work_id.as_deref(), Some("step-youngest"));
        assert!(!events[0].requeued && !events[0].restart_blocked);
        assert!(
            events[0].detail.contains("youngest worker waits"),
            "{:?}",
            events[0].detail
        );
    }

    #[test]
    fn sustained_swap_pauses_youngest_even_with_zero_stop_kib() {
        // Widened pause candidate rule (Slice 02): stop_kib = 0 never excludes
        // an armed scope from sustained-swap pause. A youngest scope with
        // stop_kib = 0 is paused; the older scope is left alone to finish.
        let w = World::new("pause-zero-stop-kib");
        meminfo(&w, 512 * 1024);
        let gib = 1024u64 * 1024;
        let (cg_a, ino_a, _) = w.make_scope(&"a".repeat(32), gib * 1024);
        let (cg_b, ino_b, _) = w.make_scope(&"b".repeat(32), gib * 1024);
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
            "compile",
            2 * gib,
            0,
            &cg_b,
            ino_b,
            "inv-b",
        );
        rb.armed_at = Some(9000);
        w.save(vec![ra.clone(), rb.clone()]);
        let mut units = FakeUnits::new();
        units.set(&ra.unit, w.facts_for(&ra));
        units.set(&rb.unit, w.facts_for(&rb));
        let watcher = pause_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let (mut eng, clock) = guard_engine(&w, &watcher, &units, &mut log);
        let table = eng.load();
        write_swap_reading(&w, 0, 0, 5.0);
        eng.guard_pass(&table);
        clock.advance(50);
        write_swap_reading(&w, 60_000, 0, 5.0);
        eng.guard_pass(&table);
        clock.advance(10);
        write_swap_reading(&w, 72_000, 0, 5.0);
        eng.guard_pass(&table);
        assert_eq!(
            units.kill_calls(),
            vec![(rb.unit.clone(), Signal::Stop)],
            "youngest armed scope (even with stop_kib=0) must be paused: {:?}",
            units.kill_calls()
        );
    }

    #[test]
    fn sustained_swap_never_pauses_unverifiable_scope() {
        let w = World::new("pause-foreign");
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
        let watcher = pause_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let (mut eng, clock) = guard_engine(&w, &watcher, &units, &mut log);
        let table = eng.load();
        write_swap_reading(&w, 0, 0, 5.0);
        eng.guard_pass(&table);
        clock.advance(50);
        write_swap_reading(&w, 60_000, 0, 5.0);
        eng.guard_pass(&table);
        clock.advance(10);
        write_swap_reading(&w, 72_000, 0, 5.0);
        eng.guard_pass(&table);
        assert!(
            units.kill_calls().iter().all(|(_, s)| *s != Signal::Stop),
            "an unverifiable scope is never paused: {:?}",
            units.kill_calls()
        );
        assert!(!w.state.join("stops.jsonl").exists());
    }

    #[test]
    fn pause_cooldown_suppresses_second_pause_and_paused_scope_not_repaused() {
        let (w, ra, rb) = two_builder_world("pause-cooldown");
        meminfo(&w, 512 * 1024);
        let mut units = FakeUnits::new();
        units.set(&ra.unit, w.facts_for(&ra));
        units.set(&rb.unit, w.facts_for(&rb));
        let watcher = pause_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let (mut eng, clock) = guard_engine(&w, &watcher, &units, &mut log);
        let table = eng.load();
        write_swap_reading(&w, 0, 0, 5.0);
        eng.guard_pass(&table);
        clock.advance(50);
        write_swap_reading(&w, 60_000, 0, 5.0);
        eng.guard_pass(&table);
        clock.advance(10);
        write_swap_reading(&w, 72_000, 0, 5.0);
        eng.guard_pass(&table);
        assert_eq!(units.kill_calls(), vec![(rb.unit.clone(), Signal::Stop)]);
        // Inside the cooldown (90 s): sustained swap continues, but no second
        // pause — and rb (already paused) is not re-paused.
        clock.advance(30);
        write_swap_reading(&w, 108_000, 0, 5.0);
        eng.guard_pass(&table);
        assert_eq!(
            units.kill_calls(),
            vec![(rb.unit.clone(), Signal::Stop)],
            "cooldown suppresses a second pause: {:?}",
            units.kill_calls()
        );
        let paused_after_first = eng.paused.keys().cloned().collect::<Vec<_>>();
        assert_eq!(paused_after_first, vec![rb.id.clone()]);
        // After the cooldown: the next pause takes the next youngest that is
        // not already paused (ra), never rb again. Feed the advancing counters
        // on the way so the baseline-to-now rate stays at the gate as the
        // clock moves.
        clock.advance(30);
        write_swap_reading(&w, 142_800, 0, 5.0);
        eng.guard_pass(&table);
        assert_eq!(units.kill_calls().len(), 1, "still inside cooldown");
        clock.advance(30);
        write_swap_reading(&w, 180_000, 0, 5.0);
        eng.guard_pass(&table);
        // +150 s since the first pause at +60 s: cooldown (90 s) has passed.
        assert_eq!(
            units.kill_calls(),
            vec![
                (rb.unit.clone(), Signal::Stop),
                (ra.unit.clone(), Signal::Stop),
            ],
            "after the cooldown the next youngest is paused: {:?}",
            units.kill_calls()
        );
        clock.advance(30);
        write_swap_reading(&w, 216_000, 0, 5.0);
        eng.guard_pass(&table);
        assert!(
            eng.paused.contains_key(&ra.id),
            "second pause lands on ra, paused keys: {:?}",
            eng.paused.keys().collect::<Vec<_>>()
        );
        assert_eq!(
            units.kill_calls(),
            vec![
                (rb.unit.clone(), Signal::Stop),
                (ra.unit.clone(), Signal::Stop),
            ],
            "already-paused scope is not re-paused: {:?}",
            units.kill_calls()
        );
    }

    #[test]
    fn resume_on_quiet_swap_sends_sigcont_and_writes_event() {
        let (w, ra, rb) = two_builder_world("resume-quiet");
        meminfo(&w, 512 * 1024);
        let mut units = FakeUnits::new();
        units.set(&ra.unit, w.facts_for(&ra));
        units.set(&rb.unit, w.facts_for(&rb));
        let watcher = pause_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let (mut eng, clock) = guard_engine(&w, &watcher, &units, &mut log);
        let table = eng.load();
        write_swap_reading(&w, 0, 0, 5.0);
        eng.guard_pass(&table);
        clock.advance(50);
        write_swap_reading(&w, 60_000, 0, 5.0);
        eng.guard_pass(&table);
        clock.advance(10);
        write_swap_reading(&w, 72_000, 0, 5.0);
        eng.guard_pass(&table);
        assert_eq!(units.kill_calls(), vec![(rb.unit.clone(), Signal::Stop)]);
        // Still-active snapshot: paused scope stays paused.
        clock.advance(5);
        write_swap_reading(&w, 84_000, 0, 5.0);
        eng.guard_pass(&table);
        assert!(
            eng.paused.contains_key(&rb.id),
            "still active: stays paused"
        );
        assert_eq!(units.kill_calls().len(), 1);
        // Quiet snapshot: swap-in below the resume bound and PSI full < 1.0.
        let kept_pswpin = 84_050;
        clock.advance(50);
        write_swap_reading(&w, kept_pswpin, 0, 0.0);
        eng.guard_pass(&table);
        assert!(
            !eng.paused.contains_key(&rb.id),
            "quiet: entry cleared: {:?}",
            eng.paused.keys().collect::<Vec<_>>()
        );
        assert_eq!(
            units.kill_calls(),
            vec![
                (rb.unit.clone(), Signal::Stop),
                (rb.unit.clone(), Signal::Cont),
            ],
            "{:?}",
            units.kill_calls()
        );
        let events = requeue::read_stop_events(&w.state.join("stops.jsonl"));
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[1].why, StopReason::ResumedSwapQuiet);
        assert_eq!(events[1].id, rb.id);
        assert!(requeue::peek_requeue(&w.state).is_empty());
        // Reservation still armed: a pause/resume cycle never removed it.
        let left = reservations::peek_reservations(&w.state, "boot-test");
        assert_eq!(left.items.len(), 2);
    }

    #[test]
    fn resume_follows_pressure_full_gate_setting() {
        // One paused scope, one fixture (PSI full 1.5, swap-in below the resume
        // bound in both runs), two settings: gate 1.0 blocks resume, gate 2.0
        // allows it. Only the gate differs.
        for (gate, expect_cont) in [(1.0, false), (2.0, true)] {
            let (w, ra, rb) = two_builder_world("resume-gate");
            meminfo(&w, 512 * 1024);
            let mut units = FakeUnits::new();
            units.set(&ra.unit, w.facts_for(&ra));
            units.set(&rb.unit, w.facts_for(&rb));
            let mut watcher = pause_watcher(&w, false);
            watcher.settings.pressure_full_gate = gate;
            let mut log: Vec<u8> = Vec::new();
            let (mut eng, clock) = guard_engine(&w, &watcher, &units, &mut log);
            let table = eng.load();
            // Pause rb on sustained active swap (PSI 5.0, well above any gate).
            write_swap_reading(&w, 0, 0, 5.0);
            eng.guard_pass(&table);
            clock.advance(50);
            write_swap_reading(&w, 60_000, 0, 5.0);
            eng.guard_pass(&table);
            clock.advance(10);
            write_swap_reading(&w, 72_000, 0, 5.0);
            eng.guard_pass(&table);
            assert_eq!(units.kill_calls(), vec![(rb.unit.clone(), Signal::Stop)]);
            // PSI full 1.5 and swap-in flat (0/s, below the 100/s resume bound):
            // only the gate decides.
            clock.advance(50);
            write_swap_reading(&w, 72_000, 0, 1.5);
            eng.guard_pass(&table);
            let cont = units
                .kill_calls()
                .iter()
                .any(|(u, s)| u == &rb.unit && *s == Signal::Cont);
            assert_eq!(
                cont,
                expect_cont,
                "gate {gate}: resume expected {expect_cont}, calls {:?}",
                units.kill_calls()
            );
            assert_eq!(eng.paused.contains_key(&rb.id), !expect_cont, "gate {gate}");
        }
    }

    #[test]
    fn vanished_paused_scope_is_dropped_without_signal() {
        let (w, ra, rb) = two_builder_world("resume-vanished");
        meminfo(&w, 512 * 1024);
        let mut units = FakeUnits::new();
        units.set(&ra.unit, w.facts_for(&ra));
        units.set(&rb.unit, w.facts_for(&rb));
        let watcher = pause_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let (mut eng, clock) = guard_engine(&w, &watcher, &units, &mut log);
        let table = eng.load();
        write_swap_reading(&w, 0, 0, 5.0);
        eng.guard_pass(&table);
        clock.advance(50);
        write_swap_reading(&w, 60_000, 0, 5.0);
        eng.guard_pass(&table);
        clock.advance(10);
        write_swap_reading(&w, 72_000, 0, 5.0);
        eng.guard_pass(&table);
        assert!(eng.paused.contains_key(&rb.id));
        // The paused scope's reservation is removed (scope ended on its own).
        let mut remaining = table.clone();
        remaining.retain(|r| r.id != rb.id);
        clock.advance(50);
        write_swap_reading(&w, 72_050, 0, 0.0);
        let calls_before = units.kill_calls().len();
        eng.guard_pass(&remaining);
        assert!(!eng.paused.contains_key(&rb.id), "vanished entry dropped");
        assert_eq!(
            units.kill_calls().len(),
            calls_before,
            "never SIGCONT a dead unit: {:?}",
            units.kill_calls()
        );
    }

    #[test]
    fn pids_ceiling_stops_at_once_even_while_another_scope_is_paused() {
        let w = World::new("ceiling-while-paused");
        meminfo(&w, 512 * 1024);
        let gib = 1024u64 * 1024;
        let (cg_a, ino_a, dir_a) = w.make_scope(&"a".repeat(32), gib * 1024);
        let (cg_b, ino_b, _dir_b) = w.make_scope(&"b".repeat(32), gib * 1024);
        std::fs::write(dir_a.join("pids.events"), "max 1\n").expect("w");
        std::fs::write(dir_a.join("pids.current"), "9999\n").expect("w");
        std::fs::write(dir_a.join("pids.max"), "2500\n").expect("w");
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
        ra.tasks_max = 2500;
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
        w.save(vec![ra.clone(), rb.clone()]);
        let mut units = FakeUnits::new();
        units.set(&ra.unit, w.facts_for(&ra));
        units.set(&rb.unit, w.facts_for(&rb));
        let watcher = pause_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let (mut eng, clock) = guard_engine(&w, &watcher, &units, &mut log);
        let table = eng.load();
        // Pause rb (youngest) on sustained active swap first.
        write_swap_reading(&w, 0, 0, 5.0);
        eng.handle_pressure_event(&table);
        clock.advance(50);
        write_swap_reading(&w, 60_000, 0, 5.0);
        eng.handle_pressure_event(&table);
        clock.advance(10);
        write_swap_reading(&w, 72_000, 0, 5.0);
        eng.handle_pressure_event(&table);
        // The fork-bomb scope ra went at once on the first pressure wake that
        // saw it (TERM), and rb was paused on the sustained wake.
        let calls = units.kill_calls();
        assert!(
            calls
                .iter()
                .any(|(u, s)| u == &ra.unit && *s == Signal::Term),
            "ceiling stops at once: {calls:?}"
        );
        assert!(
            calls
                .iter()
                .any(|(u, s)| u == &rb.unit && *s == Signal::Stop),
            "youngest paused: {calls:?}"
        );
        let events = requeue::read_stop_events(&w.state.join("stops.jsonl"));
        assert!(
            events
                .iter()
                .any(|e| e.id == ra.id && e.why == StopReason::PidsCeiling),
            "{events:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| e.id == rb.id && e.why == StopReason::PausedActiveSwap),
            "{events:?}"
        );
    }

    #[test]
    fn dry_run_pressure_pass_writes_no_records_and_signals_nothing() {
        let (w, ra, rb) = two_builder_world("dry-guard-pass");
        meminfo(&w, 512 * 1024);
        let mut units = FakeUnits::new();
        units.set(&ra.unit, w.facts_for(&ra));
        units.set(&rb.unit, w.facts_for(&rb));
        let watcher = pause_watcher(&w, true);
        let mut log: Vec<u8> = Vec::new();
        let (mut eng, clock) = guard_engine(&w, &watcher, &units, &mut log);
        let table = eng.load();
        write_swap_reading(&w, 0, 0, 5.0);
        eng.guard_pass(&table);
        clock.advance(50);
        write_swap_reading(&w, 60_000, 0, 5.0);
        eng.guard_pass(&table);
        clock.advance(10);
        write_swap_reading(&w, 72_000, 0, 5.0);
        eng.guard_pass(&table);
        assert!(units.kill_calls().is_empty(), "{:?}", units.kill_calls());
        assert!(
            !w.state.join("stops.jsonl").exists(),
            "dry-run writes no events"
        );
        assert!(eng.paused.is_empty(), "dry-run tracks no pause");
        assert!(
            String::from_utf8_lossy(&log).contains("would pause"),
            "{}",
            String::from_utf8_lossy(&log)
        );
    }

    #[test]
    fn pause_candidate_includes_zero_stop_kib_and_skips_pending_paused_empty() {
        let w = World::new("pause-candidate-skip");
        let mut zero_stop = w.armed(&"a".repeat(32), "compile", 1024 * 1024, 0, "/x", 1, "i");
        zero_stop.armed_at = Some(9000);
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
        pending.armed_at = Some(9800);
        let mut already = w.armed(
            &"c".repeat(32),
            "builder",
            1024 * 1024,
            2048 * 1024,
            "/x",
            1,
            "i",
        );
        already.armed_at = Some(9500);
        let mut pending_kill = w.armed(
            &"f".repeat(32),
            "builder",
            1024 * 1024,
            2048 * 1024,
            "/x",
            1,
            "i",
        );
        pending_kill.armed_at = Some(9600);
        let table = vec![
            zero_stop.clone(),
            pending.clone(),
            already.clone(),
            pending_kill.clone(),
        ];
        let mut paused_ids = std::collections::HashSet::new();
        paused_ids.insert(already.id.clone());
        let mut pending_kill_ids = std::collections::HashSet::new();
        pending_kill_ids.insert(pending_kill.id.clone());
        let none = std::collections::HashSet::new();
        assert_eq!(
            select_pause_candidate(&table, &paused_ids, &pending_kill_ids).map(|r| r.id.as_str()),
            Some(zero_stop.id.as_str()),
            "armed zero-stop_kib compile scope is eligible while pending, paused and pending_kills are skipped"
        );
        // When only pending, already-paused, or pending_kills remain, None is returned.
        let excluded_only = vec![pending, already, pending_kill];
        assert_eq!(
            select_pause_candidate(&excluded_only, &paused_ids, &pending_kill_ids),
            None
        );
        assert_eq!(select_pause_candidate(&[], &none, &none), None);
        // Youngest by armed_at, tie-break smallest id.
        let mut older = w.armed(
            &"d".repeat(32),
            "builder",
            1024 * 1024,
            2048 * 1024,
            "/x",
            1,
            "i",
        );
        older.armed_at = Some(2000);
        let mut younger = older.clone();
        younger.id = "e".repeat(32);
        younger.armed_at = Some(3000);
        let table2 = vec![older, younger.clone()];
        assert_eq!(
            select_pause_candidate(&table2, &none, &none).map(|r| r.id.as_str()),
            Some("e".repeat(32).as_str())
        );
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
        // Dry-run: the ceiling sweep logs a would-stop and signals nothing; the
        // guard pass (cold history, quiet swap) pauses nothing. Neither writes
        // an event or a requeue mark.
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
        watcher.settings.stop_over_reservation = true;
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

    /// One armed builder scope below its stop threshold, so a guard pass can
    /// only pause/resume it, never stop it.
    fn one_builder_world(name: &str) -> (World, Reservation) {
        let w = World::new(name);
        let gib = 1024u64 * 1024;
        let (cg, ino, _) = w.make_scope(&"a".repeat(32), gib * 1024);
        let mut r = w.armed(
            &"a".repeat(32),
            "builder",
            2 * gib,
            3 * gib,
            &cg,
            ino,
            "inv-a",
        );
        r.work_id = Some("step-one".to_string());
        w.save(vec![r.clone()]);
        (w, r)
    }

    /// Append one stop event for `res` to the stops events file, as a previous
    /// guard process would have left it.
    fn seed_event(
        w: &World,
        res: &Reservation,
        why: StopReason,
        committed_kib: u64,
    ) -> requeue::StopEvent {
        let ev = requeue::new_event(
            &res.id,
            &res.unit,
            &res.class,
            res.repo.clone(),
            res.work_id.clone(),
            why,
            "seeded for the recovery test".to_string(),
            committed_kib,
            res.peak_kib,
        );
        requeue::append_stop_event(
            &requeue::stops_events_path(&Settings::default(), &w.state),
            &ev,
        )
        .expect("seed event");
        ev
    }

    fn seed_pause(w: &World, res: &Reservation, committed_kib: u64) -> requeue::StopEvent {
        seed_event(w, res, StopReason::PausedActiveSwap, committed_kib)
    }

    #[test]
    fn recovered_pause_resumes_on_first_quiet_run_once() {
        let (w, r) = one_builder_world("recover-quiet-once");
        meminfo(&w, 512 * 1024);
        let pause = seed_pause(&w, &r, 777_000);
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        let watcher = pause_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let (mut eng, _clock) = guard_engine(&w, &watcher, &units, &mut log);
        // Recovery itself sends no signal and writes no event.
        assert!(eng.paused.contains_key(&r.id), "pause recovered at startup");
        assert!(units.kill_calls().is_empty(), "{:?}", units.kill_calls());
        let events = requeue::read_stop_events(&w.state.join("stops.jsonl"));
        assert_eq!(events.len(), 1, "recovery writes no event: {events:?}");
        write_swap_reading(&w, 0, 0, 0.0);
        let mut waiter = FakeWaiter::new();
        eng.run_once(&mut waiter, false);
        assert_eq!(
            units.kill_calls(),
            vec![(r.unit.clone(), Signal::Cont)],
            "exactly one SIGCONT on the first quiet pass: {:?}",
            units.kill_calls()
        );
        assert!(
            !eng.paused.contains_key(&r.id),
            "entry cleared after resume"
        );
        let events = requeue::read_stop_events(&w.state.join("stops.jsonl"));
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[1].why, StopReason::ResumedSwapQuiet);
        assert_eq!(events[1].id, r.id);
        assert_eq!(events[1].unit, r.unit);
        assert_eq!(events[1].class, "builder");
        assert_eq!(events[1].work_id.as_deref(), Some("step-one"));
        assert_eq!(
            events[1].memory_kib, pause.memory_kib,
            "resume record carries the committed-at-pause figure from the pause event"
        );
        // A pause/resume cycle never removes the reservation.
        let left = reservations::peek_reservations(&w.state, "boot-test");
        assert_eq!(left.items.len(), 1);
        let text = String::from_utf8_lossy(&log);
        assert!(
            text.contains(&format!("recovered pause of {} (builder)", r.unit)),
            "{text}"
        );
        assert!(
            text.contains(&format!("resumed {} (swap quiet)", r.unit)),
            "{text}"
        );
    }

    #[test]
    fn recovered_pause_stays_paused_while_swap_active_then_resumes_when_quiet() {
        let (w, r) = one_builder_world("recover-stays-paused");
        meminfo(&w, 512 * 1024);
        seed_pause(&w, &r, 555_000);
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        let watcher = pause_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let (mut eng, clock) = guard_engine(&w, &watcher, &units, &mut log);
        assert!(eng.paused.contains_key(&r.id));
        let table = eng.load();
        // PSI full pressure: swap is not quiet, the recovered scope stays
        // frozen, with no signal and no new event (and no re-pause).
        write_swap_reading(&w, 0, 0, 5.0);
        eng.guard_pass(&table);
        assert!(
            units.kill_calls().is_empty(),
            "swap still active across the restart: no signal at all: {:?}",
            units.kill_calls()
        );
        assert!(
            eng.paused.contains_key(&r.id),
            "still paused (a real entry)"
        );
        let events = requeue::read_stop_events(&w.state.join("stops.jsonl"));
        assert_eq!(
            events.len(),
            1,
            "no new event while it stays paused: {events:?}"
        );
        // A later quiet wake resumes it.
        clock.advance(50);
        write_swap_reading(&w, 0, 0, 0.0);
        eng.guard_pass(&table);
        assert_eq!(
            units.kill_calls(),
            vec![(r.unit.clone(), Signal::Cont)],
            "{:?}",
            units.kill_calls()
        );
        assert!(!eng.paused.contains_key(&r.id));
        let events = requeue::read_stop_events(&w.state.join("stops.jsonl"));
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[1].why, StopReason::ResumedSwapQuiet);
    }

    #[test]
    fn pause_followed_by_resume_recovers_nothing() {
        let (w, r) = one_builder_world("recover-already-resumed");
        meminfo(&w, 512 * 1024);
        seed_pause(&w, &r, 111_000);
        seed_event(&w, &r, StopReason::ResumedSwapQuiet, 111_000);
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        let watcher = pause_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let (mut eng, _clock) = guard_engine(&w, &watcher, &units, &mut log);
        assert!(eng.paused.is_empty(), "a resumed pause recovers nothing");
        write_swap_reading(&w, 0, 0, 0.0);
        let mut waiter = FakeWaiter::new();
        eng.run_once(&mut waiter, false);
        assert!(units.kill_calls().is_empty(), "{:?}", units.kill_calls());
        let events = requeue::read_stop_events(&w.state.join("stops.jsonl"));
        assert_eq!(events.len(), 2, "no new events: {events:?}");
        assert!(
            !String::from_utf8_lossy(&log).contains("recovered pause of"),
            "{}",
            String::from_utf8_lossy(&log)
        );
    }

    /// A `systemctl` that gives no answer says nothing: the pause is neither dropped nor lifted,
    /// and the next guard that gets an answer resumes the scope.
    #[test]
    fn a_pause_is_kept_while_systemctl_gives_no_answer_and_resumed_later() {
        let (w, r) = one_builder_world("recover-no-answer");
        meminfo(&w, 512 * 1024);
        seed_pause(&w, &r, 111_000);
        write_swap_reading(&w, 0, 0, 0.0);
        let watcher = pause_watcher(&w, false);
        let mut units = FakeUnits::new();
        units.fail_show = Some("Failed to connect to bus".to_string());
        let mut log: Vec<u8> = Vec::new();
        {
            let (mut eng, _clock) = guard_engine(&w, &watcher, &units, &mut log);
            eng.run_once(&mut FakeWaiter::new(), false);
            assert!(eng.paused.contains_key(&r.id), "kept for the next question");
        }
        assert!(units.kill_calls().is_empty(), "{:?}", units.kill_calls());
        assert_eq!(
            reservations::peek_reservations(&w.state, "boot-test")
                .items
                .len(),
            1
        );
        units.fail_show = None;
        units.set(&r.unit, w.facts_for(&r));
        let mut log: Vec<u8> = Vec::new();
        let (mut eng, _clock) = guard_engine(&w, &watcher, &units, &mut log);
        eng.run_once(&mut FakeWaiter::new(), false);
        assert_eq!(units.kill_calls(), vec![(r.unit.clone(), Signal::Cont)]);
    }

    /// The pause is written down before the signal, and a signal `systemctl` does not confirm
    /// counts as sent: the scope is resumed like any paused one.
    #[test]
    fn an_unconfirmed_pause_is_recorded_and_resumed() {
        let (w, r) = one_builder_world("pause-unconfirmed");
        meminfo(&w, 512 * 1024);
        let watcher = pause_watcher(&w, false);
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        units.fail_kill = Some("timed out".to_string());
        let mut log: Vec<u8> = Vec::new();
        let (mut eng, _clock) = guard_engine(&w, &watcher, &units, &mut log);
        let snap = write_swap_reading_and_snapshot(&w, &mut eng);
        assert!(eng.pause_candidate(&r, 5000.0, &snap, Instant::now()));
        assert!(eng.paused.contains_key(&r.id));
        let events = requeue::read_stop_events(&w.state.join("stops.jsonl"));
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].why, StopReason::PausedActiveSwap);
    }

    #[test]
    fn unrecoverable_pauses_are_dropped_at_startup_without_signals() {
        let w = World::new("recover-dropped");
        meminfo(&w, 512 * 1024);
        let gib = 1024u64 * 1024;
        // Unverifiable: armed reservation whose unit no longer shows.
        let (cg_u, ino_u, _) = w.make_scope(&"a".repeat(32), gib * 1024);
        let ru = w.armed(
            &"a".repeat(32),
            "builder",
            2 * gib,
            3 * gib,
            &cg_u,
            ino_u,
            "inv-u",
        );
        // Pending: a pause event for a reservation that never armed.
        let mut rp = w.armed(
            &"b".repeat(32),
            "builder",
            2 * gib,
            3 * gib,
            "/x",
            1,
            "inv-p",
        );
        rp.state = ResState::Pending;
        rp.cgroup = None;
        rp.cgroup_inode = None;
        rp.invocation_id = None;
        rp.armed_at = None;
        // Vanished: a pause event with no reservation at all.
        let gone = w.armed(
            &"c".repeat(32),
            "builder",
            2 * gib,
            3 * gib,
            "/x",
            1,
            "inv-g",
        );
        w.save(vec![ru.clone(), rp.clone()]);
        seed_pause(&w, &ru, 1000);
        seed_pause(&w, &rp, 2000);
        seed_pause(&w, &gone, 3000);
        let units = FakeUnits::new(); // no facts for any unit: nothing verifies
        let watcher = pause_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let (mut eng, _clock) = guard_engine(&w, &watcher, &units, &mut log);
        assert!(eng.paused.is_empty(), "nothing unrecoverable is kept");
        write_swap_reading(&w, 0, 0, 0.0);
        let mut waiter = FakeWaiter::new();
        eng.run_once(&mut waiter, false); // startup (and the pass) must not fail or signal
        let text = String::from_utf8_lossy(&log).into_owned();
        let dropped = text
            .lines()
            .filter(|l| l.contains("dropped recovered pause"))
            .count();
        assert_eq!(dropped, 3, "one dropped line per dropped id:\n{text}");
        assert!(units.kill_calls().is_empty(), "{:?}", units.kill_calls());
        let events = requeue::read_stop_events(&w.state.join("stops.jsonl"));
        assert_eq!(events.len(), 3, "drops write no events: {events:?}");
        let left = reservations::peek_reservations(&w.state, "boot-test");
        assert_eq!(
            left.items.len(),
            2,
            "reservations untouched by recovery drops"
        );
    }

    #[test]
    fn two_recovered_pauses_excluded_from_repause_youngest_unpaused_paused() {
        let (w, ra, rb) = two_builder_world("recover-two");
        meminfo(&w, 512 * 1024);
        let gib = 1024u64 * 1024;
        let (cg_c, ino_c, _) = w.make_scope(&"c".repeat(32), gib * 1024);
        let mut rc = w.armed(
            &"c".repeat(32),
            "builder",
            2 * gib,
            3 * gib,
            &cg_c,
            ino_c,
            "inv-c",
        );
        rc.armed_at = Some(3000);
        w.save(vec![ra.clone(), rb.clone(), rc.clone()]);
        seed_pause(&w, &ra, 4100);
        seed_pause(&w, &rb, 4200);
        let mut units = FakeUnits::new();
        units.set(&ra.unit, w.facts_for(&ra));
        units.set(&rb.unit, w.facts_for(&rb));
        units.set(&rc.unit, w.facts_for(&rc));
        let watcher = pause_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let (mut eng, clock) = guard_engine(&w, &watcher, &units, &mut log);
        assert!(eng.paused.contains_key(&ra.id) && eng.paused.contains_key(&rb.id));
        assert!(!eng.paused.contains_key(&rc.id));
        let table = eng.load();
        // Cold wake under PSI full pressure: resume blocked, no pause yet.
        write_swap_reading(&w, 0, 0, 5.0);
        eng.guard_pass(&table);
        assert!(units.kill_calls().is_empty(), "{:?}", units.kill_calls());
        // Sustained-active-swap wake: the pause must land on rc, the youngest
        // *unpaused* verified scope — recovered scopes are never re-paused.
        clock.advance(50);
        write_swap_reading(&w, 60_000, 0, 5.0);
        eng.guard_pass(&table);
        assert_eq!(
            units.kill_calls(),
            vec![(rc.unit.clone(), Signal::Stop)],
            "only the youngest unpaused scope is paused: {:?}",
            units.kill_calls()
        );
        assert!(eng.paused.contains_key(&ra.id));
        assert!(eng.paused.contains_key(&rb.id));
        assert!(eng.paused.contains_key(&rc.id));
        let events = requeue::read_stop_events(&w.state.join("stops.jsonl"));
        assert_eq!(events.len(), 3, "{events:?}");
        assert_eq!(events[2].why, StopReason::PausedActiveSwap);
        assert_eq!(events[2].id, rc.id);
    }

    #[test]
    fn missing_events_file_starts_empty_and_quiet_pass_pauses_nothing() {
        let (w, r) = one_builder_world("recover-missing-file");
        meminfo(&w, 512 * 1024);
        assert!(!w.state.join("stops.jsonl").exists());
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        let watcher = pause_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let (mut eng, _clock) = guard_engine(&w, &watcher, &units, &mut log);
        assert!(eng.paused.is_empty());
        write_swap_reading(&w, 0, 0, 0.0);
        let mut waiter = FakeWaiter::new();
        eng.run_once(&mut waiter, false);
        assert!(units.kill_calls().is_empty(), "{:?}", units.kill_calls());
        assert!(
            !w.state.join("stops.jsonl").exists(),
            "a quiet pass with nothing to recover writes no events file"
        );
    }

    #[test]
    fn dry_run_once_with_recoverable_pause_changes_nothing() {
        let (w, r) = one_builder_world("recover-dry-once");
        meminfo(&w, 512 * 1024);
        seed_pause(&w, &r, 999_000);
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        let watcher = pause_watcher(&w, true);
        let before_tree = w.snapshot_tree();
        let before_events = std::fs::read_to_string(w.state.join("stops.jsonl")).expect("events");
        let mut log: Vec<u8> = Vec::new();
        let (mut eng, _clock) = guard_engine(&w, &watcher, &units, &mut log);
        assert!(
            eng.paused.contains_key(&r.id),
            "recovery runs in dry-run too (in memory only)"
        );
        write_swap_reading(&w, 0, 0, 0.0);
        let mut waiter = FakeWaiter::new();
        eng.run_once(&mut waiter, false);
        assert!(
            units.kill_calls().is_empty(),
            "dry-run signals nothing: {:?}",
            units.kill_calls()
        );
        let text = String::from_utf8_lossy(&log);
        assert!(
            text.contains(&format!("would resume {} (swap quiet)", r.unit)),
            "{text}"
        );
        assert_eq!(
            std::fs::read_to_string(w.state.join("stops.jsonl")).expect("events"),
            before_events,
            "dry-run writes no resume event"
        );
        assert_eq!(w.snapshot_tree(), before_tree, "dry-run changes no state");
    }

    #[test]
    fn duplicated_pause_event_recovers_one_entry_and_one_sigcont() {
        let (w, r) = one_builder_world("recover-duplicate-pause");
        meminfo(&w, 512 * 1024);
        seed_pause(&w, &r, 222_000);
        seed_pause(&w, &r, 222_000);
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        let watcher = pause_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let (mut eng, _clock) = guard_engine(&w, &watcher, &units, &mut log);
        assert_eq!(eng.paused.len(), 1, "duplicate pause events keep one entry");
        write_swap_reading(&w, 0, 0, 0.0);
        let mut waiter = FakeWaiter::new();
        eng.run_once(&mut waiter, false);
        assert_eq!(
            units.kill_calls(),
            vec![(r.unit.clone(), Signal::Cont)],
            "exactly one SIGCONT, never a double resume: {:?}",
            units.kill_calls()
        );
        let events = requeue::read_stop_events(&w.state.join("stops.jsonl"));
        assert_eq!(
            events.len(),
            3,
            "two seeded pauses + one resume: {events:?}"
        );
        assert_eq!(events[2].why, StopReason::ResumedSwapQuiet);
    }

    #[test]
    fn recovered_pause_resumes_at_loop_startup() {
        let (w, r) = one_builder_world("recover-loop-startup");
        meminfo(&w, 512 * 1024);
        seed_pause(&w, &r, 333_000);
        write_swap_reading(&w, 0, 0, 0.0);
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        let watcher = pause_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let mut waiter = FakeWaiter::new();
        waiter.push(vec![Event::pressure(w.proc_root.join("pressure/memory"))]);
        let mut eng = Engine::new(&watcher, &units, &mut log);
        eng.run_loop_inner(&mut waiter, Some(1)).expect("loop");
        assert_eq!(
            units.kill_calls(),
            vec![(r.unit.clone(), Signal::Cont)],
            "the restarted loop resumes the recovered scope exactly once: {:?}",
            units.kill_calls()
        );
        assert!(!eng.paused.contains_key(&r.id));
        let events = requeue::read_stop_events(&w.state.join("stops.jsonl"));
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[1].why, StopReason::ResumedSwapQuiet);
    }

    #[test]
    fn lost_pressure_trigger_exits_loudly_without_signals() {
        // A quiet first step (the recovered pause resumes, as p3 guarantees),
        // then the pressure fd fails under the waiter (POLLERR/POLLNVAL). The
        // guard must exit with an error naming the lost trigger, signal nothing
        // further, and write no new stop records.
        let (w, r) = one_builder_world("deaf-guard");
        meminfo(&w, 512 * 1024);
        seed_pause(&w, &r, 333_000);
        write_swap_reading(&w, 0, 0, 0.0);
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        let watcher = pause_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let mut waiter = FakeWaiter::new();
        waiter.push(Vec::new()); // one quiet wake
        waiter.fail_with = Some("memory pressure file gone".to_string());
        let mut eng = Engine::new(&watcher, &units, &mut log);
        let err = eng
            .run_loop_inner(&mut waiter, Some(3))
            .expect_err("a lost pressure trigger must be an error");
        assert!(err.contains("pressure trigger lost"), "{err}");
        assert!(err.contains("memory pressure file gone"), "{err}");
        assert!(err.contains("unit restarts it"), "{err}");
        let text = String::from_utf8_lossy(&log);
        assert_eq!(
            text.matches("pressure trigger lost").count(),
            1,
            "exactly one log line: {text}"
        );
        assert!(
            text.lines()
                .any(|l| l.starts_with("cida-guard: pressure trigger lost")),
            "{text}"
        );
        // The only signal is the p3 resume of the recovered pause on the quiet
        // first step; the fatal exit adds none.
        assert_eq!(
            units.kill_calls(),
            vec![(r.unit.clone(), Signal::Cont)],
            "no signal on the fatal exit: {:?}",
            units.kill_calls()
        );
        let events = requeue::read_stop_events(&w.state.join("stops.jsonl"));
        assert_eq!(events.len(), 2, "seed + resume only: {events:?}");
        assert_eq!(events[1].why, StopReason::ResumedSwapQuiet);
    }

    #[test]
    fn recovered_set_agrees_with_status_paused_on_the_same_fixture() {
        let (w, r) = one_builder_world("recover-status-agree");
        meminfo(&w, 512 * 1024);
        let pause = seed_pause(&w, &r, 444_000);
        // `cida status` on the same fixture reports the worker paused...
        let settings = Settings::default();
        let report = crate::admit::status::collect_status(
            &settings,
            &w.state,
            &w.proc_root,
            &w.cg_root,
            reservations::now_epoch(),
        );
        let worker = report
            .workers
            .iter()
            .find(|x| x.id == r.id)
            .expect("worker listed");
        assert!(worker.paused, "status shows the worker paused");
        assert_eq!(worker.paused_at.as_deref(), Some(pause.ts.as_str()));
        // ...and a fresh engine recovers exactly that pause.
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        let watcher = pause_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let (eng, _clock) = guard_engine(&w, &watcher, &units, &mut log);
        let info = eng.paused.get(&r.id).expect("the same pause is recovered");
        assert_eq!(info.unit, pause.unit);
        assert_eq!(info.class, pause.class);
        assert_eq!(info.repo, pause.repo);
        assert_eq!(info.work_id, pause.work_id);
        assert_eq!(info.committed_kib, pause.memory_kib);
        assert_eq!(eng.paused.len(), 1);
    }

    #[test]
    fn lifetime_lock_second_acquire_fails_until_first_dropped() {
        // The helper behind `guard_main`/`watch_main`: two separate opens of
        // `guard.lock`, the second `LOCK_EX|LOCK_NB` (`File::try_lock`)
        // fails while the first holds the lock and succeeds once it is
        // released — the kernel-side semantics the single-instance guard
        // relies on, no pidfile involved. It is released by name here:
        // closing the descriptor is not enough while a child that another
        // test is starting holds a copy of it.
        let w = World::new("guard-lock-twice");
        let first = crate::admit::try_guard_lock(&w.state)
            .expect("first acquire")
            .expect("first holder");
        let second = crate::admit::try_guard_lock(&w.state).expect("second attempt");
        assert!(second.is_none(), "a second holder must be refused");
        first.unlock().expect("release");
        drop(first);
        let third = crate::admit::try_guard_lock(&w.state)
            .expect("reacquire after drop")
            .expect("reacquired holder");
        drop(third);
    }

    #[test]
    fn lock_release_keeps_recovered_pause_for_the_next_engine() {
        // Restart composition (slice 01 + slice 02): hold and release the
        // lifetime lock, then a fresh engine still recovers the seeded pause
        // from `stops.jsonl` and resumes it on the quiet pass — releasing
        // the lock loses nothing.
        let (w, r) = one_builder_world("guard-lock-restart");
        meminfo(&w, 512 * 1024);
        seed_pause(&w, &r, 888_000);
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        let watcher = pause_watcher(&w, false);
        {
            let _held = crate::admit::try_guard_lock(&w.state)
                .expect("hold")
                .expect("holder");
        }
        write_swap_reading(&w, 0, 0, 0.0);
        let mut log: Vec<u8> = Vec::new();
        let (mut eng, _clock) = guard_engine(&w, &watcher, &units, &mut log);
        assert!(
            eng.paused.contains_key(&r.id),
            "the pause survived the lock release: {}",
            String::from_utf8_lossy(&log)
        );
        let mut waiter = FakeWaiter::new();
        eng.run_once(&mut waiter, false);
        assert_eq!(
            units.kill_calls(),
            vec![(r.unit.clone(), Signal::Cont)],
            "the restarted engine resumes the recovered pause: {:?}",
            units.kill_calls()
        );
    }

    /// Append one pause event naming `unit` (which may not be `res`'s unit),
    /// as a tampered or stale `stops.jsonl` line would look.
    fn seed_pause_with_unit(w: &World, res: &Reservation, unit: &str, committed_kib: u64) {
        let ev = requeue::new_event(
            &res.id,
            unit,
            &res.class,
            res.repo.clone(),
            res.work_id.clone(),
            StopReason::PausedActiveSwap,
            "seeded with a mismatched unit".to_string(),
            committed_kib,
            res.peak_kib,
        );
        requeue::append_stop_event(
            &requeue::stops_events_path(&Settings::default(), &w.state),
            &ev,
        )
        .expect("seed event");
    }

    #[test]
    fn mismatched_unit_pause_event_is_dropped_without_signal() {
        // The pause event names a different unit than the verified
        // reservation for its id. Recovery must drop it: storing the
        // unverified event unit would let `resume_paused` SIGCONT a scope
        // `verify_identity` never checked.
        let (w, r) = one_builder_world("recover-unit-mismatch");
        meminfo(&w, 512 * 1024);
        let wrong = reservations::unit_for(&"d".repeat(32));
        seed_pause_with_unit(&w, &r, &wrong, 4242);
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        // The wrong unit exists and shows (another scope), so only the
        // unit-equality check can refuse it.
        units.set(&wrong, w.facts_for(&r));
        let watcher = pause_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let (mut eng, _clock) = guard_engine(&w, &watcher, &units, &mut log);
        assert!(
            eng.paused.is_empty(),
            "a pause event whose unit does not match the verified reservation must be dropped: {}",
            String::from_utf8_lossy(&log)
        );
        write_swap_reading(&w, 0, 0, 0.0);
        let mut waiter = FakeWaiter::new();
        eng.run_once(&mut waiter, false);
        assert!(
            units.kill_calls().is_empty(),
            "nothing may be signalled: {:?}",
            units.kill_calls()
        );
        let events = requeue::read_stop_events(&w.state.join("stops.jsonl"));
        assert_eq!(events.len(), 1, "no resume event: {events:?}");
        let text = String::from_utf8_lossy(&log);
        assert!(
            text.contains(&format!("dropped recovered pause of {wrong}")),
            "{text}"
        );
    }

    #[test]
    fn resume_with_drifted_unit_is_dropped_without_signal() {
        // Even if a stored PausedInfo's unit no longer matches the
        // reservation the resume path verifies, resume must drop it
        // without signalling the unverified unit.
        let (w, r) = one_builder_world("resume-unit-drift");
        meminfo(&w, 512 * 1024);
        let wrong = reservations::unit_for(&"e".repeat(32));
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        units.set(&wrong, w.facts_for(&r));
        let watcher = pause_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let (mut eng, _clock) = guard_engine(&w, &watcher, &units, &mut log);
        eng.paused.insert(
            r.id.clone(),
            PausedInfo {
                unit: wrong.clone(),
                ts: Instant::now(),
                work_id: r.work_id.clone(),
                class: r.class.clone(),
                repo: r.repo.clone(),
                committed_kib: 111,
            },
        );
        let table = eng.load();
        eng.resume_paused(&table, &snap_now(0.0));
        assert!(
            units.kill_calls().is_empty(),
            "an unverified unit must never be signalled: {:?}",
            units.kill_calls()
        );
        assert!(
            !eng.paused.contains_key(&r.id),
            "the drifted entry is dropped"
        );
    }

    #[test]
    fn default_mode_never_stops_over_reservation_across_wakes_and_once() {
        let w = World::new("default-no-over-stop");
        let gib = 1024u64 * 1024;
        // Stale on-disk reservation with stop_kib > 0 AND one with stop_kib = 0,
        // both at 2x peak (4 GiB committed vs 2 GiB peak).
        let id_stale = "1".repeat(32);
        let id_zero = "2".repeat(32);
        let (cg_stale, ino_stale, dir_stale) = w.make_scope(&id_stale, 4 * gib * 1024);
        let (cg_zero, ino_zero, dir_zero) = w.make_scope(&id_zero, 4 * gib * 1024);
        let mut r_stale = w.armed(
            &id_stale,
            "builder",
            2 * gib,
            3 * gib,
            &cg_stale,
            ino_stale,
            "inv-stale",
        );
        r_stale.work_id = Some("over-default-stale".to_string());
        let mut r_zero = w.armed(
            &id_zero,
            "builder",
            2 * gib,
            0,
            &cg_zero,
            ino_zero,
            "inv-zero",
        );
        r_zero.work_id = Some("over-default-zero".to_string());
        w.save(vec![r_stale.clone(), r_zero.clone()]);
        let mut units = FakeUnits::new();
        units.set(&r_stale.unit, w.facts_for(&r_stale));
        units.set(&r_zero.unit, w.facts_for(&r_zero));

        let watcher = w.watcher(false);
        assert!(!watcher.settings.stop_over_reservation);
        let mut log: Vec<u8> = Vec::new();
        let mut waiter = FakeWaiter::new();
        let mk_ev = |path: PathBuf| Event {
            path,
            modify: true,
            ignored: false,
            create: false,
            moved_to: false,
            delete: false,
            close_write: false,
            pressure: false,
        };
        waiter.push(vec![mk_ev(dir_stale.join("memory.events"))]);
        waiter.push(vec![mk_ev(dir_stale.join("memory.events"))]);
        waiter.push(vec![mk_ev(dir_zero.join("memory.events"))]);
        waiter.push(vec![mk_ev(w.state.join("reservations.json"))]);
        waiter.push(vec![mk_ev(dir_stale.join("memory.events"))]);

        let mut eng = Engine::new(&watcher, &units, &mut log);
        eng.run_loop_inner(&mut waiter, Some(5)).expect("loop");
        assert!(units.kill_calls().is_empty(), "{:?}", units.kill_calls());
        assert!(eng.over.is_empty(), "{:?}", eng.over);
        assert!(eng.confirm_at.is_empty(), "{:?}", eng.confirm_at);
        assert!(!w.state.join("stops.jsonl").exists());
        assert!(!w.state.join("stops.log").exists());
        assert!(!w.state.join("requeue.json").exists());

        // --once --confirm-now and direct evaluate_all also do nothing for size.
        let mut waiter2 = FakeWaiter::new();
        eng.run_once(&mut waiter2, true);
        let table = eng.load();
        eng.evaluate_all(&table, true, &mut waiter2);
        assert!(units.kill_calls().is_empty(), "{:?}", units.kill_calls());
        assert!(eng.over.is_empty(), "{:?}", eng.over);
        assert!(eng.confirm_at.is_empty(), "{:?}", eng.confirm_at);
        assert!(!w.state.join("stops.jsonl").exists());
        assert!(!w.state.join("stops.log").exists());
        assert!(!w.state.join("requeue.json").exists());
    }

    #[test]
    fn opt_in_mode_stops_over_reservation_with_event_peak_and_requeue() {
        let w = World::new("optin-over-stop");
        let gib = 1024u64 * 1024;
        let id = "3".repeat(32);
        let (cg, ino, _dir) = w.make_scope(&id, 4 * gib * 1024);
        let mut r = w.armed(&id, "builder", 2 * gib, 3 * gib, &cg, ino, "inv-optin");
        r.work_id = Some("over-optin-1".to_string());
        w.save(vec![r.clone()]);
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        let watcher = w.opt_in_watcher(false);
        let mut log: Vec<u8> = Vec::new();
        let mut waiter = FakeWaiter::new();
        let mut eng = Engine::new(&watcher, &units, &mut log);
        eng.run_once(&mut waiter, true);

        let kills = units.kill_calls();
        assert_eq!(kills.len(), 2, "{kills:?}");
        assert_eq!(kills[0].1, Signal::Term);
        assert_eq!(kills[1].1, Signal::Kill);
        let events = requeue::read_stop_events(&w.state.join("stops.jsonl"));
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].why, StopReason::OverReservation);
        assert_eq!(events[0].work_id.as_deref(), Some("over-optin-1"));
        assert!(events[0].requeued && !events[0].restart_blocked);
        let recorded_peaks = peaks::load(&w.state);
        assert_eq!(
            recorded_peaks.classes["builder"].peaks_kib,
            vec![4 * gib],
            "{recorded_peaks:?}"
        );
        let marks = requeue::peek_requeue(&w.state);
        assert_eq!(marks.len(), 1, "{marks:?}");
        assert_eq!(marks[0].work_id, "over-optin-1");
        assert_eq!(marks[0].status, requeue::RequeueStatus::Requeued);
    }

    #[test]
    fn default_mode_pids_ceiling_still_stops_at_once() {
        let w = World::new("default-pids-ceiling");
        let gib = 1024u64 * 1024;
        let id = "4".repeat(32);
        let (cg, ino, dir) = w.make_scope(&id, gib * 1024);
        std::fs::write(dir.join("pids.events"), "max 1\n").expect("w");
        std::fs::write(dir.join("pids.current"), "2501\n").expect("w");
        std::fs::write(dir.join("pids.max"), "2500\n").expect("w");
        let mut r = w.armed(&id, "builder", 2 * gib, 0, &cg, ino, "inv-ceil");
        r.tasks_max = 2500;
        r.work_id = Some("ceil-default-1".to_string());
        w.save(vec![r.clone()]);
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        let watcher = w.watcher(false);
        assert!(!watcher.settings.stop_over_reservation);
        let mut log: Vec<u8> = Vec::new();
        let mut waiter = FakeWaiter::new();
        let mut eng = Engine::new(&watcher, &units, &mut log);
        eng.run_once(&mut waiter, false);

        let kills = units.kill_calls();
        assert_eq!(kills.len(), 2, "{kills:?}");
        assert_eq!(kills[0].1, Signal::Term);
        assert_eq!(kills[1].1, Signal::Kill);
        let events = requeue::read_stop_events(&w.state.join("stops.jsonl"));
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].why, StopReason::PidsCeiling);
        assert_eq!(events[0].work_id.as_deref(), Some("ceil-default-1"));
    }

    #[test]
    fn quiet_swap_does_nothing_in_both_default_and_opt_in_modes() {
        for (name, opt_in) in [("quiet-default", false), ("quiet-optin", true)] {
            let w = World::new(name);
            meminfo(&w, 512 * 1024);
            let gib = 1024u64 * 1024;
            let id = "5".repeat(32);
            let (cg, ino, _) = w.make_scope(&id, gib * 1024);
            let r = w.armed(&id, "builder", 2 * gib, 3 * gib, &cg, ino, "inv");
            w.save(vec![r.clone()]);
            write_swap_reading(&w, 1000, 1000, 0.0);
            let mut units = FakeUnits::new();
            units.set(&r.unit, w.facts_for(&r));
            let mut watcher = pressure_watcher(&w, false);
            watcher.settings.guard_swapin_gate_per_s = 1000.0;
            watcher.settings.guard_swapin_window_s = 60;
            watcher.settings.guard_resume_swapin_per_s = 100.0;
            watcher.settings.stop_over_reservation = opt_in;
            let mut log: Vec<u8> = Vec::new();
            let mut waiter = FakeWaiter::new();
            waiter.push(vec![Event::pressure(w.proc_root.join("pressure/memory"))]);
            let mut eng = Engine::new(&watcher, &units, &mut log);
            eng.run_loop_inner(&mut waiter, Some(1)).expect("loop");
            assert!(
                units.kill_calls().is_empty(),
                "{name}: {:?}",
                units.kill_calls()
            );
            assert!(
                !w.state.join("stops.jsonl").exists(),
                "{name}: quiet swap writes no event"
            );
        }
    }

    #[test]
    fn unreadable_stops_events_file_logs_startup_line_and_starts_empty() {
        // An existing but unreadable stops file (here: a directory) must
        // log the startup line like a missing one, not silently recover
        // nothing.
        let (w, r) = one_builder_world("recover-unreadable-events");
        meminfo(&w, 512 * 1024);
        std::fs::create_dir_all(w.state.join("stops.jsonl")).expect("mkdir stops.jsonl");
        let mut units = FakeUnits::new();
        units.set(&r.unit, w.facts_for(&r));
        let watcher = pause_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let (eng, _clock) = guard_engine(&w, &watcher, &units, &mut log);
        assert!(
            eng.paused.is_empty(),
            "nothing recovered from an unreadable file"
        );
        let text = String::from_utf8_lossy(&log);
        assert!(
            text.contains("cannot read stops events file"),
            "the unreadable file is logged at startup:\n{text}"
        );
    }

    #[test]
    fn default_mode_pauses_armed_compile_scope_with_zero_stop_kib() {
        let w = World::new("default-pause-compile");
        meminfo(&w, 512 * 1024);
        let gib = 1024u64 * 1024;
        let id = "a".repeat(32);
        let (cg, ino, _) = w.make_scope(&id, gib * 1024);
        let mut rc = w.armed(&id, "compile", 4 * gib, 0, &cg, ino, "inv-c");
        rc.armed_at = Some(5000);
        rc.work_id = Some("compile-1".to_string());
        w.save(vec![rc.clone()]);
        let mut units = FakeUnits::new();
        units.set(&rc.unit, w.facts_for(&rc));
        let watcher = pause_watcher(&w, false);
        assert!(!watcher.settings.stop_over_reservation);
        let mut log: Vec<u8> = Vec::new();
        let (mut eng, clock) = guard_engine(&w, &watcher, &units, &mut log);
        let table = eng.load();
        write_swap_reading(&w, 0, 0, 5.0);
        eng.guard_pass(&table);
        clock.advance(50);
        write_swap_reading(&w, 60_000, 0, 5.0);
        eng.guard_pass(&table);
        clock.advance(10);
        write_swap_reading(&w, 72_000, 0, 5.0);
        eng.guard_pass(&table);
        assert_eq!(
            units.kill_calls(),
            vec![(rc.unit.clone(), Signal::Stop)],
            "{:?}",
            units.kill_calls()
        );
        assert!(eng.paused.contains_key(&rc.id));
        let events = requeue::read_stop_events(&w.state.join("stops.jsonl"));
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].why, StopReason::PausedActiveSwap);
        assert_eq!(events[0].id, rc.id);
        assert_eq!(events[0].class, "compile");
        assert!(!events[0].requeued && !events[0].restart_blocked);
        assert!(requeue::peek_requeue(&w.state).is_empty());
        let left = reservations::peek_reservations(&w.state, "boot-test");
        assert_eq!(left.items.len(), 1);
        assert_eq!(left.items[0].state, ResState::Armed);
    }

    #[test]
    fn youngest_compile_over_older_builder_pauses_compile_only() {
        let w = World::new("youngest-compile-wins");
        meminfo(&w, 512 * 1024);
        let gib = 1024u64 * 1024;
        let (cg_b, ino_b, _) = w.make_scope(&"a".repeat(32), gib * 1024);
        let (cg_c, ino_c, _) = w.make_scope(&"b".repeat(32), gib * 1024);
        let mut rb = w.armed(
            &"a".repeat(32),
            "builder",
            2 * gib,
            3 * gib,
            &cg_b,
            ino_b,
            "inv-b",
        );
        rb.armed_at = Some(1000);
        let mut rc = w.armed(
            &"b".repeat(32),
            "compile",
            4 * gib,
            0,
            &cg_c,
            ino_c,
            "inv-c",
        );
        rc.armed_at = Some(2000);
        w.save(vec![rb.clone(), rc.clone()]);
        let mut units = FakeUnits::new();
        units.set(&rb.unit, w.facts_for(&rb));
        units.set(&rc.unit, w.facts_for(&rc));
        let watcher = pause_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let (mut eng, clock) = guard_engine(&w, &watcher, &units, &mut log);
        let table = eng.load();
        write_swap_reading(&w, 0, 0, 5.0);
        eng.guard_pass(&table);
        clock.advance(50);
        write_swap_reading(&w, 60_000, 0, 5.0);
        eng.guard_pass(&table);
        clock.advance(10);
        write_swap_reading(&w, 72_000, 0, 5.0);
        eng.guard_pass(&table);
        assert_eq!(units.kill_calls(), vec![(rc.unit.clone(), Signal::Stop)]);
        assert!(eng.paused.contains_key(&rc.id));
        assert!(!eng.paused.contains_key(&rb.id));
    }

    #[test]
    fn unverifiable_youngest_logs_not_stopping_skips_to_verified_and_arms_cooldown_once() {
        for (name, young_class, old_class, old_stop) in [
            (
                "unverif-compile-young",
                "compile",
                "builder",
                3 * 1024 * 1024,
            ),
            ("unverif-builder-young", "builder", "compile", 0),
        ] {
            let w = World::new(name);
            meminfo(&w, 512 * 1024);
            let gib = 1024u64 * 1024;
            let (cg_old, ino_old, _) = w.make_scope(&"a".repeat(32), gib * 1024);
            let (cg_young, ino_young, _) = w.make_scope(&"b".repeat(32), gib * 1024);
            let mut r_old = w.armed(
                &"a".repeat(32),
                old_class,
                2 * gib,
                old_stop,
                &cg_old,
                ino_old,
                "inv-old",
            );
            r_old.armed_at = Some(1000);
            let mut r_young = w.armed(
                &"b".repeat(32),
                young_class,
                2 * gib,
                0,
                &cg_young,
                ino_young,
                "inv-young",
            );
            r_young.armed_at = Some(2000);
            w.save(vec![r_old.clone(), r_young.clone()]);
            let mut units = FakeUnits::new();
            units.set(&r_old.unit, w.facts_for(&r_old)); // young deliberately has no facts
            let watcher = pause_watcher(&w, false);
            let mut log: Vec<u8> = Vec::new();
            let (mut eng, clock) = guard_engine(&w, &watcher, &units, &mut log);
            let table = eng.load();
            write_swap_reading(&w, 0, 0, 5.0);
            eng.guard_pass(&table);
            clock.advance(50);
            write_swap_reading(&w, 60_000, 0, 5.0);
            eng.guard_pass(&table);
            clock.advance(10);
            write_swap_reading(&w, 72_000, 0, 5.0);
            eng.guard_pass(&table);
            assert_eq!(
                units.kill_calls(),
                vec![(r_old.unit.clone(), Signal::Stop)],
                "{name}: {:?}",
                units.kill_calls()
            );
            assert!(eng.last_pause_at.is_some(), "{name}: cooldown armed");
            let first_pause_at = eng.last_pause_at;
            // Inside cooldown: next wake pauses nothing and leaves last_pause_at unchanged.
            clock.advance(30);
            write_swap_reading(&w, 108_000, 0, 5.0);
            eng.guard_pass(&table);
            assert_eq!(units.kill_calls().len(), 1, "{name}");
            assert_eq!(eng.last_pause_at, first_pause_at, "{name}");
            let text = String::from_utf8_lossy(&log).into_owned();
            let not_stopping_lines: Vec<&str> = text
                .lines()
                .filter(|l| l.contains(&format!("not stopping {}", r_young.id)))
                .collect();
            assert_eq!(
                not_stopping_lines.len(),
                1,
                "{name}: expected one not stopping line for unverifiable youngest:\n{text}"
            );
        }
    }

    #[test]
    fn paused_and_pending_kills_compile_scopes_excluded_and_cooldown_holds() {
        let w = World::new("excluded-compile-cooldown");
        meminfo(&w, 512 * 1024);
        let gib = 1024u64 * 1024;
        let (cg_a, ino_a, _) = w.make_scope(&"a".repeat(32), gib * 1024);
        let (cg_b, ino_b, _) = w.make_scope(&"b".repeat(32), gib * 1024);
        let (cg_c, ino_c, _) = w.make_scope(&"c".repeat(32), gib * 1024);
        let mut ra = w.armed(
            &"a".repeat(32),
            "compile",
            4 * gib,
            0,
            &cg_a,
            ino_a,
            "inv-a",
        );
        ra.armed_at = Some(1000);
        let mut rb = w.armed(
            &"b".repeat(32),
            "compile",
            4 * gib,
            0,
            &cg_b,
            ino_b,
            "inv-b",
        );
        rb.armed_at = Some(2000);
        let mut rc = w.armed(
            &"c".repeat(32),
            "compile",
            4 * gib,
            0,
            &cg_c,
            ino_c,
            "inv-c",
        );
        rc.armed_at = Some(3000);
        w.save(vec![ra.clone(), rb.clone(), rc.clone()]);
        let mut units = FakeUnits::new();
        units.set(&ra.unit, w.facts_for(&ra));
        units.set(&rb.unit, w.facts_for(&rb));
        units.set(&rc.unit, w.facts_for(&rc));
        let watcher = pause_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let (mut eng, clock) = guard_engine(&w, &watcher, &units, &mut log);
        let now = eng.now();
        // Mark rc as pending_kills and rb as already paused.
        eng.pending_kills.push(PendingKill {
            res: rc.clone(),
            usage_kib: 0,
            samples: 1,
            deadline: now + Duration::from_secs(60),
        });
        eng.paused.insert(
            rb.id.clone(),
            PausedInfo {
                unit: rb.unit.clone(),
                ts: now,
                work_id: None,
                class: "compile".to_string(),
                repo: None,
                committed_kib: 0,
            },
        );
        let table = eng.load();
        write_swap_reading(&w, 0, 0, 5.0);
        eng.guard_pass(&table);
        clock.advance(50);
        write_swap_reading(&w, 60_000, 0, 5.0);
        eng.guard_pass(&table);
        clock.advance(10);
        write_swap_reading(&w, 72_000, 0, 5.0);
        eng.guard_pass(&table);
        assert_eq!(units.kill_calls(), vec![(ra.unit.clone(), Signal::Stop)]);
        // Second wake inside cooldown pauses nothing more.
        clock.advance(30);
        write_swap_reading(&w, 108_000, 0, 5.0);
        eng.guard_pass(&table);
        assert_eq!(units.kill_calls().len(), 1);
    }

    #[test]
    fn quiet_swap_resumes_paused_compile_scope_and_recovers_across_restart() {
        let w = World::new("resume-recover-compile");
        meminfo(&w, 512 * 1024);
        let gib = 1024u64 * 1024;
        let (cg, ino, _) = w.make_scope(&"a".repeat(32), gib * 1024);
        let mut rc = w.armed(&"a".repeat(32), "compile", 4 * gib, 0, &cg, ino, "inv-c");
        rc.armed_at = Some(1000);
        w.save(vec![rc.clone()]);
        let mut units = FakeUnits::new();
        units.set(&rc.unit, w.facts_for(&rc));
        let watcher = pause_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let (mut eng, clock) = guard_engine(&w, &watcher, &units, &mut log);
        let table = eng.load();
        write_swap_reading(&w, 0, 0, 5.0);
        eng.guard_pass(&table);
        clock.advance(50);
        write_swap_reading(&w, 60_000, 0, 5.0);
        eng.guard_pass(&table);
        assert_eq!(units.kill_calls(), vec![(rc.unit.clone(), Signal::Stop)]);
        // Quiet swap resumes it.
        clock.advance(50);
        write_swap_reading(&w, 60_010, 0, 0.0);
        eng.guard_pass(&table);
        assert_eq!(
            units.kill_calls(),
            vec![
                (rc.unit.clone(), Signal::Stop),
                (rc.unit.clone(), Signal::Cont),
            ]
        );
        let events = requeue::read_stop_events(&w.state.join("stops.jsonl"));
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].why, StopReason::ResumedSwapQuiet);

        // Recovered-pause path: pause again, then construct a fresh Engine over
        // the same state dir and verify quiet swap resumes the recovered compile scope.
        clock.advance(100);
        write_swap_reading(&w, 60_010, 0, 5.0);
        eng.guard_pass(&table);
        clock.advance(50);
        write_swap_reading(&w, 120_010, 0, 5.0);
        eng.guard_pass(&table);
        assert_eq!(units.kill_calls().len(), 3);

        let mut units2 = FakeUnits::new();
        units2.set(&rc.unit, w.facts_for(&rc));
        let mut log2: Vec<u8> = Vec::new();
        let (mut eng2, _clock2) = guard_engine(&w, &watcher, &units2, &mut log2);
        assert!(eng2.paused.contains_key(&rc.id));
        write_swap_reading(&w, 120_010, 0, 0.0);
        let mut waiter = FakeWaiter::new();
        eng2.run_once(&mut waiter, false);
        assert_eq!(units2.kill_calls(), vec![(rc.unit.clone(), Signal::Cont)]);
        assert!(!eng2.paused.contains_key(&rc.id));
    }

    #[test]
    fn select_pause_candidate_matches_engine_including_zero_stop_kib() {
        let w = World::new("pause-parity");
        meminfo(&w, 512 * 1024);
        let gib = 1024u64 * 1024;
        let (cg_a, ino_a, _) = w.make_scope(&"a".repeat(32), gib * 1024);
        let (cg_b, ino_b, _) = w.make_scope(&"b".repeat(32), gib * 1024);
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
            "compile",
            4 * gib,
            0,
            &cg_b,
            ino_b,
            "inv-b",
        );
        rb.armed_at = Some(2000);
        let mut pending = w.armed(&"c".repeat(32), "check", 2 * gib, 0, "/x", 1, "inv-c");
        pending.state = ResState::Pending;
        pending.armed_at = Some(9000);
        let table = vec![ra.clone(), rb.clone(), pending];
        w.save(table.clone());

        let none = std::collections::HashSet::new();
        assert_eq!(select_pause_candidate(&[], &none, &none), None);
        let pure_pick = select_pause_candidate(&table, &none, &none)
            .map(|r| r.id.clone())
            .expect("pure candidate");

        let mut units = FakeUnits::new();
        units.set(&ra.unit, w.facts_for(&ra));
        units.set(&rb.unit, w.facts_for(&rb));
        let watcher = pause_watcher(&w, false);
        let mut log: Vec<u8> = Vec::new();
        let (mut eng, _clock) = guard_engine(&w, &watcher, &units, &mut log);
        let snap = snap_now(5.0);
        let now = eng.now();
        let paused = eng.pause_youngest_verified(&table, 1500.0, &snap, now);
        assert!(paused);
        let engine_picks: Vec<String> = eng.paused.keys().cloned().collect();
        assert_eq!(engine_picks, vec![pure_pick.clone()]);
        assert_eq!(pure_pick, rb.id);
    }

    #[test]
    fn dry_run_and_cold_once_with_compile_scope() {
        let w = World::new("dry-once-compile");
        meminfo(&w, 512 * 1024);
        let gib = 1024u64 * 1024;
        let (cg, ino, _) = w.make_scope(&"a".repeat(32), gib * 1024);
        let mut rc = w.armed(&"a".repeat(32), "compile", 4 * gib, 0, &cg, ino, "inv-c");
        rc.armed_at = Some(1000);
        w.save(vec![rc.clone()]);
        let mut units = FakeUnits::new();
        units.set(&rc.unit, w.facts_for(&rc));

        // Cold --once pauses nothing.
        let watcher_real = pause_watcher(&w, false);
        let mut log_once: Vec<u8> = Vec::new();
        let (mut eng_once, _) = guard_engine(&w, &watcher_real, &units, &mut log_once);
        write_swap_reading(&w, 72_000, 0, 5.0);
        let mut waiter = FakeWaiter::new();
        eng_once.run_once(&mut waiter, false);
        assert!(units.kill_calls().is_empty());
        assert!(!w.state.join("stops.jsonl").exists());

        // Dry-run sustained active swap logs would pause, signals nothing, writes no event.
        let watcher_dry = pause_watcher(&w, true);
        let mut log_dry: Vec<u8> = Vec::new();
        let (mut eng_dry, clock_dry) = guard_engine(&w, &watcher_dry, &units, &mut log_dry);
        let table = eng_dry.load();
        write_swap_reading(&w, 0, 0, 5.0);
        eng_dry.guard_pass(&table);
        clock_dry.advance(50);
        write_swap_reading(&w, 60_000, 0, 5.0);
        eng_dry.guard_pass(&table);
        assert!(units.kill_calls().is_empty());
        assert!(!w.state.join("stops.jsonl").exists());
        assert!(eng_dry.paused.is_empty());
        let dry_text = String::from_utf8_lossy(&log_dry);
        assert!(
            dry_text.contains(&format!("would pause {}", rc.unit)),
            "{dry_text}"
        );
    }
}
