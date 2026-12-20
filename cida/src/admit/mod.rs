//! `cida admit`: the memory gate before starting a worker.
//!
//! Fan-out of AI workers on one machine is gated by memory only, never by CPU. A lead calls
//! `cida admit --class <name>` before starting a worker; it answers allow or refuse, with the
//! reason and every number it read. Exit code: 0 allow, 1 refuse, 2 usage error.
//!
//! The pure core is [`decide`]: a [`probe::Snapshot`], [`Settings`], a [`Request`] and a
//! [`PeakSource`] in, a [`Decision`] out, no I/O. [`probe::ProcProbe`] reads `/proc` and the
//! caller's cgroup; [`peaks`] keeps the recorded peaks of finished runs.
//!
//! `cida admit record --class <name> (--peak-mib <n> | --peak-kib <n> | --from-cgroup <dir>)`
//! records the peak of a finished worker so later admissions measure against it.
//!
//! Slice 2 adds [`reservations`], [`run`], [`watch`], [`units`] and [`events`]: `admit run`
//! starts a worker in a transient scope admit itself created (`admit enter` runs inside it
//! and arms the reservation), and the watcher stops ONLY such a scope — eligibility by
//! exclusion (pid trees, attached cgroups, pre-existing scopes) is gone by construction.

pub mod events;
pub mod peaks;
pub mod probe;
pub mod reservations;
pub mod run;
pub mod units;
pub mod watch;

use probe::{Probe, ProcProbe, Snapshot};
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

/// Every limit of the gate. Each is settable by flag (shown in the README table) or by the
/// environment variable `CIDA_ADMIT_<NAME>`; the flag wins over the environment.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// Memory kept for the services of the machine, in MiB. Taken from today's hand rule
    /// (16 GiB): admission must never be able to starve the machine itself into swapping.
    pub reserve_mib: u64,
    /// How much of the ARC above its floor counts as available, in percent. The ARC is given
    /// back more slowly than a link step grabs memory, so only half of it is credited
    /// (from the hand rule).
    pub arc_credit_percent: u64,
    /// Refuse at or above this memory pressure (`some`, `avg60`, percent). From the hand
    /// rule: 1 % of runnable time stalled on memory over a minute means the cache is
    /// already being fought over.
    pub pressure_avg60_gate: f64,
    /// Refuse at or above this short-term memory pressure (`some`, `avg10`, percent).
    /// Catches a spike the 60 s average has not shown yet.
    pub pressure_avg10_gate: f64,
    /// File-page working-set refaults per second at which admission is refused — but
    /// only together with real memory pressure (`psi_some_avg10` at or above
    /// `pressure_avg10_gate`); the `refaults` reason is therefore never alone, always
    /// accompanied by `pressure`. Refaults alone do not refuse: one cargo build on an
    /// idle machine reads over 1600 per second, so refaults alone would refuse exactly
    /// when we work. 500 pages is about 2 MiB/s of re-read working set; a start value,
    /// to be tuned from measurements.
    pub refault_gate_per_s: f64,
    /// Swap-outs per second at which admission is refused — but only together with
    /// real memory pressure (`psi_some_avg10` at or above `pressure_avg10_gate`);
    /// the `swapping` reason is therefore never alone, always accompanied by
    /// `pressure`. Swap-out alone does not refuse: a machine can swap thousands of
    /// pages per second harmlessly while it has memory to spare, so swapping alone
    /// would refuse exactly when it is harmless. Swap usage is never read; only
    /// the rate counts. 1000 pages per second is a start value, to be tuned from
    /// measurements.
    pub swapout_gate_per_s: f64,
    /// The time, in milliseconds, between the two reads of the refault counter. One second
    /// makes the rate a per-second reading instead of a guess from a single counter value.
    pub refault_window_ms: u64,
    /// Peak, in MiB, of a known class when no measurement exists yet: the hand rule's
    /// 3 GiB per builder.
    pub default_peak_mib: u64,
    /// Peak, in MiB, assumed for a class that has neither a measurement nor a `--peak-mib`.
    /// Such a class is only ever admitted alone (one start per reading), because 8 GiB is
    /// a guess, not a measurement.
    pub unmeasured_peak_mib: u64,
    /// A measured peak is multiplied by this percent before it is used: a later run can be
    /// larger than the earlier ones, so the worst seen so far gets a 20 % margin.
    pub peak_margin_percent: u64,
    /// The measured peak of a class is the largest of its last N recorded runs. Ten runs
    /// keep the estimate recent without one old outlier freezing the gate for good.
    pub peak_window: usize,
    /// How long, in seconds, a pending reservation (admitted, scope not yet armed) keeps
    /// counting against the budget. It only cleans up a start that never armed: arming
    /// replaces this timer with the growth window below.
    pub reservation_ttl_s: u64,
    /// A worker may exceed its declared peak by this percent before it is stopped. A declared
    /// peak is an estimate, so the stop is for runaways, not for small overruns: half again.
    pub stop_factor_percent: u64,
    /// Consecutive over-threshold evaluations before a scope is stopped, so one spike of a
    /// link step does not kill a worker.
    pub stop_samples: u32,
    /// Seconds between TERM and KILL: time for TERM to let a process write what it holds.
    /// One shared grace for every scope stopped in the same wake-up.
    pub grace_s: u64,
    /// The classes the watcher may stop at all. Classes not listed are reserved and run in a
    /// scope, but get no `MemoryHigh` and no stop.
    pub stoppable_classes: Vec<String>,
    /// The program run once per stop with the stop line as its single argument. Default
    /// none: no `notify-send` by default any more.
    pub notify_cmd: Option<String>,
    /// How long, in seconds, after arming an armed reservation keeps counting the unused
    /// part of its peak against the budget. A slow-starting worker is thus never
    /// un-reserved by a timer inside its window; after it, its real use is already in
    /// MemAvailable and it counts 0.
    pub growth_window_s: u64,
    /// Milliseconds later the watcher re-checks a scope that is over its threshold but has
    /// not yet reached `stop_samples`. This is the watcher's only timer besides pending
    /// expiry, and it exists only while a scope is over its threshold.
    pub confirm_interval_ms: u64,
    /// Where the watcher appends one line per stop (with an ISO-8601 timestamp). As a setting
    /// it is the flag/env value verbatim; empty/unset means `<state_dir>/stops.log`.
    pub stops_file: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            reserve_mib: 16384,
            arc_credit_percent: 50,
            pressure_avg60_gate: 1.0,
            pressure_avg10_gate: 5.0,
            refault_gate_per_s: 500.0,
            swapout_gate_per_s: 1000.0,
            refault_window_ms: 1000,
            default_peak_mib: 3072,
            unmeasured_peak_mib: 8192,
            peak_margin_percent: 120,
            peak_window: 10,
            reservation_ttl_s: 300,
            stop_factor_percent: 150,
            stop_samples: 2,
            grace_s: 10,
            stoppable_classes: vec![
                "agent".to_string(),
                "builder".to_string(),
                "reviewer".to_string(),
            ],
            notify_cmd: None,
            growth_window_s: 900,
            confirm_interval_ms: 1000,
            stops_file: None,
        }
    }
}

impl Settings {
    fn validate(&self) -> Result<(), String> {
        let bad = |what: &str| Err(format!("{what} is out of range"));
        if self.arc_credit_percent > 100 {
            return bad("arc_credit_percent");
        }
        if !self.pressure_avg60_gate.is_finite() || self.pressure_avg60_gate < 0.0 {
            return bad("pressure_avg60_gate");
        }
        if !self.pressure_avg10_gate.is_finite() || self.pressure_avg10_gate < 0.0 {
            return bad("pressure_avg10_gate");
        }
        if !self.refault_gate_per_s.is_finite() || self.refault_gate_per_s < 0.0 {
            return bad("refault_gate_per_s");
        }
        if !self.swapout_gate_per_s.is_finite() || self.swapout_gate_per_s < 0.0 {
            return bad("swapout_gate_per_s");
        }
        if self.peak_margin_percent == 0 {
            return bad("peak_margin_percent");
        }
        if self.peak_window == 0 {
            return bad("peak_window");
        }
        if self.stop_factor_percent < 100 {
            return bad("stop_factor_percent");
        }
        if self.stop_samples == 0 {
            return bad("stop_samples");
        }
        if self.confirm_interval_ms == 0 {
            return bad("confirm_interval_ms");
        }
        if self.grace_s == 0 {
            return bad("grace_s");
        }
        Ok(())
    }

    /// Defaults overlaid with the `CIDA_ADMIT_<NAME>` environment variables.
    pub fn from_env() -> Result<Settings, String> {
        let mut s = Settings::default();
        let take_u64 = |env: &str, slot: &mut u64| -> Result<(), String> {
            match std::env::var(env) {
                Ok(v) if !v.trim().is_empty() => {
                    *slot = v
                        .trim()
                        .parse::<u64>()
                        .map_err(|_| format!("{env} value '{v}' is not a number"))?;
                    Ok(())
                }
                _ => Ok(()),
            }
        };
        let take_f64 = |env: &str, slot: &mut f64| -> Result<(), String> {
            match std::env::var(env) {
                Ok(v) if !v.trim().is_empty() => {
                    *slot = v
                        .trim()
                        .parse::<f64>()
                        .map_err(|_| format!("{env} value '{v}' is not a number"))?;
                    Ok(())
                }
                _ => Ok(()),
            }
        };
        take_u64("CIDA_ADMIT_RESERVE_MIB", &mut s.reserve_mib)?;
        take_u64("CIDA_ADMIT_ARC_CREDIT_PERCENT", &mut s.arc_credit_percent)?;
        take_f64("CIDA_ADMIT_PRESSURE_AVG60_GATE", &mut s.pressure_avg60_gate)?;
        take_f64("CIDA_ADMIT_PRESSURE_AVG10_GATE", &mut s.pressure_avg10_gate)?;
        take_f64("CIDA_ADMIT_REFAULT_GATE_PER_S", &mut s.refault_gate_per_s)?;
        take_f64("CIDA_ADMIT_SWAPOUT_GATE_PER_S", &mut s.swapout_gate_per_s)?;
        take_u64("CIDA_ADMIT_REFAULT_WINDOW_MS", &mut s.refault_window_ms)?;
        take_u64("CIDA_ADMIT_DEFAULT_PEAK_MIB", &mut s.default_peak_mib)?;
        take_u64("CIDA_ADMIT_UNMEASURED_PEAK_MIB", &mut s.unmeasured_peak_mib)?;
        take_u64("CIDA_ADMIT_PEAK_MARGIN_PERCENT", &mut s.peak_margin_percent)?;
        match std::env::var("CIDA_ADMIT_PEAK_WINDOW") {
            Ok(v) if !v.trim().is_empty() => {
                s.peak_window = v
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| format!("CIDA_ADMIT_PEAK_WINDOW value '{v}' is not a number"))?;
            }
            _ => {}
        }
        take_u64("CIDA_ADMIT_RESERVATION_TTL_S", &mut s.reservation_ttl_s)?;
        take_u64("CIDA_ADMIT_STOP_FACTOR_PERCENT", &mut s.stop_factor_percent)?;
        match std::env::var("CIDA_ADMIT_STOP_SAMPLES") {
            Ok(v) if !v.trim().is_empty() => {
                s.stop_samples = v
                    .trim()
                    .parse::<u32>()
                    .map_err(|_| format!("CIDA_ADMIT_STOP_SAMPLES value '{v}' is not a number"))?;
            }
            _ => {}
        }
        take_u64("CIDA_ADMIT_GROWTH_WINDOW_S", &mut s.growth_window_s)?;
        take_u64("CIDA_ADMIT_CONFIRM_INTERVAL_MS", &mut s.confirm_interval_ms)?;
        if let Ok(v) = std::env::var("CIDA_ADMIT_STOPS_FILE") {
            if !v.trim().is_empty() {
                s.stops_file = Some(v);
            }
        }
        take_u64("CIDA_ADMIT_GRACE_S", &mut s.grace_s)?;
        if let Ok(v) = std::env::var("CIDA_ADMIT_STOPPABLE_CLASSES") {
            if !v.trim().is_empty() {
                s.stoppable_classes = v
                    .split(',')
                    .map(|c| c.trim().to_string())
                    .filter(|c| !c.is_empty())
                    .collect();
            }
        }
        if let Ok(v) = std::env::var("CIDA_ADMIT_NOTIFY_CMD") {
            if !v.trim().is_empty() {
                s.notify_cmd = Some(v);
            }
        }
        s.validate()?;
        Ok(s)
    }

    pub(crate) fn window_pub(&self) -> Duration {
        self.window()
    }
    fn window(&self) -> Duration {
        Duration::from_millis(self.refault_window_ms)
    }

    fn reserve_kib(&self) -> u64 {
        self.reserve_mib.saturating_mul(1024)
    }
}

/// One admission request: what the lead asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub class: String,
    /// The declared peak of one worker in MiB (`--peak-mib` wins over the state file).
    pub peak_mib: Option<u64>,
    /// How many starts the lead wants. A caller that wants an unmeasured class
    /// admitted alone asks once with `want = n` (the unmeasured cap applies per
    /// call, so asking with `want = 1` per start never sees "alone"; only the
    /// reservation then limits it).
    pub want: u64,
    /// Slots of this kind of work a caller may always claim under pressure: when the
    /// normal grant falls below `min(want, floor_slots - running_slots)`, at least one
    /// refusal reason is listed, and every listed reason is pressure, memory, refaults
    /// or swapping, the grant is raised to that minimum (`Decision::floored`). An empty
    /// reason list is not a refusal, so a partial grant with no reason is never raised.
    /// cida does not know classes, so the
    /// caller decides the floor: a caller that must never be starved asks with a
    /// floor of a few slots, and every other caller passes 0. A refusal for any
    /// other reason (a caller limit, an unreadable signal, anything else) is never
    /// floored.
    pub floor_slots: u64,
    /// How many of the floored kind of work are already running; the floor still
    /// owed is `floor_slots.saturating_sub(running_slots)`.
    pub running_slots: u64,
    /// The caller's cgroup (`--cgroup`): a cgroup directory or a cgroupfs path.
    pub cgroup: Option<PathBuf>,
    pub state_dir: PathBuf,
    pub json: bool,
    /// What live reservations already count against the budget, in KiB (slice 2).
    pub reserved_kib: u64,
}

/// Where the peak used for one worker of the class came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeakSource {
    Declared(u64),
    Measured { kib: u64, runs: usize },
    Default(u64),
    Unmeasured(u64),
}

impl PeakSource {
    pub fn kib(&self) -> u64 {
        match *self {
            PeakSource::Declared(k) | PeakSource::Default(k) | PeakSource::Unmeasured(k) => k,
            PeakSource::Measured { kib, .. } => kib,
        }
    }

    /// The name printed in the JSON output.
    pub fn kind(&self) -> &'static str {
        match self {
            PeakSource::Declared(_) => "declared",
            PeakSource::Measured { .. } => "measured",
            PeakSource::Default(_) => "default",
            PeakSource::Unmeasured(_) => "unmeasured",
        }
    }

    pub fn is_unmeasured(&self) -> bool {
        matches!(self, PeakSource::Unmeasured(_))
    }

    fn describe(&self) -> String {
        let peak = format_gib(self.kib());
        match self {
            PeakSource::Declared(_) => format!("{peak} declared"),
            PeakSource::Measured { runs, .. } => {
                if *runs == 1 {
                    format!("{peak} measured over 1 run")
                } else {
                    format!("{peak} measured over {runs} runs")
                }
            }
            PeakSource::Default(_) => format!("{peak} default (no measurement yet)"),
            PeakSource::Unmeasured(_) => {
                format!("{peak} unmeasured (assumed, admitted alone only)")
            }
        }
    }
}

/// The outcome of [`decide`]: every number that led to it, so both outputs print the same.
#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    pub allow: bool,
    pub granted: u64,
    /// Why admission is refused: `pressure`, `refaults`, `swapping`, `memory`,
    /// `caller-limit` (several at once are all listed). Empty when allowed without
    /// using the floor; listed reasons stay listed even when floored.
    pub reasons: Vec<String>,
    /// Whether the floor raised the grant above the normal grant (see
    /// [`Request::floor_slots`]). A floored grant is allowed, with its reasons kept.
    pub floored: bool,
    pub peak_source: PeakSource,
    pub peak_kib: u64,
    pub reserve_kib: u64,
    /// What live reservations counted against the budget, in KiB.
    pub reserved_kib: u64,
    /// The credited part of the reclaimable ARC, in KiB.
    pub arc_credit_kib: u64,
    /// `mem_available + arc_credit - reserve`, in KiB; negative when the reserve alone
    /// does not fit.
    pub budget_kib: i128,
    /// Whole peaks that fit in the budget.
    pub slots: u64,
    /// Whole peaks that fit under the caller's cgroup limit; `None` without a limit.
    pub caller_slots: Option<u64>,
    /// `limit - current` of the caller's cgroup in KiB; `None` without both numbers.
    pub caller_room_kib: Option<i128>,
}

/// The pure decision: no I/O. Every check is collected as a reason (the lead wants every
/// number), in the order pressure, refaults, memory budget, caller limit.
pub fn decide_with_reserved(
    snapshot: &Snapshot,
    settings: &Settings,
    request: &Request,
    peak: PeakSource,
    reserved_kib: u64,
) -> Decision {
    let peak_kib = peak.kib().max(1);
    let mut reasons: Vec<String> = Vec::new();

    let pressure = snapshot.psi_some_avg60 >= settings.pressure_avg60_gate
        || snapshot.psi_some_avg10 >= settings.pressure_avg10_gate;
    if pressure {
        reasons.push("pressure".to_string());
    }
    // Refaults refuse only under real memory pressure: one cargo build on an idle
    // machine reads over 1600/s, so refaults alone would refuse exactly when we work.
    // The psi_avg10 gate is the real-pressure half; `refaults` is never alone.
    if let Some(rate) = snapshot.refaults_per_s {
        if rate >= settings.refault_gate_per_s
            && snapshot.psi_some_avg10 >= settings.pressure_avg10_gate
        {
            reasons.push("refaults".to_string());
        }
    }
    // Swap-outs refuse only under real memory pressure, for the same reason as
    // refaults: a machine can swap thousands of pages per second harmlessly while
    // it has memory to spare. Swap usage is never read; only the rate counts.
    if let Some(rate) = snapshot.swapout_per_s {
        if rate >= settings.swapout_gate_per_s
            && snapshot.psi_some_avg10 >= settings.pressure_avg10_gate
        {
            reasons.push("swapping".to_string());
        }
    }

    let arc_credit_kib =
        ((snapshot.arc_reclaimable() as u128 * settings.arc_credit_percent as u128) / 100)
            .min(u64::MAX as u128) as u64;
    let reserve_kib = settings.reserve_kib();
    let budget_kib = snapshot.mem_available as i128 + arc_credit_kib as i128
        - reserve_kib as i128
        - reserved_kib as i128;
    let slots = whole_peaks(budget_kib, peak_kib);
    if slots == 0 {
        reasons.push("memory".to_string());
    }

    let (caller_slots, caller_room_kib) = match snapshot.caller_limit {
        Some(limit) => match snapshot.caller_current {
            Some(current) => {
                let room = limit as i128 - current as i128;
                let s = whole_peaks(room, peak_kib);
                if s == 0 {
                    reasons.push("caller-limit".to_string());
                }
                (Some(s), Some(room))
            }
            // A limit we cannot measure our room against: fail closed.
            None => {
                reasons.push("caller-limit".to_string());
                (Some(0), None)
            }
        },
        None => (None, None),
    };

    let mut granted = request
        .want
        .min(slots)
        .min(caller_slots.unwrap_or(u64::MAX));
    if peak.is_unmeasured() {
        granted = granted.min(1);
    }
    if !reasons.is_empty() {
        granted = 0;
    }
    // The floor: under pressure, memory, refaults or swapping alone, a caller that
    // must never be starved still claims its floor. Any other reason (a caller
    // limit, an unreadable signal, anything else) is never floored. The reasons
    // stay listed and every number stays printed. The floor applies only to a
    // refusal: an empty reason list means nothing was refused, so a partial
    // grant (for example one slot of budget, or the unmeasured cap of 1) is
    // never raised by the floor.
    let floor_due = request
        .want
        .min(request.floor_slots.saturating_sub(request.running_slots));
    let floored = granted < floor_due
        && !reasons.is_empty()
        && reasons
            .iter()
            .all(|r| matches!(r.as_str(), "pressure" | "memory" | "refaults" | "swapping"));
    if floored {
        granted = floor_due;
    }
    let allow = granted >= 1 && (reasons.is_empty() || floored);

    Decision {
        allow,
        granted,
        reasons,
        floored,
        peak_source: peak,
        peak_kib,
        reserve_kib,
        reserved_kib,
        arc_credit_kib,
        budget_kib,
        slots,
        caller_slots,
        caller_room_kib,
    }
}

/// [`decide_with_reserved`] with no reservations yet counted (slice 1 behaviour).
pub fn decide(
    snapshot: &Snapshot,
    settings: &Settings,
    request: &Request,
    peak: PeakSource,
) -> Decision {
    decide_with_reserved(snapshot, settings, request, peak, request.reserved_kib)
}

/// Whole peaks that fit in `room_kib` (0 when the room is negative or less than one peak).
fn whole_peaks(room_kib: i128, peak_kib: u64) -> u64 {
    if room_kib < peak_kib as i128 {
        return 0;
    }
    ((room_kib / peak_kib as i128).min(u64::MAX as i128)) as u64
}

/// The peak to decide with: `--peak-mib` wins, then the measured peak of the state file, then
/// the default for a class the state file knows, then the unmeasured assumption.
pub fn resolve_peak(request: &Request, settings: &Settings, state: &peaks::Peaks) -> PeakSource {
    if let Some(mib) = request.peak_mib {
        return PeakSource::Declared(mib.saturating_mul(1024));
    }
    if let Some((kib, runs)) = state.measured(&request.class, settings) {
        return PeakSource::Measured { kib, runs };
    }
    if state.classes.contains_key(&request.class) {
        return PeakSource::Default(settings.default_peak_mib.saturating_mul(1024));
    }
    PeakSource::Unmeasured(settings.unmeasured_peak_mib.saturating_mul(1024))
}

/// The state directory: `--state-dir`, else `$CIDA_ADMIT_STATE`, else
/// `$XDG_STATE_HOME/cida/admit`, else `$HOME/.local/state/cida/admit`.
pub fn default_state_dir(
    flag: Option<&PathBuf>,
    env_state: Option<String>,
    xdg: Option<String>,
    home: Option<String>,
) -> PathBuf {
    if let Some(p) = flag {
        return p.clone();
    }
    if let Some(v) = env_state.filter(|v| !v.trim().is_empty()) {
        return PathBuf::from(v);
    }
    if let Some(v) = xdg.filter(|v| !v.trim().is_empty()) {
        return PathBuf::from(v).join("cida").join("admit");
    }
    if let Some(v) = home.filter(|v| !v.trim().is_empty()) {
        return PathBuf::from(v)
            .join(".local")
            .join("state")
            .join("cida")
            .join("admit");
    }
    PathBuf::from(".local")
        .join("state")
        .join("cida")
        .join("admit")
}

fn state_dir_from(flag: Option<&PathBuf>) -> PathBuf {
    default_state_dir(
        flag,
        std::env::var("CIDA_ADMIT_STATE").ok(),
        std::env::var("XDG_STATE_HOME").ok(),
        std::env::var("HOME").ok(),
    )
}

// ---------- formatting ----------

fn gib(kib: f64) -> f64 {
    kib / 1048576.0
}

fn format_gib(kib: u64) -> String {
    format!("{:.1} GiB", gib(kib as f64))
}

fn format_gib_signed(kib: i128) -> String {
    format!("{:.1} GiB", gib(kib as f64))
}

fn format_rate(rate: f64) -> String {
    let text = format!("{rate:.1}");
    text.strip_suffix(".0").unwrap_or(&text).to_string()
}

fn budget_text(snapshot: &Snapshot, settings: &Settings, d: &Decision) -> String {
    let budget = format!(
        "budget {} = available {}",
        format_gib_signed(d.budget_kib),
        format_gib(snapshot.mem_available)
    );
    let reserved_part = if d.reserved_kib > 0 {
        format!(" - reserved {}", format_gib(d.reserved_kib))
    } else {
        String::new()
    };
    if snapshot.arc_available() {
        format!(
            "{budget} + {} % of {} arc above its floor - reserve {}{}",
            settings.arc_credit_percent,
            format_gib(snapshot.arc_reclaimable()),
            format_gib(d.reserve_kib),
            reserved_part
        )
    } else {
        format!(
            "{budget} - reserve {}{}; arc: not available",
            format_gib(d.reserve_kib),
            reserved_part
        )
    }
}

fn caller_text(snapshot: &Snapshot, d: &Decision) -> String {
    let used = match snapshot.caller_current {
        Some(current) => format!("caller cgroup {} used", format_gib(current)),
        None => "caller cgroup usage unreadable".to_string(),
    };
    match snapshot.caller_limit {
        Some(limit) => {
            let slots = d.caller_slots.unwrap_or(0);
            format!(
                "{used}, limit {}; {} by caller limit",
                format_gib(limit),
                plural(slots, "slot")
            )
        }
        None => format!("{used}, no limit"),
    }
}

fn plural(n: u64, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}

/// The one-line text verdict plus its numbers, e.g.
/// `allow 3 of 3 (class builder, peak 3.0 GiB measured over 4 runs): budget ...; ...`.
pub fn format_text(
    snapshot: &Snapshot,
    settings: &Settings,
    request: &Request,
    d: &Decision,
) -> String {
    let head = if d.allow {
        format!("allow {} of {}", d.granted, request.want)
    } else if d.reasons.is_empty() {
        "refuse".to_string()
    } else {
        format!("refuse ({})", d.reasons.join(", "))
    };
    let head = if d.floored {
        format!("{head} (floored)")
    } else {
        head
    };
    let refaults = match snapshot.refaults_per_s {
        Some(rate) => format!("refaults {}/s", format_rate(rate)),
        None => "refaults: not available".to_string(),
    };
    let swapping = match snapshot.swapout_per_s {
        Some(rate) => format!("swapping {}/s", format_rate(rate)),
        None => "swapping: not available".to_string(),
    };
    format!(
        "{head} (class {}, peak {}): {}; pressure avg10 {:.2} % avg60 {:.2} %; {}; {}; {}",
        request.class,
        d.peak_source.describe(),
        budget_text(snapshot, settings, d),
        snapshot.psi_some_avg10,
        snapshot.psi_some_avg60,
        refaults,
        swapping,
        caller_text(snapshot, d)
    )
}

fn opt_u64(v: Option<u64>) -> serde_json::Value {
    match v {
        Some(n) => serde_json::Value::from(n),
        None => serde_json::Value::Null,
    }
}

pub(crate) fn settings_value_pub(s: &Settings) -> serde_json::Value {
    settings_value(s)
}
fn settings_value(s: &Settings) -> serde_json::Value {
    serde_json::json!({
        "reserve_mib": s.reserve_mib,
        "arc_credit_percent": s.arc_credit_percent,
        "pressure_avg60_gate": s.pressure_avg60_gate,
        "pressure_avg10_gate": s.pressure_avg10_gate,
        "refault_gate_per_s": s.refault_gate_per_s,
        "swapout_gate_per_s": s.swapout_gate_per_s,
        "refault_window_ms": s.refault_window_ms,
        "default_peak_mib": s.default_peak_mib,
        "unmeasured_peak_mib": s.unmeasured_peak_mib,
        "peak_margin_percent": s.peak_margin_percent,
        "peak_window": s.peak_window,
        "reservation_ttl_s": s.reservation_ttl_s,
        "stop_factor_percent": s.stop_factor_percent,
        "stop_samples": s.stop_samples,
        "growth_window_s": s.growth_window_s,
        "confirm_interval_ms": s.confirm_interval_ms,
        "stops_file": match &s.stops_file { Some(f) => serde_json::json!(f), None => serde_json::Value::Null },
        "grace_s": s.grace_s,
        "stoppable_classes": s.stoppable_classes,
        "notify_cmd": match &s.notify_cmd {
            Some(c) => serde_json::json!(c),
            None => serde_json::Value::Null,
        },
    })
}

/// The JSON verdict: `verdict`, `granted`, `reasons`, `peak_source`, `peak_kib` and every
/// input and derived number. The same numbers as the text output.
pub fn format_json(
    snapshot: &Snapshot,
    settings: &Settings,
    request: &Request,
    d: &Decision,
) -> serde_json::Value {
    let peak_runs = match d.peak_source {
        PeakSource::Measured { runs, .. } => serde_json::Value::from(runs),
        _ => serde_json::Value::Null,
    };
    serde_json::json!({
        "verdict": if d.allow { "allow" } else { "refuse" },
        "granted": d.granted,
        "want": request.want,
        "floored": d.floored,
        "reasons": d.reasons,
        "class": request.class,
        "peak_source": d.peak_source.kind(),
        "peak_runs": peak_runs,
        "peak_kib": d.peak_kib,
        "mem_available_kib": snapshot.mem_available,
        "arc_available": snapshot.arc_available(),
        "arc_size_kib": opt_u64(snapshot.arc_size),
        "arc_c_min_kib": opt_u64(snapshot.arc_c_min),
        "arc_reclaimable_kib": snapshot.arc_reclaimable(),
        "arc_credit_kib": d.arc_credit_kib,
        "reserve_kib": d.reserve_kib,
        "reserved_kib": d.reserved_kib,
        "budget_kib": d.budget_kib,
        "slots": d.slots,
        "psi_some_avg10": snapshot.psi_some_avg10,
        "psi_some_avg60": snapshot.psi_some_avg60,
        "refaults_per_s": match snapshot.refaults_per_s {
            Some(r) => serde_json::json!(r),
            None => serde_json::Value::Null,
        },
        "swapout_per_s": match snapshot.swapout_per_s {
            Some(r) => serde_json::json!(r),
            None => serde_json::Value::Null,
        },
        "caller_cgroup_path": match &snapshot.caller_cgroup_path {
            Some(p) => serde_json::json!(p),
            None => serde_json::Value::Null,
        },
        "caller_current_kib": opt_u64(snapshot.caller_current),
        "caller_limit_kib": opt_u64(snapshot.caller_limit),
        "caller_room_kib": match d.caller_room_kib {
            Some(r) => serde_json::json!(r),
            None => serde_json::Value::Null,
        },
        "caller_slots": match d.caller_slots {
            Some(n) => serde_json::json!(n),
            None => serde_json::Value::Null,
        },
        "settings": settings_value(settings),
    })
}

// ---------- the program ----------

const USAGE: &str = "usage: cida admit --class <name> [--peak-mib <n>] [--want <n>] [--floor-slots <n>] [--running-slots <n>] [--cgroup <path>] [--state-dir <dir>] [--json]\nusage: cida admit record --class <name> (--peak-mib <n> | --peak-kib <n> | --from-cgroup <dir>) [--state-dir <dir>]\nusage: cida admit run --class <name> [--peak-mib <n>] [--state-dir <dir>] [--json] -- <command> [args...]\nusage: cida admit list [--json] [--state-dir <dir>]\nusage: cida admit watch [--dry-run] [--once] [--confirm-now] [--log <file>] [--state-dir <dir>]\n(internal: cida admit enter --id <id> --state-dir <dir> -- <command...>)\n(remaining admit settings: flags --reserve-mib --arc-credit-percent --pressure-avg60-gate --pressure-avg10-gate --refault-gate-per-s --swapout-gate-per-s --refault-window-ms --default-peak-mib --unmeasured-peak-mib --peak-margin-percent --peak-window --reservation-ttl-s --growth-window-s --confirm-interval-ms --stop-factor-percent --stop-samples --grace-s --stoppable-classes --stops-file --notify-cmd, and CIDA_ADMIT_<NAME>; hidden: --proc-root <dir> --cgroup-root <dir> --systemd-run <path> --systemctl <path>)";

fn usage_err(msg: &str) -> i32 {
    eprintln!("cida admit: {msg}");
    eprintln!("{USAGE}");
    2
}

/// `--flag=value` becomes `--flag value`, so both spellings parse the same way.
fn expand_equals(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for a in args {
        if a.starts_with("--") {
            if let Some((flag, value)) = a.split_once('=') {
                out.push(flag.to_string());
                out.push(value.to_string());
                continue;
            }
        }
        out.push(a.clone());
    }
    out
}

struct Parsed {
    class: Option<String>,
    peak_mib: Option<u64>,
    peak_kib: Option<u64>,
    from_cgroup: Option<PathBuf>,
    want: u64,
    floor_slots: u64,
    running_slots: u64,
    cgroup: Option<PathBuf>,
    state_dir_flag: Option<PathBuf>,
    json: bool,
    proc_root: Option<PathBuf>,
    cgroup_root: Option<PathBuf>,
    settings: Settings,
    confirm_now: bool,
    systemd_run: Option<String>,
    systemctl: Option<String>,
    dry_run: bool,
    once: bool,
    log_path: Option<PathBuf>,
}

fn parse_args(args: &[String], mode: &str) -> Result<Parsed, String> {
    let record = mode == "record";
    let args = expand_equals(args);
    let mut settings = Settings::from_env()?;
    let mut p = Parsed {
        class: None,
        peak_mib: None,
        peak_kib: None,
        from_cgroup: None,
        want: 1,
        floor_slots: 0,
        running_slots: 0,
        cgroup: None,
        state_dir_flag: None,
        json: false,
        proc_root: None,
        cgroup_root: None,
        settings: Settings::default(),
        confirm_now: false,
        systemd_run: None,
        systemctl: None,
        dry_run: false,
        once: false,
        log_path: None,
    };
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].clone();
        let value = |i: &mut usize| -> Result<String, String> {
            let v = args
                .get(*i + 1)
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))?;
            *i += 1;
            Ok(v)
        };
        match flag.as_str() {
            "--class" => p.class = Some(value(&mut i)?),
            "--peak-mib" => {
                let v = value(&mut i)?;
                p.peak_mib = Some(
                    v.parse::<u64>()
                        .map_err(|_| format!("--peak-mib value '{v}' is not a number"))?,
                );
            }
            "--peak-kib" if record => {
                let v = value(&mut i)?;
                p.peak_kib = Some(
                    v.parse::<u64>()
                        .map_err(|_| format!("--peak-kib value '{v}' is not a number"))?,
                );
            }
            "--from-cgroup" if record => {
                p.from_cgroup = Some(PathBuf::from(value(&mut i)?));
            }
            "--want" if !record => {
                let v = value(&mut i)?;
                p.want = v
                    .parse::<u64>()
                    .map_err(|_| format!("--want value '{v}' is not a number"))?;
            }
            "--floor-slots" if !record => {
                let v = value(&mut i)?;
                p.floor_slots = v
                    .parse::<u64>()
                    .map_err(|_| format!("--floor-slots value '{v}' is not a number"))?;
            }
            "--running-slots" if !record => {
                let v = value(&mut i)?;
                p.running_slots = v
                    .parse::<u64>()
                    .map_err(|_| format!("--running-slots value '{v}' is not a number"))?;
            }
            "--cgroup" if !record => p.cgroup = Some(PathBuf::from(value(&mut i)?)),
            "--state-dir" => p.state_dir_flag = Some(PathBuf::from(value(&mut i)?)),
            "--json" if !record => p.json = true,
            "--proc-root" => p.proc_root = Some(PathBuf::from(value(&mut i)?)),
            "--cgroup-root" => p.cgroup_root = Some(PathBuf::from(value(&mut i)?)),
            "--systemd-run" => p.systemd_run = Some(value(&mut i)?),
            "--systemctl" => p.systemctl = Some(value(&mut i)?),
            "--confirm-now" if mode == "watch" => p.confirm_now = true,
            "--dry-run" if mode == "watch" => p.dry_run = true,
            "--once" if mode == "watch" => p.once = true,
            "--log" if mode == "watch" => p.log_path = Some(PathBuf::from(value(&mut i)?)),
            "--reserve-mib" => {
                let v = value(&mut i)?;
                settings.reserve_mib = v
                    .parse::<u64>()
                    .map_err(|_| format!("--reserve-mib value '{v}' is not a number"))?;
            }
            "--arc-credit-percent" => {
                let v = value(&mut i)?;
                settings.arc_credit_percent = v
                    .parse::<u64>()
                    .map_err(|_| format!("--arc-credit-percent value '{v}' is not a number"))?;
            }
            "--pressure-avg60-gate" => {
                let v = value(&mut i)?;
                settings.pressure_avg60_gate = v
                    .parse::<f64>()
                    .map_err(|_| format!("--pressure-avg60-gate value '{v}' is not a number"))?;
            }
            "--pressure-avg10-gate" => {
                let v = value(&mut i)?;
                settings.pressure_avg10_gate = v
                    .parse::<f64>()
                    .map_err(|_| format!("--pressure-avg10-gate value '{v}' is not a number"))?;
            }
            "--refault-gate-per-s" => {
                let v = value(&mut i)?;
                settings.refault_gate_per_s = v
                    .parse::<f64>()
                    .map_err(|_| format!("--refault-gate-per-s value '{v}' is not a number"))?;
            }
            "--swapout-gate-per-s" => {
                let v = value(&mut i)?;
                settings.swapout_gate_per_s = v
                    .parse::<f64>()
                    .map_err(|_| format!("--swapout-gate-per-s value '{v}' is not a number"))?;
            }
            "--refault-window-ms" => {
                let v = value(&mut i)?;
                settings.refault_window_ms = v
                    .parse::<u64>()
                    .map_err(|_| format!("--refault-window-ms value '{v}' is not a number"))?;
            }
            "--default-peak-mib" => {
                let v = value(&mut i)?;
                settings.default_peak_mib = v
                    .parse::<u64>()
                    .map_err(|_| format!("--default-peak-mib value '{v}' is not a number"))?;
            }
            "--unmeasured-peak-mib" => {
                let v = value(&mut i)?;
                settings.unmeasured_peak_mib = v
                    .parse::<u64>()
                    .map_err(|_| format!("--unmeasured-peak-mib value '{v}' is not a number"))?;
            }
            "--peak-margin-percent" => {
                let v = value(&mut i)?;
                settings.peak_margin_percent = v
                    .parse::<u64>()
                    .map_err(|_| format!("--peak-margin-percent value '{v}' is not a number"))?;
            }
            "--peak-window" => {
                let v = value(&mut i)?;
                settings.peak_window = v
                    .parse::<usize>()
                    .map_err(|_| format!("--peak-window value '{v}' is not a number"))?;
            }
            "--reservation-ttl-s" => {
                let v = value(&mut i)?;
                settings.reservation_ttl_s = v
                    .parse::<u64>()
                    .map_err(|_| format!("--reservation-ttl-s value '{v}' is not a number"))?;
            }
            "--stop-factor-percent" => {
                let v = value(&mut i)?;
                settings.stop_factor_percent = v
                    .parse::<u64>()
                    .map_err(|_| format!("--stop-factor-percent value '{v}' is not a number"))?;
            }
            "--stop-samples" => {
                let v = value(&mut i)?;
                settings.stop_samples = v
                    .parse::<u32>()
                    .map_err(|_| format!("--stop-samples value '{v}' is not a number"))?;
            }
            "--grace-s" => {
                let v = value(&mut i)?;
                settings.grace_s = v
                    .parse::<u64>()
                    .map_err(|_| format!("--grace-s value '{v}' is not a number"))?;
            }
            "--stoppable-classes" => {
                let v = value(&mut i)?;
                settings.stoppable_classes = v
                    .split(',')
                    .map(|c| c.trim().to_string())
                    .filter(|c| !c.is_empty())
                    .collect();
            }
            "--notify-cmd" => {
                let v = value(&mut i)?;
                settings.notify_cmd = Some(v);
            }
            "--growth-window-s" => {
                let v = value(&mut i)?;
                settings.growth_window_s = v
                    .parse::<u64>()
                    .map_err(|_| format!("--growth-window-s value '{v}' is not a number"))?;
            }
            "--confirm-interval-ms" => {
                let v = value(&mut i)?;
                settings.confirm_interval_ms = v
                    .parse::<u64>()
                    .map_err(|_| format!("--confirm-interval-ms value '{v}' is not a number"))?;
            }
            "--stops-file" => {
                let v = value(&mut i)?;
                settings.stops_file = Some(v);
            }
            other => return Err(format!("unknown argument '{other}'")),
        }
        i += 1;
    }
    settings.validate()?;
    p.settings = settings;
    if record {
        let given = [
            p.peak_mib.is_some(),
            p.peak_kib.is_some(),
            p.from_cgroup.is_some(),
        ]
        .iter()
        .filter(|b| **b)
        .count();
        if given != 1 {
            return Err(
                "record needs exactly one of --peak-mib, --peak-kib, --from-cgroup".to_string(),
            );
        }
    }
    Ok(p)
}

fn print_line(line: &str) {
    let _ = writeln!(std::io::stdout(), "{line}");
}

fn proc_root_of(parsed: &Parsed) -> PathBuf {
    parsed
        .proc_root
        .clone()
        .unwrap_or_else(|| PathBuf::from("/proc"))
}
fn cgroup_root_of(parsed: &Parsed) -> PathBuf {
    parsed
        .cgroup_root
        .clone()
        .unwrap_or_else(|| PathBuf::from("/sys/fs/cgroup"))
}

/// Reserved KiB now, through the one reservations API (lock, load, count, prune
/// pendings). `proc_root` and `cgroup_root` are the roots the boot id and the armed
/// cgroups are read from (the CLI's hidden test roots; a library caller passes the
/// real `/proc` and cgroup roots, or `None` for the defaults).
///
/// Part of the library interface for a caller that owns its cgroup: count what live
/// reservations already count against the budget, so the next decision sees earlier
/// grants at once (see [`reserve`], [`arm`] and [`release`]).
pub fn reserved_now_count(
    state_dir: &std::path::Path,
    settings: &Settings,
    proc_root: Option<&std::path::Path>,
    cgroup_root: Option<&std::path::Path>,
) -> u64 {
    let proc_root = proc_root
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("/proc"));
    let boot = reservations::current_boot_id(&proc_root);
    let now = reservations::now_epoch();
    let cg_root = cgroup_root
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("/sys/fs/cgroup"));
    reservations::with_reservations(state_dir, &boot, |res| {
        reservations::prune_expired_pending(res, now, settings.reservation_ttl_s);
        reservations::count_reserved_kib(res, settings, now, &cg_root)
    })
    .unwrap_or(0)
}

/// The CLI's form of [`reserved_now_count`], with its parsed roots.
fn reserved_now_count_parsed(
    state_dir: &std::path::Path,
    settings: &Settings,
    parsed: &Parsed,
) -> u64 {
    reserved_now_count(
        state_dir,
        settings,
        Some(&proc_root_of(parsed)),
        Some(&cgroup_root_of(parsed)),
    )
}

/// Push a `pending` reservation for an admitted start and return its id: the start
/// counts its full peak against the budget from now until it is armed or released
/// (see [`arm`] and [`release`]).
///
/// Library interface for a caller that owns its cgroup. A caller that must
/// decide with [`decide_with_reserved`] and then reserve should use
/// [`decide_and_reserve`] instead: it computes the reserved count, decides and
/// reserves under one lock, so two callers cannot decide on the same reserved
/// count and both reserve. Use `reserve` alone when the decision was already
/// made atomically (or no decision is needed). A pending reservation older than
/// `Settings::reservation_ttl_s` is dropped.
pub fn reserve(
    state_dir: &std::path::Path,
    boot_id: &str,
    owner_uid: u32,
    class: &str,
    peak_kib: u64,
    stop_kib: u64,
    now: i64,
) -> Result<String, String> {
    reservations::with_reservations(state_dir, boot_id, |res| {
        reservations::push_pending(res, class, peak_kib, stop_kib, owner_uid, boot_id, now)
    })
}

/// Decide with [`decide_with_reserved`] and, only when the decision allows,
/// reserve one start — under one reservations lock.
///
/// The reserved count is computed inside the same lock section as the decision
/// and the push, so two callers cannot both decide on the same reserved count
/// and both reserve (the race `admit run`'s single critical section prevents).
/// Returns the decision and, when it allows, the new reservation id (`None` on
/// refusal, when nothing is pushed). One reservation is pushed per allowing
/// call, for [`Decision::peak_kib`] against the budget; a caller wanting
/// several starts asks with `want` and reserves the granted starts itself only
/// after an allowing decision made atomically — for the common want-1 case this
/// entry point is the whole gate.
///
/// Signature choice: direct arguments (state_dir, snapshot, settings, request,
/// peak, boot_id, owner_uid, stop_kib, cgroup_root, now) rather than a closure
/// around `with_reservations`, because the snapshot is taken before the lock
/// (it may sleep between counter reads) and the lock section must contain no
/// sleep and no spawn. Passing the snapshot in keeps that rule visible at the
/// call site, exactly as `admit run` does.
#[allow(clippy::too_many_arguments)]
pub fn decide_and_reserve(
    state_dir: &std::path::Path,
    snapshot: &Snapshot,
    settings: &Settings,
    request: &Request,
    peak: PeakSource,
    boot_id: &str,
    owner_uid: u32,
    stop_kib: u64,
    cgroup_root: Option<&std::path::Path>,
    now: i64,
) -> Result<(Decision, Option<String>), String> {
    let cg_root = cgroup_root
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("/sys/fs/cgroup"));
    reservations::with_reservations(state_dir, boot_id, |res| {
        reservations::prune_expired_pending(res, now, settings.reservation_ttl_s);
        let reserved_now = reservations::count_reserved_kib(res, settings, now, &cg_root);
        let decision = decide_with_reserved(snapshot, settings, request, peak, reserved_now);
        let id = if decision.allow && decision.granted >= 1 {
            Some(reservations::push_pending(
                res,
                &request.class,
                decision.peak_kib,
                stop_kib,
                owner_uid,
                boot_id,
                now,
            ))
        } else {
            None
        };
        (decision, id)
    })
}

/// Arm a pending reservation with no invocation id (`enter`/scope: the caller owns
/// its cgroup, so there is no unit to ask): the reservation now counts only
/// `max(0, peak − anon − shmem)` of its cgroup for the growth window, and the full
/// peak when the cgroup cannot be read. Returns `false` when the reservation is
/// gone, of another boot, or not pending.
pub fn arm(
    state_dir: &std::path::Path,
    boot_id: &str,
    id: &str,
    cgroup_path: &str,
) -> Result<bool, String> {
    reservations::with_reservations(state_dir, boot_id, |res| {
        match res.items.iter_mut().find(|r| r.id == id) {
            Some(r) if r.state == reservations::ResState::Pending => {
                r.state = reservations::ResState::Armed;
                r.cgroup = Some(cgroup_path.to_string());
                r.armed_at = Some(reservations::now_epoch());
                true
            }
            _ => false,
        }
    })
}

/// Release one reservation by id (the scope-end removal): from now on it counts
/// nothing against the budget. Returns whether it was there.
pub fn release(state_dir: &std::path::Path, boot_id: &str, id: &str) -> Result<bool, String> {
    reservations::remove_id(state_dir, boot_id, id)
}

/// `cida admit [--class <name> ...]`: the gate. Exit 0 allow, 1 refuse, 2 usage.
pub fn admit_main(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("record") => return record_main(&args[1..]),
        Some("run") => return run_main(&args[1..]),
        Some("enter") => return enter_main(&args[1..]),
        Some("list") => return list_main(&args[1..]),
        Some("watch") => return watch_main(&args[1..]),
        _ => {}
    }
    let parsed = match parse_args(args, "admit") {
        Ok(p) => p,
        Err(e) => return usage_err(&e),
    };
    let Some(class) = parsed.class.clone().filter(|c| !c.trim().is_empty()) else {
        return usage_err("--class <name> is required");
    };
    if parsed.want == 0 {
        return usage_err("--want needs at least 1");
    }
    if parsed.peak_mib == Some(0) {
        return usage_err("--peak-mib needs a positive number");
    }
    let settings = parsed.settings.clone();
    let state_dir = state_dir_from(parsed.state_dir_flag.as_ref());
    let reserved_kib = reserved_now_count_parsed(&state_dir, &settings, &parsed);
    let request = Request {
        class: class.clone(),
        peak_mib: parsed.peak_mib,
        want: parsed.want,
        floor_slots: parsed.floor_slots,
        running_slots: parsed.running_slots,
        cgroup: parsed.cgroup.clone(),
        state_dir: state_dir.clone(),
        json: parsed.json,
        reserved_kib,
    };
    let state = peaks::load(&state_dir);
    let peak = resolve_peak(&request, &settings, &state);
    let mut probe_impl = ProcProbe::new(proc_root_of(&parsed), cgroup_root_of(&parsed));
    probe_impl.cgroup_path = parsed.cgroup.clone();
    match probe_impl.snapshot(settings.window()) {
        Err(reason) => {
            if parsed.json {
                let doc = serde_json::json!({
                    "verdict": "refuse", "granted": 0, "want": request.want, "floored": false,
                    "reasons": [reason], "class": class, "peak_source": peak.kind(),
                    "peak_runs": serde_json::Value::Null, "peak_kib": peak.kib(),
                    "mem_available_kib": serde_json::Value::Null, "arc_available": false,
                    "arc_size_kib": serde_json::Value::Null, "arc_c_min_kib": serde_json::Value::Null,
                    "arc_reclaimable_kib": 0, "arc_credit_kib": 0,
                    "reserve_kib": settings.reserve_kib(), "budget_kib": serde_json::Value::Null,
                    "slots": 0, "psi_some_avg10": serde_json::Value::Null,
                    "psi_some_avg60": serde_json::Value::Null, "refaults_per_s": serde_json::Value::Null, "swapout_per_s": serde_json::Value::Null,
                    "swapout_per_s": serde_json::Value::Null,
                    "caller_cgroup_path": serde_json::Value::Null, "caller_current_kib": serde_json::Value::Null,
                    "caller_limit_kib": serde_json::Value::Null, "caller_room_kib": serde_json::Value::Null,
                    "caller_slots": serde_json::Value::Null, "reserved_kib": reserved_kib,
                    "settings": settings_value(&settings),
                });
                print_line(&doc.to_string());
            } else {
                print_line(&format!(
                    "refuse ({reason}) (class {class}, peak {}): memory facts unreadable, the gate fails closed",
                    peak.describe()
                ));
            }
            1
        }
        Ok(snapshot) => {
            let decision = decide_with_reserved(&snapshot, &settings, &request, peak, reserved_kib);
            if parsed.json {
                print_line(&format_json(&snapshot, &settings, &request, &decision).to_string());
            } else {
                print_line(&format_text(&snapshot, &settings, &request, &decision));
            }
            if decision.allow {
                0
            } else {
                1
            }
        }
    }
}

fn split_double_dash(args: &[String]) -> Result<(Vec<String>, Vec<String>), String> {
    let expanded = expand_equals(args);
    match expanded.iter().position(|a| a == "--") {
        Some(idx) => Ok((expanded[..idx].to_vec(), expanded[idx + 1..].to_vec())),
        None => Err("needs `-- <command> [args...]`".to_string()),
    }
}

fn run_main(args: &[String]) -> i32 {
    let (head, command) = match split_double_dash(args) {
        Ok(v) => v,
        Err(e) => return usage_err(&e),
    };
    if command.is_empty() {
        return usage_err("run needs a command after --");
    }
    let parsed = match parse_args(&head, "run") {
        Ok(p) => p,
        Err(e) => return usage_err(&e),
    };
    let Some(class) = parsed.class.clone().filter(|c| !c.trim().is_empty()) else {
        return usage_err("--class <name> is required");
    };
    if parsed.peak_mib == Some(0) {
        return usage_err("--peak-mib needs a positive number");
    }
    let settings = parsed.settings.clone();
    let state_dir = state_dir_from(parsed.state_dir_flag.as_ref());
    let request = Request {
        class,
        peak_mib: parsed.peak_mib,
        want: 1,
        floor_slots: parsed.floor_slots,
        running_slots: parsed.running_slots,
        cgroup: parsed.cgroup.clone(),
        state_dir: state_dir.clone(),
        json: parsed.json,
        reserved_kib: 0,
    };
    let mut probe_impl = ProcProbe::new(proc_root_of(&parsed), cgroup_root_of(&parsed));
    probe_impl.cgroup_path = parsed.cgroup.clone();
    let current_exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("cida"));
    // Hidden roots for `enter` ride along when given, so tests can fake cgroup//proc.
    let mut enter_extra: Vec<String> = Vec::new();
    if let Some(pr) = &parsed.proc_root {
        enter_extra.push("--proc-root".to_string());
        enter_extra.push(pr.to_string_lossy().into_owned());
    }
    if let Some(cr) = &parsed.cgroup_root {
        enter_extra.push("--cgroup-root".to_string());
        enter_extra.push(cr.to_string_lossy().into_owned());
    }
    if let Some(sc) = &parsed.systemctl {
        enter_extra.push("--systemctl".to_string());
        enter_extra.push(sc.clone());
    }
    let opts = run::RunToEnter {
        state_dir: state_dir.clone(),
        proc_root: proc_root_of(&parsed),
        cgroup_root: cgroup_root_of(&parsed),
        systemd_run: parsed
            .systemd_run
            .clone()
            .unwrap_or_else(|| "systemd-run".to_string()),
        systemctl: parsed
            .systemctl
            .clone()
            .unwrap_or_else(|| "systemctl".to_string()),
        current_exe,
        command,
        enter_extra,
    };
    let mut id_out: Option<String> = None;
    run::run_scope(&settings, &request, &probe_impl, &opts, &mut id_out)
}

fn enter_main(args: &[String]) -> i32 {
    let (head, command) = match split_double_dash(args) {
        Ok(v) => v,
        Err(e) => return usage_err(&e),
    };
    if command.is_empty() {
        return usage_err("enter needs a command after --");
    }
    // enter: --id <id> --state-dir <dir> [--proc-root] [--cgroup-root] [--systemctl] + settings flags
    let expanded = expand_equals(&head);
    let mut id: Option<String> = None;
    let mut state_flag: Option<PathBuf> = None;
    let mut proc_root: Option<PathBuf> = None;
    let mut cgroup_root: Option<PathBuf> = None;
    let mut systemctl: Option<String> = None;
    let mut settings = match Settings::from_env() {
        Ok(s) => s,
        Err(e) => return usage_err(&e),
    };
    let mut i = 0;
    while i < expanded.len() {
        let flag = expanded[i].clone();
        let take = |i: &mut usize| -> Result<String, String> {
            let v = expanded
                .get(*i + 1)
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))?;
            *i += 1;
            Ok(v)
        };
        match flag.as_str() {
            "--id" => match take(&mut i) {
                Ok(v) => id = Some(v),
                Err(e) => return usage_err(&e),
            },
            "--state-dir" => match take(&mut i) {
                Ok(v) => state_flag = Some(PathBuf::from(v)),
                Err(e) => return usage_err(&e),
            },
            "--proc-root" => match take(&mut i) {
                Ok(v) => proc_root = Some(PathBuf::from(v)),
                Err(e) => return usage_err(&e),
            },
            "--cgroup-root" => match take(&mut i) {
                Ok(v) => cgroup_root = Some(PathBuf::from(v)),
                Err(e) => return usage_err(&e),
            },
            "--systemctl" => match take(&mut i) {
                Ok(v) => systemctl = Some(v),
                Err(e) => return usage_err(&e),
            },
            "--peak-window" => match take(&mut i) {
                Ok(v) => match v.parse::<usize>() {
                    Ok(n) => settings.peak_window = n,
                    Err(_) => return usage_err("--peak-window value is not a number"),
                },
                Err(e) => return usage_err(&e),
            },
            other => return usage_err(&format!("unknown argument '{other}'")),
        }
        i += 1;
    }
    let Some(id) = id.filter(|c| !c.trim().is_empty()) else {
        return usage_err("--id <id> is required");
    };
    if let Err(e) = settings.validate() {
        return usage_err(&e);
    }
    let state_dir = state_dir_from(state_flag.as_ref());
    let proc_root = proc_root.unwrap_or_else(|| PathBuf::from("/proc"));
    let cgroup_root = cgroup_root.unwrap_or_else(|| PathBuf::from("/sys/fs/cgroup"));
    let systemctl = systemctl.unwrap_or_else(|| "systemctl".to_string());
    run::enter_scope(
        &id,
        &state_dir,
        &proc_root,
        &cgroup_root,
        &systemctl,
        &settings,
        &command,
    )
}

fn record_main(args: &[String]) -> i32 {
    let parsed = match parse_args(args, "record") {
        Ok(p) => p,
        Err(e) => return usage_err(&e),
    };
    let Some(class) = parsed.class.clone().filter(|c| !c.trim().is_empty()) else {
        return usage_err("--class <name> is required");
    };
    if parsed.peak_mib == Some(0) || parsed.peak_kib == Some(0) {
        return usage_err("--peak-mib/--peak-kib needs a positive number");
    }
    let peak_kib: u64 = if let Some(dir) = &parsed.from_cgroup {
        match peaks::peak_from_cgroup(dir) {
            Ok(k) => k,
            Err(e) => {
                eprintln!("cida admit: {e}");
                return 1;
            }
        }
    } else if let Some(kib) = parsed.peak_kib {
        kib
    } else {
        parsed.peak_mib.unwrap_or(0).saturating_mul(1024)
    };
    if peak_kib == 0 {
        eprintln!("cida admit: the recorded peak must be positive");
        return 2;
    }
    let state_dir = state_dir_from(parsed.state_dir_flag.as_ref());
    match peaks::record_and_save(&state_dir, &class, peak_kib, &parsed.settings) {
        Ok(()) => {
            print_line(&format!(
                "recorded {class} peak {} ({peak_kib} KiB) in {}",
                format_gib(peak_kib),
                peaks::state_path(&state_dir).display()
            ));
            0
        }
        Err(e) => {
            eprintln!("cida admit: {e}");
            1
        }
    }
}

fn list_main(args: &[String]) -> i32 {
    let parsed = match parse_args(args, "list") {
        Ok(p) => p,
        Err(e) => return usage_err(&e),
    };
    let state_dir = state_dir_from(parsed.state_dir_flag.as_ref());
    let boot = reservations::current_boot_id(&proc_root_of(&parsed));
    let now = reservations::now_epoch();
    let cg_root = cgroup_root_of(&parsed);
    // Lock-free read: the file is replaced by atomic rename, so this is consistent.
    let current = reservations::peek_reservations(&state_dir, &boot).items;
    let mut rows: Vec<serde_json::Value> = Vec::new();
    for r in &current {
        let (state, usage) = match r.state {
            reservations::ResState::Pending => {
                if now.saturating_sub(r.granted_at) > parsed.settings.reservation_ttl_s as i64 {
                    ("expired", None)
                } else {
                    ("pending", None)
                }
            }
            reservations::ResState::Armed => {
                let usage = r.cgroup.as_deref().and_then(|cg| {
                    reservations::anon_shmem_kib(&reservations::cgroup_dir(&cg_root, cg))
                });
                match usage {
                    Some(u) => ("armed", Some(u)),
                    None => ("armed-gone", None),
                }
            }
        };
        rows.push(serde_json::json!({
            "id": r.id, "class": r.class, "peak_kib": r.peak_kib, "stop_kib": r.stop_kib, "stoppable": r.stop_kib > 0,
            "granted_at": r.granted_at, "owner_uid": r.owner_uid, "boot_id": r.boot_id,
            "unit": r.unit, "invocation_id": r.invocation_id, "cgroup": r.cgroup,
            "cgroup_inode": r.cgroup_inode, "armed_at": r.armed_at,
            "state": state,
            "usage_kib": match usage { Some(u) => serde_json::json!(u), None => serde_json::Value::Null },
        }));
        if !parsed.json {
            let usage_text = match usage {
                Some(u) => format!(", usage {}", format_gib(u)),
                None => String::new(),
            };
            let stop_text = if r.stop_kib > 0 {
                ""
            } else {
                ", not stoppable"
            };
            print_line(&format!(
                "{} {} {} {}{}{}",
                r.id,
                r.class,
                state,
                format_gib(r.peak_kib),
                usage_text,
                stop_text
            ));
        }
    }
    if parsed.json {
        print_line(&serde_json::json!({ "reservations": rows }).to_string());
    }
    0
}

fn watch_main(args: &[String]) -> i32 {
    let parsed = match parse_args(args, "watch") {
        Ok(p) => p,
        Err(e) => return usage_err(&e),
    };
    let settings = parsed.settings.clone();
    if let Err(e) = settings.validate() {
        return usage_err(&e);
    }
    let state_dir = state_dir_from(parsed.state_dir_flag.as_ref());
    let proc_root = proc_root_of(&parsed);
    let watcher = watch::Watcher {
        settings: settings.clone(),
        state_dir: state_dir.clone(),
        cgroup_root: cgroup_root_of(&parsed),
        proc_root: proc_root.clone(),
        boot_id: reservations::current_boot_id(&proc_root),
        dry_run: parsed.dry_run,
        extra_log: parsed.log_path.clone(),
    };
    let units = units::SystemctlUnits::new(
        parsed
            .systemctl
            .clone()
            .unwrap_or_else(|| "systemctl".to_string()),
    );
    let mut waiter = match events::InotifyWaiter::new() {
        Ok(w) => w,
        Err(e) => {
            eprintln!("cida admit: {e}");
            return 1;
        }
    };
    let mut out = std::io::stderr();
    let mut engine = watch::Engine::new(&watcher, &units, &mut out);
    if parsed.once {
        engine.run_once(&mut waiter, parsed.confirm_now);
        0
    } else {
        match engine.run_loop_inner(&mut waiter, None) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("cida admit watch: {e}");
                1
            }
        }
    }
}

/// The entry point wired into `main.rs`: `cida admit ...`.
pub fn main_entry(args: &[String]) -> i32 {
    admit_main(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings::default()
    }

    fn snapshot() -> Snapshot {
        Snapshot {
            mem_available: 54 * 1024 * 1024,
            arc_size: Some(4 * 1024 * 1024),
            arc_c_min: Some(1024 * 1024),
            psi_some_avg10: 0.0,
            psi_some_avg60: 0.08,
            refaults_per_s: Some(12.0),
            swapout_per_s: None,
            caller_current: Some(1258291),
            caller_limit: None,
            caller_cgroup_path: Some("/worker1".to_string()),
        }
    }

    fn request(want: u64) -> Request {
        Request {
            class: "builder".to_string(),
            peak_mib: None,
            want,
            floor_slots: 0,
            running_slots: 0,
            cgroup: None,
            state_dir: PathBuf::from("/nonexistent-state"),
            json: false,
            reserved_kib: 0,
        }
    }

    fn measured() -> PeakSource {
        PeakSource::Measured {
            kib: 3072 * 1024,
            runs: 4,
        }
    }

    #[test]
    fn default_settings_match_the_hand_rule() {
        let s = Settings::default();
        assert_eq!(s.reserve_mib, 16384);
        assert_eq!(s.arc_credit_percent, 50);
        assert_eq!(s.pressure_avg60_gate, 1.0);
        assert_eq!(s.pressure_avg10_gate, 5.0);
        assert_eq!(s.refault_gate_per_s, 500.0);
        assert_eq!(s.swapout_gate_per_s, 1000.0);
        assert_eq!(s.refault_window_ms, 1000);
        assert_eq!(s.default_peak_mib, 3072);
        assert_eq!(s.unmeasured_peak_mib, 8192);
        assert_eq!(s.peak_margin_percent, 120);
        assert_eq!(s.peak_window, 10);
        assert_eq!(s.reservation_ttl_s, 300);
        assert_eq!(s.stop_factor_percent, 150);
        assert_eq!(s.stop_samples, 2);
        assert_eq!(s.growth_window_s, 900);
        assert_eq!(s.confirm_interval_ms, 1000);
        assert_eq!(s.stops_file, None);
        assert_eq!(s.grace_s, 10);
        assert_eq!(
            s.stoppable_classes,
            vec![
                "agent".to_string(),
                "builder".to_string(),
                "reviewer".to_string()
            ]
        );
        assert_eq!(s.notify_cmd, None);
    }

    #[test]
    fn hand_rule_example() {
        // avail 54 GiB, arc 3 GiB above its floor, pressure 0.08:
        // budget 39.5 GiB, 13 slots by the hand rule; granted is min(want, slots).
        let d = decide(&snapshot(), &settings(), &request(3), measured());
        assert_eq!(d.budget_kib, (39.5 * 1048576.0) as i128);
        assert_eq!(d.slots, 13);
        assert_eq!(d.granted, 3);
        assert!(!d.floored);
        assert!(d.allow);
        assert!(d.reasons.is_empty());
    }

    #[test]
    fn want_below_slots_is_honoured() {
        let d = decide(&snapshot(), &settings(), &request(1), measured());
        assert_eq!(d.granted, 1);
        assert!(d.allow);
    }

    #[test]
    fn each_reason_alone() {
        // pressure (avg60 at the gate)
        let mut s = snapshot();
        s.psi_some_avg60 = 1.0;
        let d = decide(&s, &settings(), &request(1), measured());
        assert_eq!(d.reasons, vec!["pressure"]);
        assert!(!d.allow);
        assert_eq!(d.granted, 0);
        // pressure (avg10 at its gate, avg60 quiet)
        let mut s = snapshot();
        s.psi_some_avg10 = 5.0;
        let d = decide(&s, &settings(), &request(1), measured());
        assert_eq!(d.reasons, vec!["pressure"]);
        // refaults at the gate, but with no pressure: allowed (never alone)
        let mut s = snapshot();
        s.refaults_per_s = Some(1650.0);
        let d = decide(&s, &settings(), &request(1), measured());
        assert!(d.allow, "{d:?}");
        assert!(d.reasons.is_empty());
        // memory: less than one peak of budget
        let mut s = snapshot();
        s.mem_available = 16 * 1024 * 1024; // exactly the reserve, arc credit 1.5 GiB < 3 GiB peak
        let d = decide(&s, &settings(), &request(1), measured());
        assert_eq!(d.reasons, vec!["memory"]);
        // caller limit: room for less than one peak
        let mut s = snapshot();
        s.caller_current = Some(7 * 1024 * 1024);
        s.caller_limit = Some(8 * 1024 * 1024);
        let d = decide(&s, &settings(), &request(1), measured());
        assert_eq!(d.reasons, vec!["caller-limit"]);
        assert_eq!(d.caller_slots, Some(0));
    }

    #[test]
    fn several_reasons_at_once_all_collected() {
        let mut s = snapshot();
        s.psi_some_avg60 = 3.0;
        s.psi_some_avg10 = 5.0; // real pressure: refaults accompany pressure
        s.refaults_per_s = Some(900.0);
        s.mem_available = 1024;
        s.arc_size = None;
        s.arc_c_min = None;
        s.caller_current = Some(8 * 1024 * 1024);
        s.caller_limit = Some(8 * 1024 * 1024);
        let d = decide(&s, &settings(), &request(2), measured());
        assert_eq!(
            d.reasons,
            vec!["pressure", "refaults", "memory", "caller-limit"]
        );
        assert!(!d.allow);
        assert_eq!(d.granted, 0);
    }

    #[test]
    fn boundaries_exactly_at_gates_and_peaks() {
        // just under every gate: allowed
        let mut s = snapshot();
        s.psi_some_avg60 = 0.99;
        s.psi_some_avg10 = 4.99;
        s.refaults_per_s = Some(499.0);
        let d = decide(&s, &settings(), &request(1), measured());
        assert!(d.allow, "{d:?}");
        // exactly at the pressure gates: refused (checked above for 1.0/5.0)
        // exactly one peak of budget: one slot
        let mut s = snapshot();
        s.arc_size = None;
        s.arc_c_min = None;
        // budget = avail - 16 GiB reserve; want exactly 3 GiB of budget
        s.mem_available = 19 * 1024 * 1024;
        let d = decide(&s, &settings(), &request(1), measured());
        assert_eq!(d.slots, 1);
        assert!(d.allow);
        // one KiB short of one peak: no slot
        s.mem_available -= 1;
        let d = decide(&s, &settings(), &request(1), measured());
        assert_eq!(d.slots, 0);
        assert_eq!(d.reasons, vec!["memory"]);
        // exactly at the refault gate without pressure: allowed
        let mut s = snapshot();
        s.refaults_per_s = Some(500.0);
        assert!(decide(&s, &settings(), &request(1), measured()).allow);
        // at/above the refault gate WITH psi avg10 at its gate: pressure + refaults
        s.psi_some_avg10 = 5.0;
        s.refaults_per_s = Some(500.0);
        assert_eq!(
            decide(&s, &settings(), &request(1), measured()).reasons,
            vec!["pressure", "refaults"]
        );
        s.refaults_per_s = Some(499.9);
        assert_eq!(
            decide(&s, &settings(), &request(1), measured()).reasons,
            vec!["pressure"]
        );
        // refaults absent: never a refault reason (pressure still refuses alone here)
        s.refaults_per_s = None;
        assert_eq!(
            decide(&s, &settings(), &request(1), measured()).reasons,
            vec!["pressure"]
        );
        // and with no pressure either, absent refaults allow
        s.psi_some_avg10 = 0.0;
        assert!(decide(&s, &settings(), &request(1), measured()).allow);
    }

    #[test]
    fn swapout_above_gate_without_pressure_is_no_reason() {
        let mut s = snapshot();
        s.swapout_per_s = Some(3000.0);
        let d = decide(&s, &settings(), &request(1), measured());
        assert!(d.allow, "{d:?}");
        assert!(d.reasons.is_empty());
    }

    #[test]
    fn swapout_with_pressure_lists_swapping() {
        let mut s = snapshot();
        s.swapout_per_s = Some(3000.0);
        s.psi_some_avg10 = 5.0;
        let d = decide(&s, &settings(), &request(1), measured());
        assert_eq!(d.reasons, vec!["pressure", "swapping"]);
        assert!(!d.allow);
    }

    #[test]
    fn swapout_absent_is_no_reason() {
        let mut s = snapshot();
        s.swapout_per_s = None;
        s.psi_some_avg10 = 5.0;
        let d = decide(&s, &settings(), &request(1), measured());
        assert_eq!(d.reasons, vec!["pressure"]);
    }

    #[test]
    fn swapping_is_floored_like_pressure() {
        let mut s = snapshot();
        s.swapout_per_s = Some(3000.0);
        s.psi_some_avg10 = 5.0;
        let mut r = request(4);
        r.floor_slots = 2;
        let d = decide(&s, &settings(), &r, measured());
        assert_eq!(d.granted, 2);
        assert!(d.floored);
        assert!(d.allow);
        assert!(d.reasons.contains(&"swapping".to_string()));
    }

    #[test]
    fn floor_grants_two_under_pressure() {
        let mut s = snapshot();
        s.psi_some_avg60 = 2.0;
        let mut r = request(4);
        r.floor_slots = 2;
        let d = decide(&s, &settings(), &r, measured());
        assert_eq!(d.granted, 2);
        assert!(d.floored);
        assert!(d.allow);
        assert_eq!(d.reasons, vec!["pressure"]);
        let text = format_text(&s, &settings(), &r, &d);
        assert!(text.contains("floored"), "{text}");
        let doc = format_json(&s, &settings(), &r, &d);
        assert_eq!(doc["floored"], serde_json::json!(true));
    }

    #[test]
    fn floor_minus_running_grants_the_rest() {
        let mut s = snapshot();
        s.psi_some_avg60 = 2.0;
        let mut r = request(4);
        r.floor_slots = 2;
        r.running_slots = 1;
        let d = decide(&s, &settings(), &r, measured());
        assert_eq!(d.granted, 1);
        assert!(d.floored);
        assert!(d.allow);
    }

    #[test]
    fn floor_already_met_grants_zero_not_floored() {
        let mut s = snapshot();
        s.psi_some_avg60 = 2.0;
        let mut r = request(4);
        r.floor_slots = 2;
        r.running_slots = 2;
        let d = decide(&s, &settings(), &r, measured());
        assert_eq!(d.granted, 0);
        assert!(!d.floored);
        assert!(!d.allow);
    }

    #[test]
    fn caller_limit_is_never_floored() {
        let mut s = snapshot();
        s.caller_current = Some(7 * 1024 * 1024);
        s.caller_limit = Some(8 * 1024 * 1024);
        let mut r = request(4);
        r.floor_slots = 2;
        let d = decide(&s, &settings(), &r, measured());
        assert_eq!(d.granted, 0);
        assert!(!d.floored);
        assert!(!d.allow);
        assert_eq!(d.reasons, vec!["caller-limit"]);
    }

    #[test]
    fn floor_zero_changes_nothing() {
        let mut s = snapshot();
        s.psi_some_avg60 = 2.0;
        let r = request(4);
        let d = decide(&s, &settings(), &r, measured());
        assert_eq!(d.granted, 0);
        assert!(!d.floored);
        assert!(!d.allow);
    }

    #[test]
    fn floor_capped_by_want() {
        let mut s = snapshot();
        s.psi_some_avg60 = 2.0;
        let mut r = request(1);
        r.floor_slots = 2;
        let d = decide(&s, &settings(), &r, measured());
        assert_eq!(d.granted, 1);
        assert!(d.floored);
        assert!(d.allow);
    }

    #[test]
    fn rv_floor_raises_a_partial_grant_without_any_reason() {
        // memory for exactly one peak, no pressure: grant 1 < floor_due 2 and NO
        // reason listed. The floor applies only to a refusal, so the grant stays 1.
        let mut s = snapshot();
        let st = settings();
        let peak = measured();
        let one = peak.kib();
        s.mem_available = st.reserve_kib() + one + one / 2; // budget: 1.5 peaks => 1 slot
        s.arc_size = None;
        s.arc_c_min = None;
        let mut r = request(4);
        r.floor_slots = 2;
        let d = decide(&s, &st, &r, peak);
        assert_eq!(d.slots, 1);
        assert!(d.reasons.is_empty());
        assert_eq!(
            d.granted, 1,
            "a floor must not raise a grant that was not refused"
        );
        assert!(!d.floored);
    }

    #[test]
    fn floor_does_not_raise_unmeasured_cap_without_refusal() {
        // An unmeasured class is capped at 1 per call; with no refusal the floor
        // must not lift that cap.
        let mut s = snapshot();
        s.caller_limit = None;
        s.caller_current = None;
        let mut r = request(4);
        r.floor_slots = 2;
        let d = decide(&s, &settings(), &r, PeakSource::Unmeasured(8192 * 1024));
        assert_eq!(d.granted, 1);
        assert!(!d.floored);
        assert!(d.allow);
        assert!(d.reasons.is_empty());
    }

    #[test]
    fn negative_budget_has_no_slots() {
        let mut s = snapshot();
        s.mem_available = 1024;
        s.arc_size = None;
        s.arc_c_min = None;
        let d = decide(&s, &settings(), &request(1), measured());
        assert!(d.budget_kib < 0);
        assert_eq!(d.slots, 0);
        assert_eq!(d.reasons, vec!["memory"]);
        assert!(!d.allow);
    }

    #[test]
    fn arc_absent_counts_as_zero_and_says_so() {
        let mut s = snapshot();
        s.arc_size = None;
        s.arc_c_min = None;
        let d = decide(&s, &settings(), &request(1), measured());
        assert_eq!(d.arc_credit_kib, 0);
        assert_eq!(d.budget_kib, (54 - 16) as i128 * 1024 * 1024);
        let text = format_text(&s, &settings(), &request(1), &d);
        assert!(text.contains("arc: not available"), "{text}");
        let doc = format_json(&s, &settings(), &request(1), &d);
        assert_eq!(doc["arc_available"], serde_json::json!(false));
        assert_eq!(doc["arc_reclaimable_kib"], serde_json::json!(0));
    }

    #[test]
    fn no_caller_limit_never_limits() {
        let mut s = snapshot();
        s.caller_current = Some(500 * 1024 * 1024); // huge usage, but no limit
        s.caller_limit = None;
        let d = decide(&s, &settings(), &request(1), measured());
        assert_eq!(d.caller_slots, None);
        assert!(d.allow);
        let text = format_text(&s, &settings(), &request(1), &d);
        assert!(text.contains("no limit"), "{text}");
    }

    #[test]
    fn caller_limit_caps_slots() {
        let mut s = snapshot();
        s.caller_limit = Some(s.caller_current.unwrap() + 7 * 1024 * 1024); // room for 2 peaks (3 GiB ea) + slack
        let d = decide(&s, &settings(), &request(5), measured());
        assert_eq!(d.caller_slots, Some(2));
        assert_eq!(d.granted, 2);
        assert!(d.allow);
        // a limit with unreadable current fails closed
        let mut s = snapshot();
        s.caller_current = None;
        s.caller_limit = Some(8 * 1024 * 1024);
        let d = decide(&s, &settings(), &request(1), measured());
        assert_eq!(d.reasons, vec!["caller-limit"]);
    }

    #[test]
    fn unmeasured_class_admitted_alone() {
        let peak = PeakSource::Unmeasured(8192 * 1024);
        let d = decide(&snapshot(), &settings(), &request(5), peak);
        assert_eq!(d.granted, 1);
        assert!(d.allow);
        assert_eq!(d.peak_source.kind(), "unmeasured");
        // but only when a whole unmeasured peak fits
        let mut s = snapshot();
        s.mem_available = 20 * 1024 * 1024; // budget 5.5 GiB < 8 GiB
        let d = decide(&s, &settings(), &request(1), peak);
        assert_eq!(d.granted, 0);
        assert_eq!(d.reasons, vec!["memory"]);
    }

    #[test]
    fn want_capped_by_slots() {
        // want 5 with budget for 3 peaks grants 3 (peak 3 GiB, budget 9 GiB here)
        let mut s = snapshot();
        s.arc_size = None;
        s.arc_c_min = None;
        s.mem_available = 25 * 1024 * 1024; // budget 9 GiB after the 16 GiB reserve
        let d = decide(&s, &settings(), &request(5), measured());
        assert_eq!(d.slots, 3);
        assert_eq!(d.granted, 3);
        assert!(d.allow);
        // and the text says "3 of 5"
        let text = format_text(&s, &settings(), &request(5), &d);
        assert!(
            text.starts_with("allow 3 of 5 (class builder, peak 3.0 GiB measured over 4 runs):"),
            "{text}"
        );
    }

    #[test]
    fn want_below_cap_is_honoured() {
        let d = decide(&snapshot(), &settings(), &request(1), measured());
        assert_eq!(d.granted, 1);
        assert!(d.allow);
    }

    #[test]
    fn peak_source_kinds_and_describe() {
        assert_eq!(PeakSource::Declared(1024).kind(), "declared");
        assert_eq!(
            PeakSource::Measured { kib: 1024, runs: 1 }.kind(),
            "measured"
        );
        assert_eq!(PeakSource::Default(1024).kind(), "default");
        assert_eq!(PeakSource::Unmeasured(1024).kind(), "unmeasured");
        assert_eq!(
            PeakSource::Measured {
                kib: 3145728,
                runs: 1
            }
            .describe(),
            "3.0 GiB measured over 1 run"
        );
        assert_eq!(
            PeakSource::Measured {
                kib: 3145728,
                runs: 4
            }
            .describe(),
            "3.0 GiB measured over 4 runs"
        );
        assert!(PeakSource::Unmeasured(1024)
            .describe()
            .contains("unmeasured"));
        assert!(PeakSource::Declared(1024).describe().contains("declared"));
        assert!(PeakSource::Default(1024).describe().contains("default"));
    }

    #[test]
    fn text_output_matches_the_brief_shape() {
        let d = decide(&snapshot(), &settings(), &request(3), measured());
        let text = format_text(&snapshot(), &settings(), &request(3), &d);
        assert_eq!(
            text,
            "allow 3 of 3 (class builder, peak 3.0 GiB measured over 4 runs): budget 39.5 GiB = available 54.0 GiB + 50 % of 3.0 GiB arc above its floor - reserve 16.0 GiB; pressure avg10 0.00 % avg60 0.08 %; refaults 12/s; swapping: not available; caller cgroup 1.2 GiB used, no limit"
        );
        // refusal carries the same numbers
        let mut s = snapshot();
        s.psi_some_avg60 = 2.0;
        let d = decide(&s, &settings(), &request(3), measured());
        let text = format_text(&s, &settings(), &request(3), &d);
        assert!(text.starts_with("refuse (pressure) (class builder, peak 3.0 GiB measured over 4 runs): budget 39.5 GiB"), "{text}");
        assert!(
            text.contains("pressure avg10 0.00 % avg60 2.00 %"),
            "{text}"
        );
    }

    #[test]
    fn json_output_carries_the_same_numbers() {
        let d = decide(&snapshot(), &settings(), &request(3), measured());
        let doc = format_json(&snapshot(), &settings(), &request(3), &d);
        assert_eq!(doc["verdict"], serde_json::json!("allow"));
        assert_eq!(doc["granted"], serde_json::json!(3));
        assert_eq!(doc["reasons"], serde_json::json!([]));
        assert_eq!(doc["peak_source"], serde_json::json!("measured"));
        assert_eq!(doc["peak_runs"], serde_json::json!(4));
        assert_eq!(doc["peak_kib"], serde_json::json!(3072 * 1024));
        assert_eq!(
            doc["mem_available_kib"],
            serde_json::json!(54 * 1024 * 1024)
        );
        assert_eq!(
            doc["arc_reclaimable_kib"],
            serde_json::json!(3 * 1024 * 1024)
        );
        assert_eq!(doc["arc_credit_kib"], serde_json::json!(1536 * 1024));
        assert_eq!(doc["reserve_kib"], serde_json::json!(16384 * 1024));
        assert_eq!(
            doc["budget_kib"],
            serde_json::json!((39.5 * 1048576.0) as i128)
        );
        assert_eq!(doc["slots"], serde_json::json!(13));
        assert_eq!(doc["psi_some_avg60"], serde_json::json!(0.08));
        assert_eq!(doc["refaults_per_s"], serde_json::json!(12.0));
        assert_eq!(doc["swapout_per_s"], serde_json::Value::Null);
        assert!(!d.floored);
        assert_eq!(doc["caller_limit_kib"], serde_json::Value::Null);
        assert_eq!(doc["caller_slots"], serde_json::Value::Null);
        assert_eq!(doc["settings"]["reserve_mib"], serde_json::json!(16384));
    }

    #[test]
    fn resolve_peak_order() {
        let s = settings();
        let state = peaks::Peaks::parse(
            r#"{"classes": {"builder": {"peaks_kib": [3145728], "updated": ""}, "knownempty": {"peaks_kib": [], "updated": ""}}}"#,
        )
        .expect("parse");
        let mut r = request(1);
        // declared wins over measured
        r.peak_mib = Some(2048);
        assert_eq!(
            resolve_peak(&r, &s, &state),
            PeakSource::Declared(2048 * 1024)
        );
        // measured beats default
        r.peak_mib = None;
        r.class = "builder".to_string();
        assert_eq!(
            resolve_peak(&r, &s, &state),
            PeakSource::Measured {
                kib: 3145728 * 120 / 100,
                runs: 1
            }
        );
        // a class the state file knows but has no runs yet: the default
        r.class = "knownempty".to_string();
        assert_eq!(
            resolve_peak(&r, &s, &state),
            PeakSource::Default(3072 * 1024)
        );
        // a class nobody has seen: unmeasured
        r.class = "stranger".to_string();
        assert_eq!(
            resolve_peak(&r, &s, &state),
            PeakSource::Unmeasured(8192 * 1024)
        );
    }

    #[test]
    fn default_state_dir_order() {
        let flag = PathBuf::from("/flag");
        assert_eq!(
            default_state_dir(
                Some(&flag),
                Some("/env".into()),
                Some("/xdg".into()),
                Some("/home".into())
            ),
            flag
        );
        let noflag: Option<&PathBuf> = None;
        assert_eq!(
            default_state_dir(
                noflag,
                Some("/env".into()),
                Some("/xdg".into()),
                Some("/home".into())
            ),
            PathBuf::from("/env")
        );
        assert_eq!(
            default_state_dir(
                noflag,
                Some("  ".into()),
                Some("/xdg".into()),
                Some("/home".into())
            ),
            PathBuf::from("/xdg/cida/admit")
        );
        assert_eq!(
            default_state_dir(noflag, None, None, Some("/home/u".into())),
            PathBuf::from("/home/u/.local/state/cida/admit")
        );
    }

    #[test]
    fn expand_equals_splits_flags() {
        let args = vec!["--class=builder".to_string(), "--want".to_string()];
        assert_eq!(
            expand_equals(&args),
            vec![
                "--class".to_string(),
                "builder".to_string(),
                "--want".to_string()
            ]
        );
    }

    #[test]
    fn reserved_kib_changes_the_budget_decision() {
        // budget 39.5 GiB would give 13 slots; a 3 GiB reservation over a smaller budget
        // turns "allow 2" into "allow 1": avail such that budget is 7 GiB (2 peaks of 3 GiB),
        // minus a 3 GiB reservation leaves 4 GiB, one peak.
        let mut s = snapshot();
        s.mem_available = 23 * 1024 * 1024; // budget 7 GiB (arc credit 1.5 GiB included in snapshot? arc 3 GiB -> credit 1.5; 23-16+1.5 = 8.5)
        s.arc_size = None;
        s.arc_c_min = None; // budget = 23 - 16 = 7 GiB
        let d0 = decide(&s, &settings(), &request(2), measured());
        assert_eq!(d0.granted, 2);
        let d = decide_with_reserved(&s, &settings(), &request(2), measured(), 3 * 1024 * 1024);
        assert_eq!(d.reserved_kib, 3 * 1024 * 1024);
        assert_eq!(d.granted, 1);
        assert!(d.allow);
        let text = format_text(&s, &settings(), &request(2), &d);
        assert!(text.contains("- reserved 3.0 GiB"), "{text}");
        let doc = format_json(&s, &settings(), &request(2), &d);
        assert_eq!(doc["reserved_kib"], serde_json::json!(3 * 1024 * 1024));
    }

    #[test]
    fn armed_reservation_counts_only_the_unused_remainder() {
        let dir =
            std::env::temp_dir().join(format!("cida-admit-reserved-{}-armed", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cg_root = dir.join("cgroup");
        let id = "a".repeat(32);
        let unit = reservations::unit_for(&id);
        let cg = format!("/user.slice/u/{unit}");
        let cg_dir = cg_root.join("user.slice/u").join(&unit);
        std::fs::create_dir_all(&cg_dir).expect("dir");
        std::fs::write(
            cg_dir.join("memory.stat"),
            format!("anon {}\nshmem 0\n", 2560u64 * 1024 * 1024),
        )
        .expect("w");
        let res = reservations::Reservations {
            boot_id: "b".to_string(),
            items: vec![reservations::Reservation {
                id: id.clone(),
                class: "builder".to_string(),
                peak_kib: 3 * 1024 * 1024,
                stop_kib: 0,
                owner_uid: 1000,
                boot_id: "b".to_string(),
                unit: unit.clone(),
                granted_at: 990,
                state: reservations::ResState::Armed,
                invocation_id: Some("inv".to_string()),
                cgroup: Some(cg),
                cgroup_inode: None,
                armed_at: Some(1000),
            }],
        };
        // inside the growth window: peak - used = 0.5 GiB
        assert_eq!(
            reservations::count_reserved_kib(&res, &settings(), 1100, &cg_root),
            (0.5 * 1048576.0) as u64
        );
        // a pending reservation counts in full
        let mut res2 = res.clone();
        res2.items[0].state = reservations::ResState::Pending;
        res2.items[0].granted_at = 1000;
        assert_eq!(
            reservations::count_reserved_kib(&res2, &settings(), 1100, &cg_root),
            3 * 1024 * 1024
        );
        // expired pending counts 0 and is pruned
        assert_eq!(
            reservations::count_reserved_kib(&res2, &settings(), 2000, &cg_root),
            0
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_starts_admit_exactly_three() {
        // 8 threads each doing (load, decide, add) as ONE critical section under the
        // reservations lock, on a budget with room for exactly 3 peaks, admit exactly 3.
        let dir = std::env::temp_dir().join(format!("cida-admit-conc-{}-lock", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let cg_root = dir.join("cgroup");
        std::fs::create_dir_all(&cg_root).expect("dir");
        let admitted = std::sync::Arc::new(std::sync::Mutex::new(0u32));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let dir2 = dir.clone();
            let cg2 = cg_root.clone();
            let admitted2 = admitted.clone();
            handles.push(std::thread::spawn(move || {
                let settings = Settings::default();
                let mut snap = snapshot();
                snap.arc_size = None;
                snap.arc_c_min = None;
                // budget = exactly 3 peaks of 1 MiB after the reserve
                snap.mem_available = settings.reserve_kib() + 3 * 1024;
                snap.psi_some_avg60 = 0.0;
                snap.psi_some_avg10 = 0.0;
                snap.refaults_per_s = None;
                snap.caller_current = None;
                snap.caller_limit = None;
                let peak = PeakSource::Measured { kib: 1024, runs: 1 };
                let req = request(1);
                let now = reservations::now_epoch();
                let _ = reservations::with_reservations(&dir2, "boot-x", |res| {
                    let reserved = reservations::count_reserved_kib(res, &settings, now, &cg2);
                    let decision = decide_with_reserved(&snap, &settings, &req, peak, reserved);
                    if decision.allow {
                        let id = reservations::new_id();
                        res.items.push(reservations::Reservation {
                            id: id.clone(),
                            class: "builder".to_string(),
                            peak_kib: decision.peak_kib,
                            stop_kib: 0,
                            owner_uid: 1000,
                            boot_id: "boot-x".to_string(),
                            unit: reservations::unit_for(&id),
                            granted_at: now,
                            state: reservations::ResState::Pending,
                            invocation_id: None,
                            cgroup: None,
                            cgroup_inode: None,
                            armed_at: None,
                        });
                        *admitted2.lock().expect("lock") += 1;
                    }
                });
            }));
        }
        for h in handles {
            h.join().expect("thread");
        }
        assert_eq!(*admitted.lock().expect("lock"), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn library_state(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("cida-admit-lib-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = dir.join("state");
        let cg_root = dir.join("cgroup");
        let proc_root = dir.join("proc");
        std::fs::create_dir_all(proc_root.join("sys/kernel/random")).expect("mkdir");
        std::fs::create_dir_all(&cg_root).expect("mkdir");
        std::fs::write(proc_root.join("sys/kernel/random/boot_id"), "boot-lib\n").expect("w");
        (dir, state, cg_root)
    }

    #[test]
    fn reserve_then_reserved_now_count_counts_the_full_peak() {
        let (dir, state, _cg) = library_state("reserve");
        let settings = Settings::default();
        let now = reservations::now_epoch();
        let id =
            reserve(&state, "boot-lib", 1000, "builder", 8 * 1024 * 1024, 0, now).expect("reserve");
        assert_eq!(
            reserved_now_count(
                &state,
                &settings,
                Some(&dir.join("proc")),
                Some(&dir.join("cgroup"))
            ),
            8 * 1024 * 1024
        );
        assert!(release(&state, "boot-lib", &id).expect("release"));
        assert_eq!(
            reserved_now_count(
                &state,
                &settings,
                Some(&dir.join("proc")),
                Some(&dir.join("cgroup"))
            ),
            0
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn arm_counts_peak_minus_used_and_release_drops_it() {
        let (dir, state, cg_root) = library_state("arm");
        let settings = Settings::default();
        let now = reservations::now_epoch();
        let id =
            reserve(&state, "boot-lib", 1000, "builder", 8 * 1024 * 1024, 0, now).expect("reserve");
        // Fake cgroup of the started work: 3 GiB anon, 1 GiB shmem.
        let cg_dir = cg_root.join("job1");
        std::fs::create_dir_all(&cg_dir).expect("mkdir");
        std::fs::write(
            cg_dir.join("memory.stat"),
            format!(
                "anon {}\nshmem {}\n",
                3u64 * 1024 * 1024 * 1024,
                1024 * 1024 * 1024
            ),
        )
        .expect("w");
        assert!(arm(&state, "boot-lib", &id, "/job1").expect("arm"));
        let now2 = reservations::now_epoch();
        let counted = reservations::with_reservations(&state, "boot-lib", |res| {
            reservations::count_reserved_kib(res, &settings, now2, &cg_root)
        })
        .expect("count");
        assert_eq!(counted, (8 - 4) * 1024 * 1024);
        assert!(release(&state, "boot-lib", &id).expect("release"));
        let counted = reservations::with_reservations(&state, "boot-lib", |res| {
            reservations::count_reserved_kib(res, &settings, now2, &cg_root)
        })
        .expect("count");
        assert_eq!(counted, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reservation_from_another_boot_is_dropped() {
        let (dir, state, _cg) = library_state("otherboot");
        let now = reservations::now_epoch();
        let id = reserve(&state, "boot-other", 1000, "builder", 1024, 0, now).expect("reserve");
        // Loading under a different boot drops it (and rewrites the file).
        let left = reservations::peek_reservations(&state, "boot-lib");
        assert!(left.items.iter().all(|r| r.id != id));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn given_cgroup_path_is_the_callers_room_not_its_own() {
        // The process cgroup (worker1, from /proc/self/cgroup) has no limit; the
        // given slice path has a tight memory.max. A caller passing that path gets
        // the room of THAT cgroup: caller-limit.
        let (dir, _state, cg_root) = library_state("givencg");
        let proc_root = dir.join("proc");
        std::fs::create_dir_all(proc_root.join("self")).expect("mkdir");
        std::fs::create_dir_all(proc_root.join("pressure")).expect("mkdir");
        std::fs::write(proc_root.join("meminfo"), "MemAvailable: 56623104 kB\n").expect("w");
        std::fs::write(
            proc_root.join("pressure/memory"),
            "some avg10=0.00 avg60=0.08 avg300=0.00 total=1\n",
        )
        .expect("w");
        std::fs::write(proc_root.join("self/cgroup"), "0::/worker1\n").expect("w");
        std::fs::write(proc_root.join("vmstat"), "workingset_refault_file 1\n").expect("w");
        let ours = cg_root.join("worker1");
        std::fs::create_dir_all(&ours).expect("mkdir");
        std::fs::write(ours.join("memory.current"), "1048576\n").expect("w");
        std::fs::write(ours.join("memory.max"), "max\n").expect("w");
        let slice = cg_root.join("ci.slice");
        std::fs::create_dir_all(&slice).expect("mkdir");
        std::fs::write(slice.join("memory.current"), "1048576\n").expect("w");
        // room for less than one 3 GiB peak
        std::fs::write(slice.join("memory.max"), "2097152\n").expect("w");
        let mut probe_impl = crate::admit::probe::ProcProbe::new(&proc_root, &cg_root);
        probe_impl.cgroup_path = Some(PathBuf::from("/ci.slice"));
        let snap = probe_impl.snapshot(Duration::ZERO).expect("snapshot");
        assert_eq!(snap.caller_cgroup_path.as_deref(), Some("/ci.slice"));
        let mut r = request(1);
        r.cgroup = Some(PathBuf::from("/ci.slice"));
        let d = decide(&snap, &settings(), &r, measured());
        assert_eq!(d.reasons, vec!["caller-limit"]);
        assert!(!d.allow);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unmeasured_want_one_per_call_is_limited_only_by_its_reservation() {
        // An unmeasured class asked with want = 1 per call is limited only by its
        // reservation: after one grant and its reserve, a second want = 1 call for
        // the same unmeasured class sees the first 8 GiB counted. To get "alone", a
        // caller asks once with want = n.
        let (dir, state, cg_root) = library_state("unmeasured");
        let settings = Settings {
            reserve_mib: 0,
            ..Settings::default()
        };
        let mut s = snapshot();
        s.arc_size = None;
        s.arc_c_min = None;
        s.mem_available = 10 * 1024 * 1024; // 10 GiB of budget, no reserve
        s.caller_limit = None;
        s.caller_current = None;
        let peak = PeakSource::Unmeasured(8192 * 1024);
        let first = decide_with_reserved(&s, &settings, &request(1), peak, 0);
        assert_eq!(first.granted, 1);
        assert!(first.allow);
        let now = reservations::now_epoch();
        let _id =
            reserve(&state, "boot-lib", 1000, "stranger", first.peak_kib, 0, now).expect("reserve");
        let counted = reservations::with_reservations(&state, "boot-lib", |res| {
            reservations::count_reserved_kib(res, &settings, now, &cg_root)
        })
        .expect("count");
        assert_eq!(counted, 8 * 1024 * 1024);
        let second = decide_with_reserved(&s, &settings, &request(1), peak, counted);
        // 10 GiB - 8 GiB reserved leaves less than one 8 GiB peak.
        assert_eq!(second.granted, 0);
        assert_eq!(second.reasons, vec!["memory"]);
        // And asking once with want = n caps the unmeasured class at alone (1).
        let batched = decide_with_reserved(&s, &settings, &request(2), peak, 0);
        assert_eq!(batched.granted, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn decide_and_reserve_fixture(
        name: &str,
    ) -> (PathBuf, PathBuf, Settings, Snapshot, PeakSource) {
        let (dir, state, _cg_root) = library_state(name);
        let settings = Settings {
            reserve_mib: 0,
            ..Settings::default()
        };
        let mut s = snapshot();
        s.arc_size = None;
        s.arc_c_min = None;
        s.mem_available = 10 * 1024 * 1024; // 10 GiB of budget, no reserve
        s.caller_limit = None;
        s.caller_current = None;
        // A 6 GiB peak fits once but not twice in a 10 GiB budget.
        let peak = PeakSource::Measured {
            kib: 6 * 1024 * 1024,
            runs: 4,
        };
        (dir, state, settings, s, peak)
    }

    #[test]
    fn decide_and_reserve_reserves_on_allow_not_on_refuse() {
        let (dir, state, settings, s, peak) = decide_and_reserve_fixture("dar-allow");
        let cg_root = dir.join("cgroup");
        let now = reservations::now_epoch();
        let (d, id) = decide_and_reserve(
            &state,
            &s,
            &settings,
            &request(1),
            peak,
            "boot-lib",
            1000,
            0,
            Some(&cg_root),
            now,
        )
        .expect("decide_and_reserve");
        assert!(d.allow);
        let id = id.expect("an allowing decision reserves");
        let left = reservations::peek_reservations(&state, "boot-lib");
        assert_eq!(left.items.len(), 1);
        assert_eq!(left.items[0].id, id);
        assert_eq!(left.items[0].state, reservations::ResState::Pending);
        assert_eq!(left.items[0].peak_kib, d.peak_kib);

        // A refusal pushes nothing: pressure refuses even with budget to spare.
        let mut s2 = s.clone();
        s2.psi_some_avg60 = 2.0;
        let (d2, id2) = decide_and_reserve(
            &state,
            &s2,
            &settings,
            &request(1),
            peak,
            "boot-lib",
            1000,
            0,
            Some(&cg_root),
            now,
        )
        .expect("decide_and_reserve refuse");
        assert!(!d2.allow);
        assert_eq!(id2, None);
        let left = reservations::peek_reservations(&state, "boot-lib");
        assert_eq!(left.items.len(), 1, "a refusal must not reserve");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn second_decide_and_reserve_sees_the_first_reservation() {
        // Budget holds exactly one 6 GiB peak (10 GiB, no reserve): the first
        // decide_and_reserve allows and reserves; the second, deciding under the
        // same lock with that reservation counted, refuses.
        let (dir, state, settings, s, peak) = decide_and_reserve_fixture("dar-seq");
        let cg_root = dir.join("cgroup");
        let now = reservations::now_epoch();
        let (first, first_id) = decide_and_reserve(
            &state,
            &s,
            &settings,
            &request(1),
            peak,
            "boot-lib",
            1000,
            0,
            Some(&cg_root),
            now,
        )
        .expect("first");
        assert!(first.allow);
        assert!(first_id.is_some());
        assert_eq!(first.reserved_kib, 0);
        let (second, second_id) = decide_and_reserve(
            &state,
            &s,
            &settings,
            &request(1),
            peak,
            "boot-lib",
            1000,
            0,
            Some(&cg_root),
            now,
        )
        .expect("second");
        assert!(!second.allow);
        assert_eq!(second_id, None);
        assert_eq!(second.reserved_kib, first.peak_kib);
        let left = reservations::peek_reservations(&state, "boot-lib");
        assert_eq!(left.items.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn admit_main_usage_errors_are_2() {
        // missing --class
        assert_eq!(admit_main(&[]), 2);
        // unknown flag
        assert_eq!(
            admit_main(&["--class".into(), "b".into(), "--nope".into()]),
            2
        );
        // bad numbers
        assert_eq!(
            admit_main(&["--class".into(), "b".into(), "--want".into(), "x".into()]),
            2
        );
        assert_eq!(
            admit_main(&["--class".into(), "b".into(), "--want".into(), "0".into()]),
            2
        );
        // record needs exactly one peak source
        assert_eq!(
            admit_main(&["record".into(), "--class".into(), "b".into()]),
            2
        );
        assert_eq!(
            admit_main(&[
                "record".into(),
                "--class".into(),
                "b".into(),
                "--peak-mib".into(),
                "1".into(),
                "--peak-kib".into(),
                "1024".into(),
            ]),
            2
        );
    }
}
