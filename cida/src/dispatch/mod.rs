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

mod adopt;
pub mod cli;
pub mod config;
mod finish;
pub mod holds;
mod jobs;
mod memory;
mod places;
mod probe;
mod runaway;

use crate::admit::peaks;
use crate::admit::probe::{SensorReading, SensorSampler};
use crate::admit::reservations::{self, now_epoch};
use crate::admit::{
    decide_dispatch, dispatch_free_kib, DispatchAdmissionRule, PeakSource, Settings,
};
use crate::dispatch::config::{expand_command, item_env_vars, ExecutorConfig, KindExecutor};
use crate::dispatch::holds::{
    EngineFaultEvent, FittingUnstarted, HoldEntry, HoldStore, ReasonClassTracker, SelfCheckTracker,
};
use crate::ledger::model::{
    ItemDetails, ItemKind, ItemState, LedgerError, Outcome, WorkItem, REPLAYS_BEFORE_FIRST,
};
use crate::ledger::{abandoning, is_under, job_runs, path_holder, worked_on};
use crate::ledger::{measured_peak_for, Ledger};
use jobs::JobRecord;
use rustix::process::{kill_process_group, Pid, Signal};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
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
    kind: ItemKind,
    repo: String,
    record: JobRecord,
    /// How often a question about this job's end (`kept`, `landed`) got no answer.
    unanswered: std::cell::Cell<u32>,
    /// Not before then is it asked again.
    ask_again_at: std::cell::Cell<Option<Instant>>,
    started_at_mono: Instant,
    last_renewed_epoch: i64,
    timeout: Option<Duration>,
    kill_flag: Arc<AtomicBool>,
    timed_out_flag: Arc<AtomicBool>,
    watcher: Option<JoinHandle<()>>,
    /// The largest size seen, and whether it was noted as over what was declared.
    seen_kib: u64,
    over_noted: bool,
    /// Why this engine stopped the job for its size.
    stopped_for: Option<String>,
}

struct JobCompletion {
    item_id: String,
    exit_code: i32,
    timed_out: bool,
    vm_hwm_kib: Option<u64>,
    wait_error: Option<String>,
    /// An adopted job that ended without recording its exit status.
    lost: bool,
}

/// What a watcher thread watches.
enum Watched {
    Child {
        child: Child,
        record: JobRecord,
        systemctl: String,
        sample_vm_hwm: bool,
    },
    Adopted {
        record: JobRecord,
        systemctl: String,
    },
}

/// The question about main before one check.
enum GreenAsk {
    Asking(mpsc::Receiver<Option<String>>, Instant),
    Answered(Option<String>),
}

/// Tells a check the commit of main it may replay onto.
const GREEN_MAIN: &str = "CIDA_GREEN_MAIN";

/// The token itself, which `cida run` refuses to start with, and the command that prints it.
pub const FORGE_TOKEN: &str = "CIDA_FORGE_TOKEN";
pub const FORGE_TOKEN_CMD: &str = "CIDA_FORGE_TOKEN_CMD";

/// The token as the command prints it. Without one the landing asks without, and waits if the
/// forge does not answer that.
fn forge_token(command: &str) -> Option<String> {
    let out = Command::new("sh")
        .args(["-c", command])
        .env_remove(FORGE_TOKEN_CMD)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output();
    let token = out
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty() && !t.contains('\n'));
    if token.is_none() {
        eprintln!("cida run: {FORGE_TOKEN_CMD} gave no token");
    }
    token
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
    /// The places of this dispatcher's items in the machine's order.
    places: places::Places,
    stats: DispatchStats,
    /// Finished jobs whose outcome the ledger could not take yet; nothing starts meanwhile.
    unfinished: Vec<(RunningJob, JobCompletion)>,
    memory: memory::Memory,
    /// When the forge is asked again about a landing of what is given up, and how often it was.
    abandon_asks: std::collections::BTreeMap<String, (Instant, u32)>,
    ledger_errors: u32,
    /// Since when memory has been short, for the size watch.
    short_since: Option<Instant>,
    /// The pressure counters could not be read at the last pass (said once).
    pressure_unknown: bool,
    /// `CIDA_FORGE_TOKEN_CMD`: prints the forge token. Run for a landing, which gets the token on
    /// its stdin; no job sees the command or an environment with the token.
    forge_token_cmd: Option<String>,
    /// Questions about main put for checks that have not started yet.
    green_asks: BTreeMap<String, GreenAsk>,
    /// Stopping on purpose: nothing new starts.
    draining: bool,
    /// Optional external stop flag (e.g. signal handler or test harness).
    stop_flag: Arc<AtomicBool>,
}

impl Dispatcher {
    pub fn new(opts: DispatchOptions) -> Self {
        // The ledger uses the real `/proc` for OS process liveness during lease reconciliation,
        // even when `--proc-root` points at synthetic sensor files for memory/PSI/vmstat tests.
        let ledger = Ledger::open(&opts.ledger_dir)
            .with_repair_bound(opts.config.defaults.repair_rounds_max);
        let sampler = SensorSampler::new(
            &opts.proc_root,
            &opts.cgroup_root,
            opts.config.defaults.sampler_config(),
        );
        let mut rule = opts.config.defaults.admission_rule();
        rule.arc_credit_percent = opts.admit_settings.arc_credit_percent;
        let holds = HoldStore::new(&opts.state_dir);
        let self_check = SelfCheckTracker::new(opts.config.defaults.stall_fault_secs);
        let reason_tracker = ReasonClassTracker::new(
            opts.config.defaults.reason_class_fault_threshold,
            opts.config.defaults.reason_class_window_secs,
        );
        let boot_id = reservations::current_boot_id(&opts.proc_root);
        let owner_uid = reservations::self_uid(&opts.proc_root);
        let memory = memory::Memory::load(&opts.ledger_dir);
        let mut opts = opts;
        // Job records name these files; a later dispatcher may start elsewhere.
        opts.state_dir = std::path::absolute(&opts.state_dir).unwrap_or(opts.state_dir);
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
            places: Default::default(),
            stats: DispatchStats::default(),
            short_since: None,
            unfinished: Vec::new(),
            abandon_asks: Default::default(),
            memory,
            ledger_errors: 0,
            pressure_unknown: false,
            forge_token_cmd: std::env::var(FORGE_TOKEN_CMD)
                .ok()
                .filter(|t| !t.is_empty()),
            green_asks: BTreeMap::new(),
            draining: false,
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

        // The lock sits beside the ledger: one dispatcher per ledger, whatever its state dir.
        let _instance_lock = acquire_dispatch_lock(&self.opts.ledger_dir)?;
        let (tx, rx) = mpsc::channel::<JobCompletion>();
        let check = self.opts.config.executor_for(ItemKind::Check);
        if check.is_some_and(|exec| exec.green_main.is_none()) {
            eprintln!(
                "cida run: executors.check has no green_main: no check replays a moved main early"
            );
        }

        while !self.check_ledger()? {
            thread::sleep(Duration::from_millis(100));
        }
        // Jobs an earlier dispatcher left are taken over before reconciliation could free their
        // items for a second start.
        self.adopt_jobs(&tx);
        let _ = self.ledger.reconcile(now_epoch());
        let mut stop_deadline: Option<Instant> = None;
        let tick_dur = self.opts.tick_duration();
        let mut next_tick = Instant::now();

        let mut beat: Option<Instant> = None;
        loop {
            if beat.is_none_or(|b| b.elapsed() >= Duration::from_secs(1)) {
                crate::dispatch::holds::write_heartbeat(&self.opts.state_dir, now_epoch());
                beat = Some(Instant::now());
            }
            if self.stop_flag.load(Ordering::Acquire) {
                self.draining = true;
                let wait = Duration::from_secs(self.opts.config.defaults.stop_wait_secs);
                let deadline = *stop_deadline.get_or_insert_with(|| Instant::now() + wait);
                let nothing_left = self.active_jobs.is_empty() && self.unfinished.is_empty();
                if nothing_left || Instant::now() >= deadline {
                    // What still runs keeps its journal record and is adopted next time.
                    return Ok(self.stats.clone());
                }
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

                if self.check_ledger()? {
                    self.retry_unfinished();
                }

                self.close_lost_leases();
                self.stop_unwanted_work();
                self.finish_abandons(tick_now);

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

    /// A lease of this dispatcher whose job it no longer has would stay `Running` for as long as
    /// the dispatcher lives: take the item back and count the run as lost.
    fn close_lost_leases(&mut self) {
        let Ok(state) = self.ledger.snapshot() else {
            return;
        };
        let own = format!("{}:", self.opts.holder_prefix);
        let lost: Vec<(WorkItem, String)> = state
            .items
            .values()
            .filter(|it| it.state == ItemState::Running)
            .filter(|it| {
                !self.active_jobs.contains_key(&it.id)
                    && !self
                        .unfinished
                        .iter()
                        .any(|(j, _)| j.record.item_id == it.id)
            })
            .filter_map(|it| {
                let holder = &it.lease.as_ref()?.holder;
                holder
                    .starts_with(&own)
                    .then(|| (it.clone(), holder.clone()))
            })
            .collect();
        for (item, holder) in lost {
            eprintln!(
                "cida run: {} is leased to this dispatcher, which runs nothing for it; taking it back",
                item.id
            );
            if item.kind == ItemKind::Landing
                && !matches!(self.published_after_all(&item), Ok(finish::Published::No))
            {
                continue;
            }
            let _ = self.lose(&item, &holder);
        }
    }

    /// True when no jobs are running and the ledger has no `Running` or dispatchable `Ready`
    /// items (excluding items that have no configured executor, e.g. bare `Order` containers).
    fn is_idle(&self) -> bool {
        if !self.active_jobs.is_empty() || !self.unfinished.is_empty() {
            return false;
        }
        let Ok(state) = self.ledger.snapshot() else {
            return false;
        };
        for item in state.items.values() {
            // What is given up and not yet written as ended has a pass coming.
            if item.abandoning.is_some() && item.state != ItemState::Terminal {
                return false;
            }
            match item.state {
                ItemState::Running => return false,
                // An order waits for its slices to change before its planner runs again.
                ItemState::Ready
                    if item.kind == ItemKind::Order
                        && self.memory.planned.get(&item.id)
                            == Some(&adopt::order_signature(&state, item)) => {}
                // One that waits for another slice's paths cannot start by itself.
                ItemState::Ready if path_holder(&state, item).is_some() => {}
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

    /// Whether the ledger can be read; a ledger that stays unreadable ends the dispatcher loudly.
    fn check_ledger(&mut self) -> Result<bool, String> {
        let error = match self.ledger.snapshot() {
            Ok(_) => {
                self.ledger_errors = 0;
                return Ok(true);
            }
            Err(e) => e,
        };
        self.ledger_errors += 1;
        // A damaged ledger is seen a few times before it is believed; other errors may pass.
        let limit = if matches!(error, LedgerError::Corrupt(_)) {
            3
        } else {
            30
        };
        if self.ledger_errors < limit {
            return Ok(false);
        }
        let now = now_epoch();
        self.stats.faults += 1;
        self.emit_fault(&EngineFaultEvent {
            ts: crate::admit::peaks::format_iso8601_utc(now),
            epoch: now,
            event: "engine_fault".to_string(),
            code: "ledger_unreadable".to_string(),
            item: "-".to_string(),
            kind: "-".to_string(),
            repo: "-".to_string(),
            unstarted_secs: 0,
            free_bytes: 0,
            reservations_bytes: 0,
            allowance_bytes: 0,
            detail: error.to_string(),
            reason_class: None,
            class_count: None,
        });
        Err(format!("ledger unreadable: {error}"))
    }

    /// End of a bounded run (`--max-ticks`): stop every job and free its item.
    fn shutdown_active_jobs(&mut self, rx: &mpsc::Receiver<JobCompletion>) {
        for job in self.active_jobs.values() {
            job.kill_flag.store(true, Ordering::Release);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.active_jobs.is_empty() && Instant::now() < deadline {
            if let Ok(done) = rx.recv_timeout(Duration::from_millis(50)) {
                // Release lease & reservation instead of recording a failure.
                if let Some(mut job) = self.active_jobs.remove(&done.item_id) {
                    if let Some(h) = job.watcher.take() {
                        let _ = h.join();
                    }
                    let _ = self.ledger.release_lease(
                        &job.record.item_id,
                        &job.record.holder,
                        now_epoch(),
                    );
                    self.close_job(&job);
                }
            }
        }
    }

    /// Jobs nothing will use are stopped, with their whole process tree: builds, reviews and
    /// checks of what was given up and is not yet written as ended, and of a slice that was
    /// replaced or ended meanwhile. A landing is never stopped, because the forge may still be
    /// taking its push when the client is gone; only one that says it has not begun to publish
    /// ([`claimed_before_publish`]) is stopped when it is given up.
    fn stop_unwanted_work(&mut self) {
        let Ok(state) = self.ledger.snapshot() else {
            return;
        };
        let unwanted: Vec<String> = self
            .active_jobs
            .iter()
            .filter(|(id, job)| {
                state.items.get(*id).is_some_and(|item| match job.kind {
                    ItemKind::Attempt | ItemKind::Review | ItemKind::Check => {
                        abandoning(&state, item).is_some() || self.slice_dropped(item)
                    }
                    ItemKind::Landing => {
                        abandoning(&state, item).is_some()
                            && claimed_before_publish(&publish_gate(&job.record.result_file))
                    }
                    _ => abandoning(&state, item).is_some(),
                })
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in unwanted {
            if let Some(job) = self.active_jobs.get(&id) {
                job.kill_flag.store(true, Ordering::Release);
            }
        }
    }

    /// What was given up is written as ended once no job of it runs any more, and once the forge
    /// has said of every landing still open that it did not publish: a landing whose client died
    /// may have, and one that did is recorded as landed.
    fn finish_abandons(&mut self, now: i64) {
        let Ok(state) = self.ledger.snapshot() else {
            return;
        };
        let given_up: Vec<WorkItem> = state
            .items
            .values()
            .filter(|item| item.abandoning.is_some() && item.state != ItemState::Terminal)
            .filter(|item| {
                !state
                    .items
                    .values()
                    .any(|it| job_runs(it) && is_under(&state, it, &item.id))
            })
            .cloned()
            .collect();
        self.abandon_asks
            .retain(|id, _| given_up.iter().any(|item| item.id == *id));
        for item in &given_up {
            if self
                .abandon_asks
                .get(&item.id)
                .is_some_and(|(at, _)| Instant::now() < *at)
            {
                continue;
            }
            let landings = state.items.values().filter(|it| {
                it.kind == ItemKind::Landing
                    && it.state != ItemState::Terminal
                    && is_under(&state, it, &item.id)
            });
            let mut unpublished = true;
            for landing in landings {
                match self.published_after_all(landing) {
                    Ok(finish::Published::No) => {}
                    // Recorded: the next pass sees what became of the rest.
                    Ok(finish::Published::Recorded) => unpublished = false,
                    Ok(finish::Published::Unanswered) | Err(_) => {
                        unpublished = false;
                        let asked = self.abandon_asks.get(&item.id).map_or(0, |a| a.1) + 1;
                        let wait = self.opts.tick_duration() * (1 << asked.min(6));
                        self.abandon_asks
                            .insert(item.id.clone(), (Instant::now() + wait, asked));
                    }
                }
                if !unpublished {
                    break;
                }
            }
            if !unpublished {
                continue;
            }
            let Some(request) = &item.abandoning else {
                continue;
            };
            let outcome = Outcome::Abandoned {
                reason: request.reason.clone(),
                by: request.by.clone(),
            };
            if let Err(e) = self.ledger.record_outcome(&item.id, outcome, now) {
                eprintln!("cida run: cannot write {} as given up: {e}", item.id);
            }
        }
    }

    fn check_timeouts_and_renew(&mut self, now: i64) {
        let renew_every = self.opts.config.defaults.lease_renew_secs.max(1);
        let ttl = self.opts.config.defaults.lease_ttl_secs.max(1);

        let ledger = &self.ledger;
        let unfinished = self.unfinished.iter_mut().map(|(job, _)| (job, false));
        let running = self.active_jobs.values_mut().map(|job| (job, true));
        for (job, running) in running.chain(unfinished) {
            if running
                && job
                    .timeout
                    .is_some_and(|t| job.started_at_mono.elapsed() >= t)
                && !job.timed_out_flag.swap(true, Ordering::AcqRel)
            {
                // The watcher stops the job.
                job.kill_flag.store(true, Ordering::Release);
            }
            if now.saturating_sub(job.last_renewed_epoch) >= renew_every
                && ledger
                    .renew_lease(&job.record.item_id, &job.record.holder, ttl, now)
                    .is_ok()
            {
                job.last_renewed_epoch = now;
            }
        }
    }

    /// Nothing starts in this pass: nobody else waits behind this dispatcher's items.
    fn give_up_waiting_places(&mut self) {
        let active = &self.active_jobs;
        self.places
            .keep(&BTreeSet::new(), &|item| active.contains_key(item));
    }

    fn dispatch_pass(&mut self, now: i64, tx: &mpsc::Sender<JobCompletion>) {
        // A job whose `kept` or `landed` question is open holds back only itself.
        let ledger_behind = self.unfinished.iter().any(|(j, _)| j.unanswered.get() == 0);
        if self.draining || ledger_behind {
            self.give_up_waiting_places();
            return;
        }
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
        match &reading_res {
            Err(e) if !self.pressure_unknown => {
                eprintln!("cida run: {e}; nothing new starts until it can be read again")
            }
            Ok(_) if self.pressure_unknown => eprintln!("cida run: the sensors can be read again"),
            _ => {}
        }
        self.pressure_unknown = reading_res.is_err();

        if let Ok(reading) = &reading_res {
            self.watch_sizes(reading, now);
        }

        // 3. Reload ledger snapshot to see all Ready items (including newly commissioned attempts).
        let Ok(state) = self.ledger.snapshot() else {
            self.give_up_waiting_places();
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
        // A slice replayed often enough lands next: nothing else of its repository lands before it,
        // for as long as all it waits for is on the way to that landing. Once it waits for a
        // planner, a person or a hold, its place is free. The oldest, should there be several.
        let mut first_in_repo: HashMap<String, (u64, String)> = HashMap::new();
        for slice in state.items.values() {
            let ItemDetails::Slice(sd) = &slice.details else {
                continue;
            };
            // A hold put while its job runs ends the way there as well.
            let on_its_way = |work: &WorkItem| {
                work.hold.is_none() && self.opts.config.executor_for(work.kind).is_some()
            };
            if sd.replays < REPLAYS_BEFORE_FIRST
                || slice.state == ItemState::Terminal
                || slice.hold.is_some()
                || slice.abandoning.is_some()
                || !worked_on(&state, sd).is_some_and(on_its_way)
            {
                continue;
            }
            let age = slice_age(&slice.id);
            let first = first_in_repo
                .entry(slice.repo.clone())
                .or_insert_with(|| age.clone());
            if age < *first {
                *first = age;
            }
        }

        // A replayed change keeps its repository's main until it has landed: anything else that
        // landed now would only move main under it again. The oldest one, should there be two.
        let mut replaying: HashMap<String, (u64, String)> = HashMap::new();
        for item in state.items.values() {
            let replayed = match &item.details {
                ItemDetails::Check(check) => check.replayed_from.is_some(),
                ItemDetails::Landing(landing) => landing.replayed_from.is_some(),
                _ => false,
            };
            if !replayed || matches!(item.state, ItemState::Terminal | ItemState::Held) {
                continue;
            }
            let Some(slice) = &item.slice_id else {
                continue;
            };
            let age = slice_age(slice);
            let first = replaying
                .entry(item.repo.clone())
                .or_insert_with(|| age.clone());
            if age < *first {
                *first = age;
            }
        }

        let mut ready_items: Vec<WorkItem> = state
            .items
            .values()
            .filter(|it| it.state == ItemState::Ready && abandoning(&state, it).is_none())
            .cloned()
            .collect();
        ready_items.sort_by(|a, b| {
            kind_priority(a.kind)
                .cmp(&kind_priority(b.kind))
                .then_with(|| a.created_at.cmp(&b.created_at))
                .then_with(|| a.id.cmp(&b.id))
        });

        let mut still_held: BTreeSet<String> = BTreeSet::new();
        // The items that wait for memory keep their place in the order.
        let mut queued: BTreeSet<String> = BTreeSet::new();
        let mut fitting_unstarted: Vec<FittingUnstarted> = Vec::new();
        let next_wakeup = now.saturating_add(
            ((self.opts.tick_duration().as_millis() as u64).div_ceil(1000) as i64).max(1),
        );

        let mut peak_settings = self.opts.admit_settings.clone();
        peak_settings.peak_window = self.opts.config.defaults.peak_window;
        peak_settings.peak_margin_percent = self.opts.config.defaults.peak_margin_percent;

        self.green_asks.retain(|id, _| {
            let item = state.items.get(id);
            item.is_some_and(|item| item.state == ItemState::Ready)
        });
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
                // cida starts no worker: an attempt and a review wait for one.
                let (reason, waiting_on) = match item.kind {
                    ItemKind::Attempt | ItemKind::Review => {
                        ("waits for a worker", "a worker".to_string())
                    }
                    ItemKind::Order => (
                        "no_executor",
                        "a person: no planner is configured (executors.order)".to_string(),
                    ),
                    kind => ("no_executor", format!("executor:{kind}")),
                };
                let _ = self.holds.record_hold(HoldEntry {
                    item: item.id.clone(),
                    kind: item.kind.as_str().to_string(),
                    repo: item.repo.clone(),
                    reason: reason.to_string(),
                    since: now,
                    recorded_at: now,
                    free_bytes: free_b,
                    reservations_bytes: res_b,
                    requested_bytes: 0,
                    waiting_on,
                    owner: Some(self.opts.holder_prefix.clone()),
                    psi_full_pct: psi,
                    swapout_mib_per_s: sw_out,
                    swapin_mib_per_s: sw_in,
                    next_wakeup_epoch: next_wakeup,
                });
                still_held.insert(item.id.clone());
                continue;
            };

            let zone = {
                let owner = item.slice_id.as_ref().and_then(|id| state.items.get(id));
                crate::dispatch::config::item_zone(&item, owner)
            };
            if !exec.takes(zone) {
                self.refuse_zone(&item, zone, now);
                continue;
            }

            let not_before = self.memory.not_before(&item.id);
            let signature =
                (item.kind == ItemKind::Order).then(|| adopt::order_signature(&state, &item));
            let unchanged_order =
                signature.is_some() && self.memory.planned.get(&item.id) == signature.as_ref();
            if not_before > now || unchanged_order {
                let (reason, waiting_on) = if unchanged_order {
                    ("order_unchanged", "a change of its slices".to_string())
                } else {
                    ("retry_wait", format!("time:{not_before}"))
                };
                self.hold_without_start(&item, &reading_res, reason, waiting_on, now, next_wakeup);
                still_held.insert(item.id.clone());
                continue;
            }

            // Publication serialization: ONLY `Landing` is serialized per repository.
            if item.kind == ItemKind::Landing {
                // A repair of a red main waits for no replay: that one cannot land before it.
                let repair = matches!(
                    item.slice_id
                        .as_ref()
                        .and_then(|id| state.items.get(id))
                        .map(|s| &s.details),
                    Some(ItemDetails::Slice(sd)) if sd.repairs.is_some()
                );
                let other_replay = first_in_repo
                    .get(&item.repo)
                    .or_else(|| replaying.get(&item.repo))
                    .map(|(_, slice)| slice)
                    .filter(|&slice| !repair && Some(slice) != item.slice_id.as_ref());
                if let Some(holder_item) = running_landings.get(&item.repo).or(other_replay) {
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

            // Nothing is reserved while main is asked about.
            if item.kind == ItemKind::Check && !self.green_main_answered(&item, &exec, &state) {
                let waiting_on = "the answer whether main is green".to_string();
                self.hold_without_start(
                    &item,
                    &reading_res,
                    "asking_main",
                    waiting_on,
                    now,
                    next_wakeup,
                );
                still_held.insert(item.id.clone());
                continue;
            }

            // Its place in the machine's order, under the gate of the seats until decided.
            let ask = places::Ask {
                item: &item.id,
                kind: item.kind,
                peak_kib: decide_dispatch(reading, &self.rule, peak, 0).allowance_kib,
                free_kib: dispatch_free_kib(reading, self.rule.arc_credit_percent),
                floor_kib: self.rule.headroom_floor_kib,
            };
            let entered = self
                .places
                .enter(&self.opts.admit_settings, &ask, self.owner_uid);
            let (gate, settings) = match entered {
                Ok(pair) => pair,
                Err(why) => {
                    crate::admit::seats_refusal(&why);
                    self.hold_without_start(&item, &reading_res, "seats", why, now, next_wakeup);
                    still_held.insert(item.id.clone());
                    continue;
                }
            };
            queued.insert(item.id.clone());
            let seat_id = self.places.id(&item.id);

            // Atomic admission decision + reservation under `reservations.lock`.
            let admit_outcome =
                reservations::with_reservations(&self.opts.state_dir, &self.boot_id, |res| {
                    let _ = reservations::prune_expired_pending(
                        res,
                        now,
                        self.opts.admit_settings.reservation_ttl_s,
                    );
                    // As it was before this item reserves anything.
                    let own = reservations::own(res, &settings, now, &self.opts.cgroup_root);
                    let reserved_kib = reservations::count_reserved_kib(
                        res,
                        &settings,
                        now,
                        &self.opts.cgroup_root,
                    );
                    let decision = decide_dispatch(reading, &self.rule, peak, reserved_kib);
                    let mut res_id = if decision.allow {
                        Some(reservations::push_pending_with_meta(
                            res,
                            item.kind.as_str(),
                            decision.allowance_kib,
                            // The engine watches sizes itself (runaway.rs).
                            0,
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
                    // The reservation and the seat are one: the same id, counted once.
                    if let (Some(pushed), Some(seat)) = (res_id.as_mut(), seat_id.as_ref()) {
                        let recorded = |id: &str| res.find(id).is_some();
                        let noted = self
                            .places
                            .admitted(&item.id, &settings, &recorded, own, now);
                        if let Err(e) = noted {
                            eprintln!("cida run: {e}");
                        }
                        if let Some(r) = res.items.iter_mut().find(|r| r.id == *pushed) {
                            r.unit = reservations::unit_for(seat);
                            r.id = seat.clone();
                        }
                        *pushed = seat.clone();
                    }
                    (decision, res_id)
                });

            drop(gate);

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
                // Nothing running will make room for it: said in its status, for a person.
                let alone = settings.seats.alone_notice(
                    reservations::own(
                        &reservations::peek_reservations(&self.opts.state_dir, &self.boot_id),
                        &settings,
                        now,
                        &self.opts.cgroup_root,
                    ),
                    decision.allowance_kib.saturating_add(decision.floor_kib),
                );
                let waiting_on = if let Some(alone) = alone.filter(|_| reason == "memory") {
                    alone
                } else if reason == "pressure_veto" {
                    format!(
                        "psi_full={:.2}% swapout={:.1} MiB/s",
                        reading.psi_full_pct,
                        reading.swapout_mib_per_s.unwrap_or(0.0)
                    )
                } else {
                    format!(
                        "memory: free {} - reserved {} - want {} < floor {}",
                        dispatch_free_kib(reading, self.rule.arc_credit_percent)
                            .saturating_mul(1024),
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
            // Before a landing starts, ask the target branch: a commit already there is landed.
            if let Some(answer) = self.landed_before_start(&item, &exec) {
                if answer != probe::Answer::No {
                    let _ = reservations::remove_id(&self.opts.state_dir, &self.boot_id, &res_id);
                    if answer == probe::Answer::Yes {
                        self.record_already_landed(&item, now);
                    } else {
                        let d = &self.opts.config.defaults;
                        let (base, max) = (d.retry_wait_secs, d.retry_wait_max_secs);
                        self.memory.wait(&item.id, &item.id, base, max, now);
                        self.memory.save(&self.opts.ledger_dir);
                        let waiting_on = "the target branch cannot be read".to_string();
                        self.hold_without_start(
                            &item,
                            &reading_res,
                            "forge_unreadable",
                            waiting_on,
                            now,
                            next_wakeup,
                        );
                        still_held.insert(item.id.clone());
                    }
                    continue;
                }
            }
            match self.start_admitted_job(&item, owning_slice, &exec, &res_id, tasks_max, now, tx) {
                Ok(()) => {
                    if let Some(signature) = signature {
                        self.memory.planned.insert(item.id.clone(), signature);
                        self.memory.save(&self.opts.ledger_dir);
                    }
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
        let active = &self.active_jobs;
        self.places.keep(&queued, &|item| active.contains_key(item));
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

    fn hold_without_start(
        &mut self,
        item: &WorkItem,
        reading_res: &Result<SensorReading, String>,
        reason: &str,
        waiting_on: String,
        now: i64,
        next_wakeup: i64,
    ) {
        let (free_b, res_b, psi, sw_out, sw_in) = self.sensor_hold_numbers(reading_res, now);
        let _ = self.holds.record_hold(HoldEntry {
            item: item.id.clone(),
            kind: item.kind.as_str().to_string(),
            repo: item.repo.clone(),
            reason: reason.to_string(),
            since: now,
            recorded_at: now,
            free_bytes: free_b,
            reservations_bytes: res_b,
            requested_bytes: 0,
            waiting_on,
            owner: Some(self.opts.holder_prefix.clone()),
            psi_full_pct: psi,
            swapout_mib_per_s: sw_out,
            swapin_mib_per_s: sw_in,
            next_wakeup_epoch: next_wakeup,
        });
    }

    /// The item's executor may not take its zone: it waits for a person, before any lease.
    fn refuse_zone(&mut self, item: &WorkItem, zone: Option<crate::ledger::model::Zone>, now: i64) {
        let why = format!(
            "zone '{}' is not one executors.{}.zones takes",
            zone.map_or("unset", crate::ledger::model::Zone::as_str),
            item.kind
        );
        if let Err(e) = self
            .ledger
            .hold(&item.id, &why, Some("cida-run"), None, now)
        {
            eprintln!("cida run: cannot hold {}: {e}", item.id);
            return;
        }
        self.stats.faults += 1;
        self.emit_fault(&EngineFaultEvent {
            ts: peaks::format_iso8601_utc(now),
            epoch: now,
            event: "engine_fault".to_string(),
            code: "zone_refused".to_string(),
            item: item.id.clone(),
            kind: item.kind.as_str().to_string(),
            repo: item.repo.clone(),
            unstarted_secs: 0,
            free_bytes: 0,
            reservations_bytes: 0,
            allowance_bytes: 0,
            detail: why,
            reason_class: None,
            class_count: None,
        });
    }

    /// Asks, beside the loop, for the commit of main a check may replay onto. False while the
    /// answer is not there: the check waits and everything else goes on. After the time of a
    /// question without an answer it starts without one.
    fn green_main_answered(
        &mut self,
        item: &WorkItem,
        exec: &KindExecutor,
        state: &crate::ledger::store::LedgerState,
    ) -> bool {
        let Some(argv) = exec.green_main.clone() else {
            return true;
        };
        let timeout = Duration::from_secs(self.opts.config.defaults.probe_timeout_secs);
        match self.green_asks.get(&item.id) {
            Some(GreenAsk::Answered(_)) => return true,
            Some(GreenAsk::Asking(answer, since)) => {
                let main = match answer.try_recv() {
                    Ok(main) => main,
                    Err(mpsc::TryRecvError::Empty) if since.elapsed() < timeout => return false,
                    Err(_) => None,
                };
                self.green_asks
                    .insert(item.id.clone(), GreenAsk::Answered(main));
                return true;
            }
            None => {}
        }
        let slice = item.slice_id.as_deref().and_then(|id| state.items.get(id));
        let unused = self.opts.state_dir.join("results").join("probe");
        let env: Vec<(String, String)> = item_env_vars(item, slice, &unused, &self.opts.ledger_dir)
            .into_iter()
            .collect();
        if !env
            .iter()
            .any(|(k, v)| k == "CIDA_ITEM_MAY_REWRITE" && v == "1")
        {
            return true;
        }
        let token_cmd = self.forge_token_cmd.clone();
        let (answered, answer) = mpsc::channel();
        thread::spawn(move || {
            let token = token_cmd.as_deref().and_then(forge_token);
            let _ = answered.send(probe::line(&argv, &env, token.as_deref(), timeout));
        });
        self.green_asks
            .insert(item.id.clone(), GreenAsk::Asking(answer, Instant::now()));
        false
    }

    fn landed_before_start(&self, item: &WorkItem, exec: &KindExecutor) -> Option<probe::Answer> {
        let landed = exec.landed.as_ref()?;
        (item.kind == ItemKind::Landing).then(|| self.ask(landed, item, &[]))
    }

    fn record_already_landed(&mut self, item: &WorkItem, now: i64) {
        if let ItemDetails::Landing(landing) = &item.details {
            let outcome = Outcome::Landed {
                commit_id: landing.commit_id.clone(),
            };
            if let Err(e) = self.ledger.record_outcome(&item.id, outcome, now) {
                eprintln!("cida run: cannot record {} as landed: {e}", item.id);
            }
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
        tasks_max: u64,
        now: i64,
        tx: &mpsc::Sender<JobCompletion>,
    ) -> Result<(), String> {
        self.run_seq += 1;
        let seq = self.run_seq;
        let holder = format!("{}:{}", self.opts.holder_prefix, seq);
        let ttl = self.opts.config.defaults.lease_ttl_secs.max(1);

        // The planner adds slices through the ledger, which refuses those beyond the bound.
        if let (ItemKind::Order, Some(bound)) = (item.kind, exec.max_slices) {
            self.ledger
                .set_order_slice_bound(&item.id, bound, now)
                .map_err(|e| format!("bound the order: {e}"))?;
        }

        // Acquire the durable ledger lease using the dispatcher's own PID (which stays alive for
        // the full duration of the job and dies if the dispatcher crashes).
        self.ledger
            .acquire_lease(&item.id, &holder, std::process::id(), ttl, now)
            .map_err(|e| format!("acquire lease: {e}"))?;

        let file = |dir: &str, ext: &str| {
            self.opts.state_dir.join(dir).join(format!(
                "{}.{}.{}.{ext}",
                item.id,
                std::process::id(),
                seq
            ))
        };
        let record = JobRecord {
            item_id: item.id.clone(),
            holder: holder.clone(),
            reservation_id: res_id.to_string(),
            unit: reservations::unit_for(res_id),
            scoped: self.opts.use_systemd,
            result_file: file("results", "json"),
            peak_file: file("peaks", "kib"),
            exit_file: file("results", "exit"),
            pid_file: file("results", "pid"),
            started_epoch: now,
        };
        let log_file = record.log_file();
        let unit = record.unit.clone();
        // A file left by an earlier process with the same pid is never read as this job's.
        for stale in [
            &record.result_file,
            &record.peak_file,
            &record.exit_file,
            &record.pid_file,
        ] {
            let _ = fs::remove_file(stale);
        }

        let expanded = expand_command(&exec.command, item, owning_slice, &record.result_file);
        let Some((prog, args)) = expanded.split_first() else {
            let _ = self.ledger.release_lease(&item.id, &holder, now);
            return Err("expanded command is empty".to_string());
        };
        let wrapped = record.wrap(prog, args);
        let env_vars = item_env_vars(
            item,
            owning_slice,
            &record.result_file,
            &self.opts.ledger_dir,
        );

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
        // Journalled before it runs, so that no job ever runs unrecorded.
        jobs::save(&self.opts.ledger_dir, &record).inspect_err(|_| {
            let _ = self.ledger.release_lease(&item.id, &holder, now);
        })?;

        let mut cmd = if self.opts.use_systemd {
            let mut c = Command::new(&self.opts.systemd_run);
            c.args([
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                // Arguments reach the program as written: a scope would otherwise expand `$`.
                "--expand-environment=no",
                &format!("--unit={unit}"),
            ])
            .arg(format!(
                "--description=cida admit {res_id} ({})",
                item.kind.as_str()
            ));
            if tasks_max > 0 {
                c.arg(format!("--property=TasksMax={tasks_max}"));
            }
            // Even with no dispatcher left the unit does not run for ever.
            if exec.timeout_secs > 0 {
                let max = exec
                    .timeout_secs
                    .saturating_add(self.opts.config.defaults.stop_wait_secs + 60);
                c.arg(format!("--property=RuntimeMaxSec={max}"));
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
                .arg(&record.peak_file)
                .arg("--peak-window")
                .arg(self.opts.config.defaults.peak_window.to_string())
                .arg("--")
                .args(&wrapped);
            c
        } else {
            let mut c = Command::new(&wrapped[0]);
            c.args(&wrapped[1..]);
            c
        };

        cmd.env_remove(FORGE_TOKEN).env_remove(FORGE_TOKEN_CMD);
        // The job is inside its own run and no other (see `crate::admit::seats::enclosing`).
        match self.places.running_id(&item.id) {
            Some(seat) => cmd.env(crate::admit::seats::HELD_ENV, seat),
            None => cmd.env_remove(crate::admit::seats::HELD_ENV),
        };
        if item.kind == ItemKind::Landing {
            let gate = publish_gate(&record.result_file);
            let _ = fs::remove_file(&gate);
            let _ = fs::remove_file(armed(&gate));
            cmd.env("CIDA_PUBLISH_GATE", gate);
        }
        let token = self
            .forge_token_cmd
            .as_deref()
            .filter(|_| item.kind == ItemKind::Landing)
            .and_then(forge_token);
        if token.is_some() {
            cmd.env("CIDA_FORGE_TOKEN_STDIN", "1");
        }
        // Only the engine says which main may be built on; the job gets no token to ask with.
        cmd.env_remove(GREEN_MAIN);
        if let Some(GreenAsk::Answered(Some(main))) = self.green_asks.remove(&item.id) {
            cmd.env(GREEN_MAIN, main);
        }
        for (k, v) in env_vars {
            cmd.env(k, v);
        }
        cmd.stdin(if token.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::from(log_out))
        .stderr(Stdio::from(log_err))
        // A signal to the dispatcher's group does not reach the job.
        .process_group(0);

        let mut child = match cmd.spawn() {
            Ok(ch) => ch,
            Err(e) => {
                jobs::remove(&self.opts.ledger_dir, &item.id);
                let _ = self.ledger.release_lease(&item.id, &holder, now);
                return Err(format!("spawn failed for {}: {e}", item.id));
            }
        };
        if let Err(e) = self
            .places
            .covers(&item.id, &self.opts.admit_settings, child.id())
        {
            eprintln!("cida run: {e}");
        }
        if let (Some(token), Some(mut input)) = (token, child.stdin.take()) {
            // A short line into an empty pipe: it cannot block, and the job reads it when it likes.
            if let Err(e) = std::io::Write::write_all(&mut input, format!("{token}\n").as_bytes()) {
                eprintln!("cida run: cannot hand {} the forge token: {e}", item.id);
            }
        }

        let timeout = (exec.timeout_secs > 0).then(|| Duration::from_secs(exec.timeout_secs));
        let watched = Watched::Child {
            child,
            record: record.clone(),
            systemctl: self.opts.systemctl.clone(),
            sample_vm_hwm: !self.opts.use_systemd,
        };
        self.track(item, record, watched, timeout, Instant::now(), now, tx);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn track(
        &mut self,
        item: &WorkItem,
        record: JobRecord,
        watched: Watched,
        timeout: Option<Duration>,
        started_at_mono: Instant,
        now: i64,
        tx: &mpsc::Sender<JobCompletion>,
    ) {
        let kill_flag = Arc::new(AtomicBool::new(false));
        let timed_out_flag = Arc::new(AtomicBool::new(false));
        let watcher = spawn_job_watcher(
            item.id.clone(),
            watched,
            Arc::clone(&kill_flag),
            Arc::clone(&timed_out_flag),
            tx.clone(),
        );

        if item.kind == ItemKind::Landing {
            self.active_publications
                .insert(item.repo.clone(), item.id.clone());
        }
        self.active_jobs.insert(
            item.id.clone(),
            RunningJob {
                kind: item.kind,
                repo: item.repo.clone(),
                record,
                unanswered: Default::default(),
                ask_again_at: Default::default(),
                started_at_mono,
                last_renewed_epoch: now,
                timeout,
                kill_flag,
                timed_out_flag,
                watcher: Some(watcher),
                seen_kib: 0,
                over_noted: false,
                stopped_for: None,
            },
        );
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
    watched: Watched,
    kill_flag: Arc<AtomicBool>,
    timed_out_flag: Arc<AtomicBool>,
    tx: mpsc::Sender<JobCompletion>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut done = JobCompletion {
            item_id,
            exit_code: 1,
            timed_out: false,
            vm_hwm_kib: None,
            wait_error: None,
            lost: false,
        };
        match watched {
            Watched::Child {
                mut child,
                record,
                systemctl,
                sample_vm_hwm,
            } => {
                let pid = child.id();
                let mut poll_count: u32 = 0;
                let status = loop {
                    // Whether it has ended comes first: a job that finished is not killed.
                    match child.try_wait() {
                        Ok(Some(status)) => break Ok(status),
                        Ok(None) => {}
                        Err(e) => break Err(e),
                    }
                    if kill_flag.load(Ordering::Acquire) {
                        record.stop(&systemctl);
                        if let Some(group) = i32::try_from(pid).ok().and_then(Pid::from_raw) {
                            let _ = kill_process_group(group, Signal::KILL);
                        }
                        let _ = child.kill();
                        break child.wait();
                    }
                    if sample_vm_hwm && poll_count.is_multiple_of(8) {
                        if let Some(hwm) = read_proc_vm_hwm_kib(pid) {
                            done.vm_hwm_kib = Some(done.vm_hwm_kib.map_or(hwm, |old| old.max(hwm)));
                        }
                    }
                    poll_count = poll_count.wrapping_add(1);
                    thread::sleep(Duration::from_millis(25));
                };
                match status {
                    Ok(status) => done.exit_code = exit_status_code(status),
                    Err(e) => done.wait_error = Some(format!("wait failed: {e}")),
                }
            }
            Watched::Adopted { record, systemctl } => loop {
                if kill_flag.load(Ordering::Acquire) && record.exit_code().is_none() {
                    // A wrapper that is gone writes no status any more: lost, not timed out.
                    done.lost = !record.wrapper_alive();
                    record.stop(&systemctl);
                    done.exit_code = 137;
                    break;
                }
                let ended = record.exit_code();
                // Looked at again after the job is seen gone: it records, then exits.
                let ended = match ended {
                    None if !record.alive(&systemctl) => {
                        done.lost = record.exit_code().is_none();
                        record.exit_code().or(Some(1))
                    }
                    ended => ended,
                };
                if let Some(code) = ended {
                    done.exit_code = code;
                    break;
                }
                // Without its wrapper the question goes to `systemctl`, not that often.
                let pause = if record.wrapper_alive() { 100 } else { 1000 };
                thread::sleep(Duration::from_millis(pause));
            },
        }
        done.timed_out = timed_out_flag.load(Ordering::Acquire);
        let _ = tx.send(done);
    })
}

/// The number in a slice's id, which orders slices by age, and the id.
fn slice_age(slice: &str) -> (u64, String) {
    let number = slice.rsplit('-').next().and_then(|n| n.parse().ok());
    (number.unwrap_or(u64::MAX), slice.to_string())
}

fn classify_failure_reason(kind: ItemKind, outcome: &Outcome) -> Option<(String, String)> {
    match (kind, outcome) {
        (ItemKind::Attempt, Outcome::Failed { class, reason }) => {
            Some((format!("attempt:failed:{}", class.as_str()), reason.clone()))
        }
        (ItemKind::Attempt, Outcome::TimedOut { reason }) => {
            Some(("attempt:timed_out".to_string(), reason.clone()))
        }
        (ItemKind::Review, Outcome::Fix { feedback, .. }) => {
            Some(("review:fix".to_string(), feedback.clone()))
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

/// The file that decides between a landing that is about to publish and a dispatcher that wants
/// to stop it: whoever creates it first. A landing that takes part says so by the file beside it
/// ([`armed`]) and creates the gate, exclusively, right before its push; where it cannot, it
/// publishes nothing. It is told in `CIDA_PUBLISH_GATE`.
fn publish_gate(result_file: &Path) -> PathBuf {
    result_file.with_extension("publish")
}

fn armed(gate: &Path) -> PathBuf {
    gate.with_extension("publish.armed")
}

/// Whether the landing of this gate takes part and has not begun to publish: then it never will,
/// and may be stopped.
fn claimed_before_publish(gate: &Path) -> bool {
    if !armed(gate).exists() {
        return false;
    }
    match OpenOptions::new().write(true).create_new(true).open(gate) {
        Ok(mut file) => std::io::Write::write_all(&mut file, b"stop\n").is_ok(),
        Err(_) => fs::read_to_string(gate).is_ok_and(|text| text == "stop\n"),
    }
}

/// The lock of the one dispatcher of a ledger. It is released by name when dropped: closing the
/// file is not enough, because a child being started shares it until it has replaced itself.
struct DispatchLock(File);

impl Drop for DispatchLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn acquire_dispatch_lock(ledger_dir: &Path) -> Result<DispatchLock, String> {
    fs::create_dir_all(ledger_dir)
        .map_err(|e| format!("cannot create {}: {e}", ledger_dir.display()))?;
    let path = ledger_dir.join("dispatch.lock");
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
    Ok(DispatchLock(file))
}

#[cfg(test)]
mod lock_tests {
    use super::*;

    #[test]
    fn a_shared_copy_of_the_lock_file_does_not_keep_the_lock() {
        let dir = std::env::temp_dir().join(format!("cida-lock-{}", std::process::id()));
        crate::testsupport::gone_with_the_test(&dir);
        let lock = acquire_dispatch_lock(&dir).expect("lock");
        // What a child has between its start and its exec.
        let shared = lock.0.try_clone().expect("clone");
        assert!(acquire_dispatch_lock(&dir).is_err());
        drop(lock);
        let again = acquire_dispatch_lock(&dir);
        drop(shared);
        let _ = fs::remove_dir_all(&dir);
        again.expect("free once dropped");
    }
}
