//! `cida run`: the single self-regulating dispatcher loop.
//!
//! On every job completion event and at least once a second, the dispatcher:
//! 1. Reconciles expired/dead leases and missing successors in the durable ledger.
//! 2. Samples host/cgroup memory, PSI `full`, swap-out/in, and `/proc/stat` CPU via `SensorSampler`.
//! 3. Records outcomes and measured cgroup peaks atomically for finished jobs (creating successors).
//! 4. Enforces execution timeouts and renews active leases.
//! 5. Commissions initial attempts for ready slices.
//! 6. Repeatedly starts every ready item that fits the section-3 admission rule (serializing only
//!    per-repository `Landing` publications; running attempts/reviews/checks side by side).
//! 7. Records a hold line for every ready item not started, and raises an engine fault if any
//!    fitting ready item stays unstarted for 5 seconds.

pub mod cli;
pub mod config;
pub mod holds;

use crate::admit::peaks;
use crate::admit::probe::{SensorReading, SensorSampler};
use crate::admit::reservations::{self, now_epoch};
use crate::admit::{decide_dispatch, stop_kib_for, DispatchAdmissionRule, PeakSource, Settings};
use crate::dispatch::config::{
    expand_command, item_env_vars, read_result_file, resolve_execution_outcome, ExecutorConfig,
    KindExecutor,
};
use crate::dispatch::holds::{
    EngineFaultEvent, FittingUnstarted, HoldEntry, HoldStore, ReasonClassTracker, SelfCheckTracker,
};
use crate::ledger::model::{ItemKind, ItemState, LedgerError, Outcome, WorkItem};
use crate::ledger::{measured_peak_for, Ledger};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Runtime options for [`Dispatcher`].
#[derive(Debug, Clone)]
pub struct DispatchOptions {
    pub config: ExecutorConfig,
    pub ledger_dir: PathBuf,
    pub state_dir: PathBuf,
    pub proc_root: PathBuf,
    pub cgroup_root: PathBuf,
    pub systemd_run: String,
    pub systemctl: String,
    pub current_exe: PathBuf,
    /// When `true` (default), every job runs inside its own `systemd-run --user --scope` with
    /// `TasksMax` and cgroup `memory.peak` measurement via `cida admit enter`. Set `false` only
    /// for explicit unscoped test runs (`--no-systemd`).
    pub use_systemd: bool,
    pub admit_settings: Settings,
    /// Exit cleanly when there are no active jobs and no ready/running/commissionable items left.
    pub until_idle: bool,
    /// Stop cleanly after at most `max_ticks` dispatch ticks (useful for tests).
    pub max_ticks: Option<u64>,
    /// Override `config.defaults.tick_ms` when set.
    pub tick_override_ms: Option<u64>,
    /// Lease holder prefix (defaults to `cida-run-<pid>`).
    pub holder_prefix: String,
    /// Test seam: simulate a dispatcher stall where fitting ready items are not started,
    /// allowing end-to-end verification of the 5-second self-check engine fault.
    pub test_stall_ready: bool,
}

impl DispatchOptions {
    pub fn tick_duration(&self) -> Duration {
        let ms = self
            .tick_override_ms
            .unwrap_or(self.config.defaults.tick_ms)
            .max(10);
        Duration::from_millis(ms)
    }
}

/// Summary counters returned when [`Dispatcher::run`] exits.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DispatchStats {
    pub ticks: u64,
    pub started: u64,
    pub completed: u64,
    pub timed_out: u64,
    pub faults: u64,
}

struct RunningJob {
    item_id: String,
    kind: ItemKind,
    repo: String,
    holder: String,
    reservation_id: String,
    unit: String,
    result_file: PathBuf,
    peak_file: PathBuf,
    started_at_mono: Instant,
    last_renewed_epoch: i64,
    timeout: Option<Duration>,
    kill_flag: Arc<AtomicBool>,
    timed_out_flag: Arc<AtomicBool>,
    watcher: Option<JoinHandle<()>>,
}

struct JobCompletion {
    item_id: String,
    exit_code: i32,
    timed_out: bool,
    vm_hwm_kib: Option<u64>,
    wait_error: Option<String>,
}

/// Single-process dispatcher loop owning sensors, holds, publication serialization, leases, and
/// child execution.
pub struct Dispatcher {
    opts: DispatchOptions,
    ledger: Ledger,
    sampler: SensorSampler,
    rule: DispatchAdmissionRule,
    holds: HoldStore,
    self_check: SelfCheckTracker,
    reason_tracker: ReasonClassTracker,
    boot_id: String,
    owner_uid: u32,
    active_jobs: BTreeMap<String, RunningJob>,
    active_publications: HashMap<String, String>,
    run_seq: u64,
    stats: DispatchStats,
    /// Optional external stop flag (e.g. signal handler or test harness).
    stop_flag: Arc<AtomicBool>,
}

impl Dispatcher {
    pub fn new(opts: DispatchOptions) -> Self {
        // The ledger uses the real `/proc` for OS process liveness during lease reconciliation,
        // even when `--proc-root` points at synthetic sensor files for memory/PSI/vmstat tests.
        let ledger = Ledger::open(&opts.ledger_dir);
        let sampler = SensorSampler::new(
            &opts.proc_root,
            &opts.cgroup_root,
            opts.config.defaults.sampler_config(),
        );
        let rule = opts.config.defaults.admission_rule();
        let holds = HoldStore::new(&opts.state_dir);
        let self_check = SelfCheckTracker::new(opts.config.defaults.stall_fault_secs);
        let reason_tracker = ReasonClassTracker::new(
            opts.config.defaults.reason_class_fault_threshold,
            opts.config.defaults.reason_class_window_secs,
        );
        let boot_id = reservations::current_boot_id(&opts.proc_root);
        let owner_uid = reservations::self_uid(&opts.proc_root);
        Dispatcher {
            opts,
            ledger,
            sampler,
            rule,
            holds,
            self_check,
            reason_tracker,
            boot_id,
            owner_uid,
            active_jobs: BTreeMap::new(),
            active_publications: HashMap::new(),
            run_seq: 0,
            stats: DispatchStats::default(),
            stop_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn with_clock(mut self, now: Box<dyn Fn() -> Instant + Send + Sync>) -> Self {
        self.sampler = SensorSampler::with_clock(
            &self.opts.proc_root,
            &self.opts.cgroup_root,
            self.opts.config.defaults.sampler_config(),
            now,
        );
        self
    }

    pub fn stop_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stop_flag)
    }

    /// Run the dispatcher loop until `stop_flag` is set, `--until-idle` drains all work,
    /// or `--max-ticks` is reached.
    pub fn run(&mut self) -> Result<DispatchStats, String> {
        fs::create_dir_all(&self.opts.state_dir).map_err(|e| {
            format!(
                "cannot create dispatch state dir {}: {e}",
                self.opts.state_dir.display()
            )
        })?;
        fs::create_dir_all(self.opts.state_dir.join("results"))
            .map_err(|e| format!("cannot create results dir: {e}"))?;
        fs::create_dir_all(self.opts.state_dir.join("peaks"))
            .map_err(|e| format!("cannot create peaks dir: {e}"))?;
        fs::create_dir_all(self.opts.state_dir.join("logs"))
            .map_err(|e| format!("cannot create logs dir: {e}"))?;

        let _instance_lock = acquire_dispatch_lock(&self.opts.state_dir)?;

        // Initial startup reconciliation: recover expired/dead leases, missing successors, and
        // released dependents before taking the first dispatch step.
        let now = now_epoch();
        let _ = self.ledger.reconcile(now);

        let (tx, rx) = mpsc::channel::<JobCompletion>();
        let tick_dur = self.opts.tick_duration();
        let mut next_tick = Instant::now();

        loop {
            if self.stop_flag.load(Ordering::Acquire) {
                break;
            }

            // 1. Drain any completions already queued.
            let mut had_completion = false;
            while let Ok(done) = rx.try_recv() {
                self.handle_completion(done);
                had_completion = true;
            }

            // 2. Run a dispatch pass on every completion event and at least once per tick.
            let now_mono = Instant::now();
            if had_completion || now_mono >= next_tick {
                let tick_now = now_epoch();
                self.stats.ticks += 1;

                // Enforce timeouts and renew active leases.
                self.check_timeouts_and_renew(tick_now);

                // Periodic reconciliation (recovers externally expired leases / released prereqs).
                let _ = self.ledger.reconcile(tick_now);

                // Sample sensors once and dispatch every ready item that fits.
                self.dispatch_pass(tick_now, &tx);

                next_tick = Instant::now() + tick_dur;

                if let Some(max) = self.opts.max_ticks {
                    if self.stats.ticks >= max {
                        break;
                    }
                }
                if self.opts.until_idle && self.is_idle() {
                    break;
                }
            }

            // 3. Sleep until the next completion event OR the next 1-second tick.
            let wait_for = next_tick.saturating_duration_since(Instant::now());
            match rx.recv_timeout(wait_for) {
                Ok(done) => {
                    self.handle_completion(done);
                    // Drain any sibling completions that arrived together, then loop immediately
                    // to dispatch newly-ready successors without waiting for the 1s tick.
                    while let Ok(more) = rx.try_recv() {
                        self.handle_completion(more);
                    }
                    let wake_now = now_epoch();
                    self.check_timeouts_and_renew(wake_now);
                    let _ = self.ledger.reconcile(wake_now);
                    self.dispatch_pass(wake_now, &tx);
                    if self.opts.until_idle && self.is_idle() {
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }

        self.shutdown_active_jobs(&rx);
        Ok(self.stats.clone())
    }

    /// True when no jobs are running and the ledger has no `Running` or dispatchable `Ready`
    /// items (excluding items that have no configured executor, e.g. bare `Order` containers).
    fn is_idle(&self) -> bool {
        if !self.active_jobs.is_empty() {
            return false;
        }
        let Ok(state) = self.ledger.snapshot() else {
            return false;
        };
        for item in state.items.values() {
            match item.state {
                ItemState::Running => return false,
                ItemState::Ready
                    if item.kind == ItemKind::Slice
                        || self.opts.config.executor_for(item.kind).is_some() =>
                {
                    return false;
                }
                _ => {}
            }
        }
        true
    }

    fn shutdown_active_jobs(&mut self, rx: &mpsc::Receiver<JobCompletion>) {
        if self.active_jobs.is_empty() {
            return;
        }
        for job in self.active_jobs.values() {
            job.kill_flag.store(true, Ordering::Release);
            if self.opts.use_systemd {
                let _ = Command::new(&self.opts.systemctl)
                    .args(["--user", "stop", &job.unit])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.active_jobs.is_empty() && Instant::now() < deadline {
            if let Ok(done) = rx.recv_timeout(Duration::from_millis(50)) {
                // Release lease & reservation cleanly on forced shutdown instead of recording failure.
                if let Some(mut job) = self.active_jobs.remove(&done.item_id) {
                    if let Some(h) = job.watcher.take() {
                        let _ = h.join();
                    }
                    if job.kind == ItemKind::Landing {
                        self.active_publications.remove(&job.repo);
                    }
                    let _ = reservations::remove_id(
                        &self.opts.state_dir,
                        &self.boot_id,
                        &job.reservation_id,
                    );
                    let _ = self
                        .ledger
                        .release_lease(&job.item_id, &job.holder, now_epoch());
                }
            }
        }
        // Clean up any stubborn handles.
        let leftover: Vec<RunningJob> = std::mem::take(&mut self.active_jobs)
            .into_values()
            .collect();
        for mut job in leftover {
            if let Some(h) = job.watcher.take() {
                let _ = h.join();
            }
            if job.kind == ItemKind::Landing {
                self.active_publications.remove(&job.repo);
            }
            let _ =
                reservations::remove_id(&self.opts.state_dir, &self.boot_id, &job.reservation_id);
            let _ = self
                .ledger
                .release_lease(&job.item_id, &job.holder, now_epoch());
        }
    }

    fn check_timeouts_and_renew(&mut self, now: i64) {
        let renew_every = self.opts.config.defaults.lease_renew_secs.max(1);
        let ttl = self.opts.config.defaults.lease_ttl_secs.max(1);

        for job in self.active_jobs.values_mut() {
            if let Some(timeout) = job.timeout {
                if job.started_at_mono.elapsed() >= timeout
                    && !job.timed_out_flag.swap(true, Ordering::AcqRel)
                {
                    job.kill_flag.store(true, Ordering::Release);
                    if self.opts.use_systemd {
                        let _ = Command::new(&self.opts.systemctl)
                            .args(["--user", "stop", &job.unit])
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status();
                    }
                }
            }
            if now.saturating_sub(job.last_renewed_epoch) >= renew_every
                && self
                    .ledger
                    .renew_lease(&job.item_id, &job.holder, ttl, now)
                    .is_ok()
            {
                job.last_renewed_epoch = now;
            }
        }
    }

    fn handle_completion(&mut self, done: JobCompletion) {
        let Some(mut job) = self.active_jobs.remove(&done.item_id) else {
            return;
        };
        if let Some(handle) = job.watcher.take() {
            let _ = handle.join();
        }
        if job.kind == ItemKind::Landing
            && self.active_publications.get(&job.repo) == Some(&job.item_id)
        {
            self.active_publications.remove(&job.repo);
        }
        // Always ensure reservation is removed (idempotent if `admit enter` already removed it).
        let _ = reservations::remove_id(&self.opts.state_dir, &self.boot_id, &job.reservation_id);

        let now = now_epoch();
        self.stats.completed += 1;
        if done.timed_out {
            self.stats.timed_out += 1;
        }

        // Measure peak memory: cgroup peak written by `admit enter` is authoritative; fall back to
        // result JSON `peak_kib` or `/proc/<pid>/status` VmHWM when running unscoped.
        let cgroup_peak = fs::read_to_string(&job.peak_file)
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|&k| k > 0);
        let payload_res = read_result_file(&job.result_file);
        let payload = payload_res.as_ref().ok().and_then(|o| o.as_ref());
        let peak_kib = cgroup_peak
            .or_else(|| payload.and_then(|p| p.peak_kib).filter(|&k| k > 0))
            .or_else(|| done.vm_hwm_kib.filter(|&k| k > 0));

        // Record measured peak in admit's `peaks.json` (in scoped mode `admit enter` already
        // recorded cgroup peak, so only write here when unscoped or when peak came from payload).
        if let Some(pk) = peak_kib {
            if !self.opts.use_systemd || cgroup_peak.is_none() {
                let mut peak_settings = self.opts.admit_settings.clone();
                peak_settings.peak_window = self.opts.config.defaults.peak_window;
                peak_settings.peak_margin_percent = self.opts.config.defaults.peak_margin_percent;
                let _ = peaks::record_and_save_for(
                    &self.opts.state_dir,
                    job.kind.as_str(),
                    Some(&job.repo),
                    pk,
                    &peak_settings,
                );
            }
        }

        let Ok(Some(item)) = self.ledger.get(&job.item_id) else {
            return;
        };
        let Some(exec) = self.opts.config.executor_for(job.kind) else {
            let _ = self.ledger.release_lease(&job.item_id, &job.holder, now);
            return;
        };

        let outcome = if let Some(wait_err) = done.wait_error {
            match job.kind {
                ItemKind::Attempt => Outcome::Failed {
                    class: crate::ledger::model::FailureClass::Transport,
                    reason: wait_err,
                },
                ItemKind::Review => Outcome::Invalid { reason: wait_err },
                ItemKind::Check => Outcome::Red { log: wait_err },
                ItemKind::Landing => Outcome::Refused {
                    reason: crate::ledger::model::RefusalReason::Transport,
                    log: wait_err,
                },
                _ => {
                    let _ = self.ledger.release_lease(&job.item_id, &job.holder, now);
                    return;
                }
            }
        } else if let Err(parse_err) = &payload_res {
            match job.kind {
                ItemKind::Attempt => Outcome::Failed {
                    class: crate::ledger::model::FailureClass::Build,
                    reason: parse_err.clone(),
                },
                ItemKind::Review => Outcome::Invalid {
                    reason: parse_err.clone(),
                },
                ItemKind::Check => Outcome::Red {
                    log: parse_err.clone(),
                },
                ItemKind::Landing => Outcome::Refused {
                    reason: crate::ledger::model::RefusalReason::CheckFailed,
                    log: parse_err.clone(),
                },
                _ => {
                    let _ = self.ledger.release_lease(&job.item_id, &job.holder, now);
                    return;
                }
            }
        } else {
            match resolve_execution_outcome(
                &item,
                exec,
                done.exit_code,
                done.timed_out,
                payload,
                peak_kib,
            ) {
                Ok(o) => o,
                Err(err) => {
                    eprintln!(
                        "cida run: outcome resolution error for {}: {err}",
                        job.item_id
                    );
                    let _ = self.ledger.release_lease(&job.item_id, &job.holder, now);
                    return;
                }
            }
        };

        let failure_class_info = classify_failure_reason(job.kind, &outcome);
        match self
            .ledger
            .record_outcome_with_peak(&job.item_id, outcome, peak_kib, now)
        {
            Ok(_) => {
                if let Some((reason_class, detail)) = failure_class_info {
                    if let Some(fault) = self.reason_tracker.observe(
                        &reason_class,
                        &job.item_id,
                        job.kind.as_str(),
                        &job.repo,
                        &detail,
                        now,
                    ) {
                        self.stats.faults += 1;
                        self.emit_fault(&fault);
                    }
                }
            }
            Err(
                LedgerError::SameMakerReview { .. }
                | LedgerError::SameSessionReview { .. }
                | LedgerError::ReviewedTipMismatch { .. },
            ) if job.kind == ItemKind::Review => {
                let invalid_reason =
                    "review verdict rejected by ledger guard (reviewer not independent or tip mismatch)"
                        .to_string();
                let _ = self.ledger.record_outcome_with_peak(
                    &job.item_id,
                    Outcome::Invalid {
                        reason: invalid_reason.clone(),
                    },
                    peak_kib,
                    now,
                );
                if let Some(fault) = self.reason_tracker.observe(
                    "review:invalid",
                    &job.item_id,
                    job.kind.as_str(),
                    &job.repo,
                    &invalid_reason,
                    now,
                ) {
                    self.stats.faults += 1;
                    self.emit_fault(&fault);
                }
            }
            Err(LedgerError::OrderNotComplete { .. }) if job.kind == ItemKind::Order => {
                // Order still has unlanded slices or non-empty plan: release lease so it stays
                // open until all slices land.
                let _ = self.ledger.release_lease(&job.item_id, &job.holder, now);
            }
            Err(e) => {
                eprintln!(
                    "cida run: failed to record outcome for {}: {e}",
                    job.item_id
                );
                let _ = self.ledger.release_lease(&job.item_id, &job.holder, now);
            }
        }
    }

    fn dispatch_pass(&mut self, now: i64, tx: &mpsc::Sender<JobCompletion>) {
        // 1. Commission initial attempts for any Ready Slice without a custom slice executor.
        if self.opts.config.executor_for(ItemKind::Slice).is_none() {
            if let Ok(state) = self.ledger.snapshot() {
                let ready_slices: Vec<String> = state
                    .items
                    .values()
                    .filter(|it| it.kind == ItemKind::Slice && it.state == ItemState::Ready)
                    .map(|it| it.id.clone())
                    .collect();
                for sid in ready_slices {
                    let _ = self.ledger.commission_attempt(&sid, now);
                }
            }
        }

        // 2. Sample sensors once for this pass.
        let reading_res = self.sampler.sample();

        // 3. Reload ledger snapshot to see all Ready items (including newly commissioned attempts).
        let Ok(state) = self.ledger.snapshot() else {
            return;
        };

        // Rebuild external running-landing view so publication serialization respects any running
        // landing already recorded in the ledger.
        let mut running_landings: HashMap<String, String> = self.active_publications.clone();
        for item in state.items.values() {
            if item.kind == ItemKind::Landing && item.state == ItemState::Running {
                running_landings
                    .entry(item.repo.clone())
                    .or_insert_with(|| item.id.clone());
            }
        }

        let mut ready_items: Vec<WorkItem> = state
            .items
            .values()
            .filter(|it| it.state == ItemState::Ready)
            .cloned()
            .collect();
        ready_items.sort_by(|a, b| {
            kind_priority(a.kind)
                .cmp(&kind_priority(b.kind))
                .then_with(|| a.created_at.cmp(&b.created_at))
                .then_with(|| a.id.cmp(&b.id))
        });

        let mut still_held: BTreeSet<String> = BTreeSet::new();
        let mut fitting_unstarted: Vec<FittingUnstarted> = Vec::new();
        let next_wakeup = now.saturating_add(
            ((self.opts.tick_duration().as_millis() as u64).div_ceil(1000) as i64).max(1),
        );

        let mut peak_settings = self.opts.admit_settings.clone();
        peak_settings.peak_window = self.opts.config.defaults.peak_window;
        peak_settings.peak_margin_percent = self.opts.config.defaults.peak_margin_percent;

        for item in ready_items {
            if self.active_jobs.contains_key(&item.id) {
                continue;
            }
            let Some(exec) = self.opts.config.executor_for(item.kind).cloned() else {
                // No executor configured for this kind (e.g. a passive `Order` container).
                let (free_b, res_b, psi, sw_out, sw_in) = match &reading_res {
                    Ok(r) => {
                        let peek =
                            reservations::peek_reservations(&self.opts.state_dir, &self.boot_id);
                        let rk = reservations::count_reserved_kib(
                            &peek,
                            &self.opts.admit_settings,
                            now,
                            &self.opts.cgroup_root,
                        );
                        (
                            r.headroom_kib.saturating_mul(1024),
                            rk.saturating_mul(1024),
                            r.psi_full_pct,
                            r.swapout_mib_per_s,
                            r.swapin_mib_per_s,
                        )
                    }
                    Err(_) => (0, 0, 0.0, None, None),
                };
                let _ = self.holds.record_hold(HoldEntry {
                    item: item.id.clone(),
                    kind: item.kind.as_str().to_string(),
                    repo: item.repo.clone(),
                    reason: "no_executor".to_string(),
                    since: now,
                    recorded_at: now,
                    free_bytes: free_b,
                    reservations_bytes: res_b,
                    requested_bytes: 0,
                    waiting_on: format!("executor:{}", item.kind),
                    owner: Some(self.opts.holder_prefix.clone()),
                    psi_full_pct: psi,
                    swapout_mib_per_s: sw_out,
                    swapin_mib_per_s: sw_in,
                    next_wakeup_epoch: next_wakeup,
                });
                still_held.insert(item.id.clone());
                continue;
            };

            // Publication serialization: ONLY `Landing` is serialized per repository.
            if item.kind == ItemKind::Landing {
                if let Some(holder_item) = running_landings.get(&item.repo) {
                    let (free_b, res_b, psi, sw_out, sw_in) =
                        self.sensor_hold_numbers(&reading_res, now);
                    let peak = self.resolve_item_allowance(&state, &item, &exec, &peak_settings);
                    let _ = self.holds.record_hold(HoldEntry {
                        item: item.id.clone(),
                        kind: item.kind.as_str().to_string(),
                        repo: item.repo.clone(),
                        reason: "publication_lock".to_string(),
                        since: now,
                        recorded_at: now,
                        free_bytes: free_b,
                        reservations_bytes: res_b,
                        requested_bytes: peak.kib().saturating_mul(1024),
                        waiting_on: format!("repo:{} held by {holder_item}", item.repo),
                        owner: Some(holder_item.clone()),
                        psi_full_pct: psi,
                        swapout_mib_per_s: sw_out,
                        swapin_mib_per_s: sw_in,
                        next_wakeup_epoch: next_wakeup,
                    });
                    still_held.insert(item.id.clone());
                    continue;
                }
            }

            let reading = match &reading_res {
                Ok(r) => r,
                Err(sensor_err) => {
                    let peak = self.resolve_item_allowance(&state, &item, &exec, &peak_settings);
                    let _ = self.holds.record_hold(HoldEntry {
                        item: item.id.clone(),
                        kind: item.kind.as_str().to_string(),
                        repo: item.repo.clone(),
                        reason: "sensor_unreadable".to_string(),
                        since: now,
                        recorded_at: now,
                        free_bytes: 0,
                        reservations_bytes: 0,
                        requested_bytes: peak.kib().saturating_mul(1024),
                        waiting_on: sensor_err.clone(),
                        owner: Some(self.opts.holder_prefix.clone()),
                        psi_full_pct: 0.0,
                        swapout_mib_per_s: None,
                        swapin_mib_per_s: None,
                        next_wakeup_epoch: next_wakeup,
                    });
                    still_held.insert(item.id.clone());
                    continue;
                }
            };

            let peak = self.resolve_item_allowance(&state, &item, &exec, &peak_settings);
            let tasks_max = exec
                .tasks_max
                .unwrap_or(self.opts.config.defaults.tasks_max);

            // Test seam for proving the 5-second self-check fault.
            if self.opts.test_stall_ready {
                let peek = reservations::peek_reservations(&self.opts.state_dir, &self.boot_id);
                let reserved_kib = reservations::count_reserved_kib(
                    &peek,
                    &self.opts.admit_settings,
                    now,
                    &self.opts.cgroup_root,
                );
                let dec = decide_dispatch(reading, &self.rule, peak, reserved_kib);
                if dec.allow {
                    fitting_unstarted.push(FittingUnstarted {
                        item: item.id.clone(),
                        kind: item.kind.as_str().to_string(),
                        repo: item.repo.clone(),
                        free_bytes: reading.headroom_kib.saturating_mul(1024),
                        reservations_bytes: reserved_kib.saturating_mul(1024),
                        allowance_bytes: dec.allowance_kib.saturating_mul(1024),
                        detail: "ready item fits admission but remained unstarted".to_string(),
                    });
                }
                let _ = self.holds.record_hold(HoldEntry {
                    item: item.id.clone(),
                    kind: item.kind.as_str().to_string(),
                    repo: item.repo.clone(),
                    reason: dec.reason.unwrap_or_else(|| "stalled".to_string()),
                    since: now,
                    recorded_at: now,
                    free_bytes: reading.headroom_kib.saturating_mul(1024),
                    reservations_bytes: reserved_kib.saturating_mul(1024),
                    requested_bytes: dec.allowance_kib.saturating_mul(1024),
                    waiting_on: "dispatch_stall".to_string(),
                    owner: Some(self.opts.holder_prefix.clone()),
                    psi_full_pct: reading.psi_full_pct,
                    swapout_mib_per_s: reading.swapout_mib_per_s,
                    swapin_mib_per_s: reading.swapin_mib_per_s,
                    next_wakeup_epoch: next_wakeup,
                });
                still_held.insert(item.id.clone());
                continue;
            }

            // Atomic admission decision + reservation under `reservations.lock`.
            let admit_outcome =
                reservations::with_reservations(&self.opts.state_dir, &self.boot_id, |res| {
                    let _ = reservations::prune_expired_pending(
                        res,
                        now,
                        self.opts.admit_settings.reservation_ttl_s,
                    );
                    let reserved_kib = reservations::count_reserved_kib(
                        res,
                        &self.opts.admit_settings,
                        now,
                        &self.opts.cgroup_root,
                    );
                    let decision = decide_dispatch(reading, &self.rule, peak, reserved_kib);
                    let res_id = if decision.allow {
                        let stop_kib = stop_kib_for(
                            &self.opts.admit_settings,
                            item.kind.as_str(),
                            decision.allowance_kib,
                        );
                        Some(reservations::push_pending_with_meta(
                            res,
                            item.kind.as_str(),
                            decision.allowance_kib,
                            stop_kib,
                            self.owner_uid,
                            &self.boot_id,
                            now,
                            Some(item.repo.clone()),
                            Some(item.id.clone()),
                            tasks_max,
                        ))
                    } else {
                        None
                    };
                    (decision, res_id)
                });

            let (decision, maybe_res_id) = match admit_outcome {
                Ok(pair) => pair,
                Err(lock_err) => {
                    let _ = self.holds.record_hold(HoldEntry {
                        item: item.id.clone(),
                        kind: item.kind.as_str().to_string(),
                        repo: item.repo.clone(),
                        reason: "reservation_lock_error".to_string(),
                        since: now,
                        recorded_at: now,
                        free_bytes: reading.headroom_kib.saturating_mul(1024),
                        reservations_bytes: 0,
                        requested_bytes: peak.kib().saturating_mul(1024),
                        waiting_on: lock_err,
                        owner: Some(self.opts.holder_prefix.clone()),
                        psi_full_pct: reading.psi_full_pct,
                        swapout_mib_per_s: reading.swapout_mib_per_s,
                        swapin_mib_per_s: reading.swapin_mib_per_s,
                        next_wakeup_epoch: next_wakeup,
                    });
                    still_held.insert(item.id.clone());
                    continue;
                }
            };

            let Some(res_id) = maybe_res_id else {
                // Refused by memory headroom or sustained pressure veto.
                // Continue scanning smaller ready items when refused on memory.
                let reason = decision
                    .reason
                    .clone()
                    .unwrap_or_else(|| "memory".to_string());
                let waiting_on = if reason == "pressure_veto" {
                    format!(
                        "psi_full={:.2}% swapout={:.1} MiB/s",
                        reading.psi_full_pct,
                        reading.swapout_mib_per_s.unwrap_or(0.0)
                    )
                } else {
                    format!(
                        "memory: free {} - reserved {} - want {} < floor {}",
                        reading.headroom_kib.saturating_mul(1024),
                        decision.reserved_kib.saturating_mul(1024),
                        decision.allowance_kib.saturating_mul(1024),
                        decision.floor_kib.saturating_mul(1024)
                    )
                };
                let _ = self.holds.record_hold(HoldEntry {
                    item: item.id.clone(),
                    kind: item.kind.as_str().to_string(),
                    repo: item.repo.clone(),
                    reason,
                    since: now,
                    recorded_at: now,
                    free_bytes: reading.headroom_kib.saturating_mul(1024),
                    reservations_bytes: decision.reserved_kib.saturating_mul(1024),
                    requested_bytes: decision.allowance_kib.saturating_mul(1024),
                    waiting_on,
                    owner: Some(self.opts.holder_prefix.clone()),
                    psi_full_pct: reading.psi_full_pct,
                    swapout_mib_per_s: reading.swapout_mib_per_s,
                    swapin_mib_per_s: reading.swapin_mib_per_s,
                    next_wakeup_epoch: next_wakeup,
                });
                still_held.insert(item.id.clone());
                continue;
            };

            // Admitted and reserved! Acquire ledger lease and spawn the job.
            let owning_slice = item
                .slice_id
                .as_deref()
                .and_then(|sid| state.items.get(sid));
            match self.start_admitted_job(
                &item,
                owning_slice,
                &exec,
                &res_id,
                decision.allowance_kib,
                tasks_max,
                now,
                tx,
            ) {
                Ok(()) => {
                    if item.kind == ItemKind::Landing {
                        running_landings.insert(item.repo.clone(), item.id.clone());
                    }
                    self.self_check.clear(&item.id);
                    self.stats.started += 1;
                }
                Err(start_err) => {
                    // Clean up the reservation we just created and record both a hold and a
                    // fitting-unstarted candidate for the 5-second self-check.
                    let _ = reservations::remove_id(&self.opts.state_dir, &self.boot_id, &res_id);
                    fitting_unstarted.push(FittingUnstarted {
                        item: item.id.clone(),
                        kind: item.kind.as_str().to_string(),
                        repo: item.repo.clone(),
                        free_bytes: reading.headroom_kib.saturating_mul(1024),
                        reservations_bytes: decision.reserved_kib.saturating_mul(1024),
                        allowance_bytes: decision.allowance_kib.saturating_mul(1024),
                        detail: start_err.clone(),
                    });
                    let _ = self.holds.record_hold(HoldEntry {
                        item: item.id.clone(),
                        kind: item.kind.as_str().to_string(),
                        repo: item.repo.clone(),
                        reason: "start_failed".to_string(),
                        since: now,
                        recorded_at: now,
                        free_bytes: reading.headroom_kib.saturating_mul(1024),
                        reservations_bytes: decision.reserved_kib.saturating_mul(1024),
                        requested_bytes: decision.allowance_kib.saturating_mul(1024),
                        waiting_on: start_err,
                        owner: Some(self.opts.holder_prefix.clone()),
                        psi_full_pct: reading.psi_full_pct,
                        swapout_mib_per_s: reading.swapout_mib_per_s,
                        swapin_mib_per_s: reading.swapin_mib_per_s,
                        next_wakeup_epoch: next_wakeup,
                    });
                    still_held.insert(item.id.clone());
                }
            }
        }

        // 4. Sync active holds snapshot (`holds.json`).
        let _ = self.holds.sync_active(&still_held, now);

        // 5. Self-check: any fitting ready item unstarted for >= stall_fault_secs raises an
        //    engine fault event and triggers immediate reconciliation.
        let faults = self.self_check.observe(&fitting_unstarted, now);
        if !faults.is_empty() {
            for fault in &faults {
                self.stats.faults += 1;
                self.emit_fault(fault);
            }
            let _ = self.ledger.reconcile(now);
        }
    }

    fn emit_fault(&self, fault: &EngineFaultEvent) {
        let _ = self.holds.record_fault(fault);
        eprintln!(
            "cida run: ENGINE FAULT [{}] item={} kind={} repo={} unstarted={}s free={}B reserved={}B allowance={}B: {}",
            fault.code,
            fault.item,
            fault.kind,
            fault.repo,
            fault.unstarted_secs,
            fault.free_bytes,
            fault.reservations_bytes,
            fault.allowance_bytes,
            fault.detail
        );
    }

    fn sensor_hold_numbers(
        &self,
        reading_res: &Result<SensorReading, String>,
        now: i64,
    ) -> (u64, u64, f64, Option<f64>, Option<f64>) {
        match reading_res {
            Ok(r) => {
                let peek = reservations::peek_reservations(&self.opts.state_dir, &self.boot_id);
                let rk = reservations::count_reserved_kib(
                    &peek,
                    &self.opts.admit_settings,
                    now,
                    &self.opts.cgroup_root,
                );
                (
                    r.headroom_kib.saturating_mul(1024),
                    rk.saturating_mul(1024),
                    r.psi_full_pct,
                    r.swapout_mib_per_s,
                    r.swapin_mib_per_s,
                )
            }
            Err(_) => (0, 0, 0.0, None, None),
        }
    }

    fn resolve_item_allowance(
        &self,
        ledger_state: &crate::ledger::store::LedgerState,
        item: &WorkItem,
        exec: &KindExecutor,
        peak_settings: &Settings,
    ) -> PeakSource {
        let ledger_peak = measured_peak_for(
            ledger_state,
            item.kind,
            Some(&item.repo),
            self.opts.config.defaults.peak_window,
            self.opts.config.defaults.peak_margin_percent,
        );
        let admit_peaks = peaks::load(&self.opts.state_dir);
        let file_peak =
            admit_peaks.measured_for(item.kind.as_str(), Some(&item.repo), peak_settings);

        let measured = match (ledger_peak, file_peak) {
            (Some((a, ra)), Some((b, rb))) => {
                if a >= b {
                    Some((a, ra))
                } else {
                    Some((b, rb))
                }
            }
            (Some(x), None) | (None, Some(x)) => Some(x),
            (None, None) => None,
        };

        if let Some((kib, runs)) = measured {
            // Keep any explicit `allowance_mib` as a floor so a fast-failing job cannot drop
            // the next allowance below the configured baseline, while any job that outgrows
            // its allowance immediately raises the next allowance.
            let floor_kib = exec.allowance_mib.map_or(0, |m| m.saturating_mul(1024));
            return PeakSource::Measured {
                kib: kib.max(floor_kib),
                runs,
            };
        }
        if let Some(mib) = exec.allowance_mib {
            return PeakSource::Declared(mib.saturating_mul(1024));
        }
        PeakSource::Default(
            self.opts
                .config
                .defaults
                .default_allowance_mib
                .saturating_mul(1024),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_admitted_job(
        &mut self,
        item: &WorkItem,
        owning_slice: Option<&WorkItem>,
        exec: &KindExecutor,
        res_id: &str,
        allowance_kib: u64,
        tasks_max: u64,
        now: i64,
        tx: &mpsc::Sender<JobCompletion>,
    ) -> Result<(), String> {
        self.run_seq += 1;
        let seq = self.run_seq;
        let holder = format!("{}:{}", self.opts.holder_prefix, seq);
        let ttl = self.opts.config.defaults.lease_ttl_secs.max(1);

        // Acquire the durable ledger lease using the dispatcher's own PID (which stays alive for
        // the full duration of the job and dies if the dispatcher crashes).
        self.ledger
            .acquire_lease(&item.id, &holder, std::process::id(), ttl, now)
            .map_err(|e| format!("acquire lease: {e}"))?;

        let result_file = self.opts.state_dir.join("results").join(format!(
            "{}.{}.{}.json",
            item.id,
            std::process::id(),
            seq
        ));
        let peak_file = self.opts.state_dir.join("peaks").join(format!(
            "{}.{}.{}.kib",
            item.id,
            std::process::id(),
            seq
        ));
        let log_file = self.opts.state_dir.join("logs").join(format!(
            "{}.{}.{}.log",
            item.id,
            std::process::id(),
            seq
        ));

        // A dispatcher that was killed may have left jobs running; they must not be able to write
        // into, or leave behind, the file this job's verdict is read from (the name carries our
        // pid, and a file left by an earlier process with the same pid is removed).
        let _ = fs::remove_file(&result_file);
        let _ = fs::remove_file(&peak_file);

        let expanded = expand_command(&exec.command, item, owning_slice, &result_file);
        let Some((prog, args)) = expanded.split_first() else {
            let _ = self.ledger.release_lease(&item.id, &holder, now);
            return Err("expanded command is empty".to_string());
        };
        let env_vars = item_env_vars(item, owning_slice, &result_file, &self.opts.ledger_dir);
        let unit = reservations::unit_for(res_id);

        let log_out = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&log_file)
            .map_err(|e| {
                let _ = self.ledger.release_lease(&item.id, &holder, now);
                format!("open job log {}: {e}", log_file.display())
            })?;
        let log_err = log_out.try_clone().map_err(|e| {
            let _ = self.ledger.release_lease(&item.id, &holder, now);
            format!("clone job log handle: {e}")
        })?;

        let mut cmd = if self.opts.use_systemd {
            let stop_kib =
                stop_kib_for(&self.opts.admit_settings, item.kind.as_str(), allowance_kib);
            let mut c = Command::new(&self.opts.systemd_run);
            c.args([
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                &format!("--unit={unit}"),
            ])
            .arg(format!(
                "--description=cida admit {res_id} ({})",
                item.kind.as_str()
            ));
            if stop_kib > 0 {
                c.arg(format!(
                    "--property=MemoryHigh={}",
                    stop_kib.saturating_mul(1024)
                ));
            }
            if tasks_max > 0 {
                c.arg(format!("--property=TasksMax={tasks_max}"));
            }
            c.arg("--")
                .arg(&self.opts.current_exe)
                .args(["admit", "enter", "--id", res_id, "--state-dir"])
                .arg(&self.opts.state_dir)
                .arg("--proc-root")
                .arg(&self.opts.proc_root)
                .arg("--cgroup-root")
                .arg(&self.opts.cgroup_root)
                .arg("--systemctl")
                .arg(&self.opts.systemctl)
                .arg("--peak-out")
                .arg(&peak_file)
                .arg("--peak-window")
                .arg(self.opts.config.defaults.peak_window.to_string())
                .arg("--")
                .arg(prog)
                .args(args);
            c
        } else {
            let mut c = Command::new(prog);
            c.args(args);
            c
        };

        for (k, v) in env_vars {
            cmd.env(k, v);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::from(log_out))
            .stderr(Stdio::from(log_err));

        let child = match cmd.spawn() {
            Ok(ch) => ch,
            Err(e) => {
                let _ = self.ledger.release_lease(&item.id, &holder, now);
                return Err(format!("spawn failed for {}: {e}", item.id));
            }
        };

        let kill_flag = Arc::new(AtomicBool::new(false));
        let timed_out_flag = Arc::new(AtomicBool::new(false));
        let watcher = spawn_job_watcher(
            item.id.clone(),
            child,
            Arc::clone(&kill_flag),
            Arc::clone(&timed_out_flag),
            !self.opts.use_systemd,
            tx.clone(),
        );

        if item.kind == ItemKind::Landing {
            self.active_publications
                .insert(item.repo.clone(), item.id.clone());
        }
        self.active_jobs.insert(
            item.id.clone(),
            RunningJob {
                item_id: item.id.clone(),
                kind: item.kind,
                repo: item.repo.clone(),
                holder,
                reservation_id: res_id.to_string(),
                unit,
                result_file,
                peak_file,
                started_at_mono: Instant::now(),
                last_renewed_epoch: now,
                timeout: (exec.timeout_secs > 0).then(|| Duration::from_secs(exec.timeout_secs)),
                kill_flag,
                timed_out_flag,
                watcher: Some(watcher),
            },
        );
        Ok(())
    }
}

fn kind_priority(kind: ItemKind) -> u8 {
    match kind {
        ItemKind::Landing => 0,
        ItemKind::Check => 1,
        ItemKind::Review => 2,
        ItemKind::Attempt => 3,
        ItemKind::Slice => 4,
        ItemKind::Order => 5,
    }
}

fn exit_status_code(status: ExitStatus) -> i32 {
    match status.code() {
        Some(c) => c,
        None => match status.signal() {
            Some(sig) => 128 + sig,
            None => 1,
        },
    }
}

fn read_proc_vm_hwm_kib(pid: u32) -> Option<u64> {
    let content = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() == Some("VmHWM:") {
            return parts.next().and_then(|v| v.parse::<u64>().ok());
        }
    }
    None
}

fn spawn_job_watcher(
    item_id: String,
    mut child: Child,
    kill_flag: Arc<AtomicBool>,
    timed_out_flag: Arc<AtomicBool>,
    sample_vm_hwm: bool,
    tx: mpsc::Sender<JobCompletion>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let pid = child.id();
        let mut max_vm_hwm: Option<u64> = None;
        let mut poll_count: u32 = 0;

        loop {
            if kill_flag.load(Ordering::Acquire) {
                let _ = child.kill();
                let timed_out = timed_out_flag.load(Ordering::Acquire);
                match child.wait() {
                    Ok(status) => {
                        let _ = tx.send(JobCompletion {
                            item_id,
                            exit_code: exit_status_code(status),
                            timed_out,
                            vm_hwm_kib: max_vm_hwm,
                            wait_error: None,
                        });
                    }
                    Err(e) => {
                        let _ = tx.send(JobCompletion {
                            item_id,
                            exit_code: 1,
                            timed_out,
                            vm_hwm_kib: max_vm_hwm,
                            wait_error: Some(format!("wait after kill failed: {e}")),
                        });
                    }
                }
                return;
            }

            if sample_vm_hwm && poll_count.is_multiple_of(8) {
                if let Some(hwm) = read_proc_vm_hwm_kib(pid) {
                    max_vm_hwm = Some(max_vm_hwm.map_or(hwm, |old| old.max(hwm)));
                }
            }
            poll_count = poll_count.wrapping_add(1);

            match child.try_wait() {
                Ok(Some(status)) => {
                    let timed_out = timed_out_flag.load(Ordering::Acquire);
                    let _ = tx.send(JobCompletion {
                        item_id,
                        exit_code: exit_status_code(status),
                        timed_out,
                        vm_hwm_kib: max_vm_hwm,
                        wait_error: None,
                    });
                    return;
                }
                Ok(None) => thread::sleep(Duration::from_millis(25)),
                Err(e) => {
                    let _ = tx.send(JobCompletion {
                        item_id,
                        exit_code: 1,
                        timed_out: timed_out_flag.load(Ordering::Acquire),
                        vm_hwm_kib: max_vm_hwm,
                        wait_error: Some(format!("try_wait failed: {e}")),
                    });
                    return;
                }
            }
        }
    })
}

fn classify_failure_reason(kind: ItemKind, outcome: &Outcome) -> Option<(String, String)> {
    match (kind, outcome) {
        (ItemKind::Attempt, Outcome::Failed { class, reason }) => {
            Some((format!("attempt:failed:{}", class.as_str()), reason.clone()))
        }
        (ItemKind::Attempt, Outcome::TimedOut { reason }) => {
            Some(("attempt:timed_out".to_string(), reason.clone()))
        }
        (ItemKind::Review, Outcome::Invalid { reason }) => {
            Some(("review:invalid".to_string(), reason.clone()))
        }
        (ItemKind::Check, Outcome::Red { log }) => Some(("check:red".to_string(), log.clone())),
        (ItemKind::Landing, Outcome::Refused { reason, log }) => {
            Some((format!("landing:refused:{}", reason.as_str()), log.clone()))
        }
        _ => None,
    }
}

fn acquire_dispatch_lock(state_dir: &Path) -> Result<File, String> {
    let path = state_dir.join("dispatch.lock");
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    file.try_lock().map_err(|_| {
        format!(
            "another `cida run` instance already holds {}",
            path.display()
        )
    })?;
    Ok(file)
}
