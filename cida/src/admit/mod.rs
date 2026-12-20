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

pub mod peaks;
pub mod probe;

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
    /// At or above this rate of file-page working-set refaults per second, `refaults` is
    /// added as a refusal reason — but only together with real memory pressure
    /// (`psi_some_avg10 >= pressure_avg10_gate`); refaults alone never refuse. One cargo
    /// build on an idle machine reads over 1600 per second, so refaults alone would refuse
    /// exactly when we work. 500 pages is about 2 MiB/s of re-read working set; a start
    /// value, to be tuned from measurements.
    pub refault_gate_per_s: f64,
    /// The time, in milliseconds, between the two reads of the refault counter. One second
    /// makes the rate a per-second reading instead of a guess from a single counter value.
    pub refault_window_ms: u64,
    /// Peak, in MiB, of a known class when no measurement exists yet: the hand rule's
    /// 3 GiB per builder.
    pub default_peak_mib: u64,
    /// Peak, in MiB, assumed for a class that has neither a measurement nor a `--peak-mib`.
    /// Such a class is only ever admitted alone (one start), because 8 GiB is
    /// a guess, not a measurement.
    pub unmeasured_peak_mib: u64,
    /// A measured peak is multiplied by this percent before it is used: a later run can be
    /// larger than the earlier ones, so the worst seen so far gets a 20 % margin.
    pub peak_margin_percent: u64,
    /// The measured peak of a class is the largest of its last N recorded runs. Ten runs
    /// keep the estimate recent without one old outlier freezing the gate for good.
    pub peak_window: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            reserve_mib: 16384,
            arc_credit_percent: 50,
            pressure_avg60_gate: 1.0,
            pressure_avg10_gate: 5.0,
            refault_gate_per_s: 500.0,
            refault_window_ms: 1000,
            default_peak_mib: 3072,
            unmeasured_peak_mib: 8192,
            peak_margin_percent: 120,
            peak_window: 10,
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
        if self.peak_margin_percent == 0 {
            return bad("peak_margin_percent");
        }
        if self.peak_window == 0 {
            return bad("peak_window");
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
        s.validate()?;
        Ok(s)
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
    /// The declared peak of one worker in MiB (`--peak-mib`); wins over the state file.
    pub peak_mib: Option<u64>,
    /// How many starts the lead wants.
    pub want: u64,
    /// The caller's cgroup (`--cgroup`): a cgroup directory or a cgroupfs path.
    pub cgroup: Option<PathBuf>,
    pub state_dir: PathBuf,
    pub json: bool,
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
    /// Why admission is refused: `pressure`, `refaults` (only together with `pressure`),
    /// `memory`, `caller-limit` (several at once are all listed). Empty when allowed.
    pub reasons: Vec<String>,
    pub peak_source: PeakSource,
    pub peak_kib: u64,
    pub reserve_kib: u64,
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
/// number), in the order pressure, refaults, memory budget, caller limit. `refaults` is
/// added only when the refault rate is at its gate AND `psi_some_avg10` is at the pressure
/// avg10 gate, so it is always accompanied by `pressure`, never alone.
pub fn decide(
    snapshot: &Snapshot,
    settings: &Settings,
    request: &Request,
    peak: PeakSource,
) -> Decision {
    let peak_kib = peak.kib().max(1);
    let mut reasons: Vec<String> = Vec::new();

    if snapshot.psi_some_avg60 >= settings.pressure_avg60_gate
        || snapshot.psi_some_avg10 >= settings.pressure_avg10_gate
    {
        reasons.push("pressure".to_string());
    }
    if let Some(rate) = snapshot.refaults_per_s {
        if rate >= settings.refault_gate_per_s
            && snapshot.psi_some_avg10 >= settings.pressure_avg10_gate
        {
            reasons.push("refaults".to_string());
        }
    }

    let arc_credit_kib =
        ((snapshot.arc_reclaimable() as u128 * settings.arc_credit_percent as u128) / 100)
            .min(u64::MAX as u128) as u64;
    let reserve_kib = settings.reserve_kib();
    let budget_kib = snapshot.mem_available as i128 + arc_credit_kib as i128 - reserve_kib as i128;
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
    let allow = reasons.is_empty() && granted >= 1;

    Decision {
        allow,
        granted,
        reasons,
        peak_source: peak,
        peak_kib,
        reserve_kib,
        arc_credit_kib,
        budget_kib,
        slots,
        caller_slots,
        caller_room_kib,
    }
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
    if snapshot.arc_available() {
        format!(
            "{budget} + {} % of {} arc above its floor - reserve {}",
            settings.arc_credit_percent,
            format_gib(snapshot.arc_reclaimable()),
            format_gib(d.reserve_kib)
        )
    } else {
        format!(
            "{budget} - reserve {}; arc: not available",
            format_gib(d.reserve_kib)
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
    let refaults = match snapshot.refaults_per_s {
        Some(rate) => format!("refaults {}/s", format_rate(rate)),
        None => "refaults: not available".to_string(),
    };
    format!(
        "{head} (class {}, peak {}): {}; pressure avg10 {:.2} % avg60 {:.2} %; {}; {}",
        request.class,
        d.peak_source.describe(),
        budget_text(snapshot, settings, d),
        snapshot.psi_some_avg10,
        snapshot.psi_some_avg60,
        refaults,
        caller_text(snapshot, d)
    )
}

fn opt_u64(v: Option<u64>) -> serde_json::Value {
    match v {
        Some(n) => serde_json::Value::from(n),
        None => serde_json::Value::Null,
    }
}

fn settings_value(s: &Settings) -> serde_json::Value {
    serde_json::json!({
        "reserve_mib": s.reserve_mib,
        "arc_credit_percent": s.arc_credit_percent,
        "pressure_avg60_gate": s.pressure_avg60_gate,
        "pressure_avg10_gate": s.pressure_avg10_gate,
        "refault_gate_per_s": s.refault_gate_per_s,
        "refault_window_ms": s.refault_window_ms,
        "default_peak_mib": s.default_peak_mib,
        "unmeasured_peak_mib": s.unmeasured_peak_mib,
        "peak_margin_percent": s.peak_margin_percent,
        "peak_window": s.peak_window,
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
        "budget_kib": d.budget_kib,
        "slots": d.slots,
        "psi_some_avg10": snapshot.psi_some_avg10,
        "psi_some_avg60": snapshot.psi_some_avg60,
        "refaults_per_s": match snapshot.refaults_per_s {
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

const USAGE: &str = "usage: cida admit --class <name> [--peak-mib <n>] [--want <n>] [--cgroup <path>] [--state-dir <dir>] [--json]\nusage: cida admit record --class <name> (--peak-mib <n> | --peak-kib <n> | --from-cgroup <dir>) [--state-dir <dir>]";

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
    cgroup: Option<PathBuf>,
    state_dir_flag: Option<PathBuf>,
    json: bool,
    proc_root: Option<PathBuf>,
    cgroup_root: Option<PathBuf>,
    settings: Settings,
}

fn parse_args(args: &[String], record: bool) -> Result<Parsed, String> {
    let args = expand_equals(args);
    let mut settings = Settings::from_env()?;
    let mut p = Parsed {
        class: None,
        peak_mib: None,
        peak_kib: None,
        from_cgroup: None,
        want: 1,
        cgroup: None,
        state_dir_flag: None,
        json: false,
        proc_root: None,
        cgroup_root: None,
        settings: Settings::default(),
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
            "--cgroup" if !record => p.cgroup = Some(PathBuf::from(value(&mut i)?)),
            "--state-dir" => p.state_dir_flag = Some(PathBuf::from(value(&mut i)?)),
            "--json" if !record => p.json = true,
            "--proc-root" => p.proc_root = Some(PathBuf::from(value(&mut i)?)),
            "--cgroup-root" => p.cgroup_root = Some(PathBuf::from(value(&mut i)?)),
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

/// `cida admit [--class <name> ...]`: the arguments after the subcommand.
pub fn admit_main(args: &[String]) -> i32 {
    if args.first().map(String::as_str) == Some("record") {
        return record_main(&args[1..]);
    }
    let parsed = match parse_args(args, false) {
        Ok(p) => p,
        Err(e) => return usage_err(&e),
    };
    let Some(class) = parsed.class.filter(|c| !c.trim().is_empty()) else {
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
    let request = Request {
        class: class.clone(),
        peak_mib: parsed.peak_mib,
        want: parsed.want,
        cgroup: parsed.cgroup.clone(),
        state_dir: state_dir.clone(),
        json: parsed.json,
    };
    let state = peaks::load(&state_dir);
    let peak = resolve_peak(&request, &settings, &state);

    let mut probe_impl = ProcProbe::new(
        parsed
            .proc_root
            .clone()
            .unwrap_or_else(|| PathBuf::from("/proc")),
        parsed
            .cgroup_root
            .clone()
            .unwrap_or_else(|| PathBuf::from("/sys/fs/cgroup")),
    );
    probe_impl.cgroup_path = parsed.cgroup.clone();

    match probe_impl.snapshot(settings.window()) {
        Err(reason) => {
            // Fail closed: an unreadable gate input is a refusal, exit 1.
            if parsed.json {
                let doc = serde_json::json!({
                    "verdict": "refuse",
                    "granted": 0,
                    "want": request.want,
                    "reasons": [reason],
                    "class": class,
                    "peak_source": peak.kind(),
                    "peak_runs": serde_json::Value::Null,
                    "peak_kib": peak.kib(),
                    "mem_available_kib": serde_json::Value::Null,
                    "arc_available": false,
                    "arc_size_kib": serde_json::Value::Null,
                    "arc_c_min_kib": serde_json::Value::Null,
                    "arc_reclaimable_kib": 0,
                    "arc_credit_kib": 0,
                    "reserve_kib": settings.reserve_kib(),
                    "budget_kib": serde_json::Value::Null,
                    "slots": 0,
                    "psi_some_avg10": serde_json::Value::Null,
                    "psi_some_avg60": serde_json::Value::Null,
                    "refaults_per_s": serde_json::Value::Null,
                    "caller_cgroup_path": serde_json::Value::Null,
                    "caller_current_kib": serde_json::Value::Null,
                    "caller_limit_kib": serde_json::Value::Null,
                    "caller_room_kib": serde_json::Value::Null,
                    "caller_slots": serde_json::Value::Null,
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
            let decision = decide(&snapshot, &settings, &request, peak);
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

fn record_main(args: &[String]) -> i32 {
    let parsed = match parse_args(args, true) {
        Ok(p) => p,
        Err(e) => return usage_err(&e),
    };
    let Some(class) = parsed.class.filter(|c| !c.trim().is_empty()) else {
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
            cgroup: None,
            state_dir: PathBuf::from("/nonexistent-state"),
            json: false,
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
        assert_eq!(s.refault_window_ms, 1000);
        assert_eq!(s.default_peak_mib, 3072);
        assert_eq!(s.unmeasured_peak_mib, 8192);
        assert_eq!(s.peak_margin_percent, 120);
        assert_eq!(s.peak_window, 10);
    }

    #[test]
    fn hand_rule_example() {
        // avail 54 GiB, arc 3 GiB above its floor, pressure 0.08:
        // budget 39.5 GiB, 13 slots by the hand rule, granted is min(want, slots) = 3.
        let d = decide(&snapshot(), &settings(), &request(3), measured());
        assert_eq!(d.budget_kib, (39.5 * 1048576.0) as i128);
        assert_eq!(d.slots, 13);
        assert_eq!(d.granted, 3);
        assert!(d.allow);
        assert!(d.reasons.is_empty());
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
        // refaults never alone: 1650/s with psi 0.00 allows
        let mut s = snapshot();
        s.refaults_per_s = Some(1650.0);
        s.psi_some_avg10 = 0.00;
        let d = decide(&s, &settings(), &request(1), measured());
        assert!(d.allow, "{d:?}");
        assert!(d.reasons.is_empty());
        // refaults at the gate together with pressure avg10 at its gate
        let mut s = snapshot();
        s.refaults_per_s = Some(1650.0);
        s.psi_some_avg10 = 5.0;
        let d = decide(&s, &settings(), &request(1), measured());
        assert_eq!(d.reasons, vec!["pressure", "refaults"]);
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
        s.psi_some_avg10 = 5.0;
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
        // exactly at the refault gate without pressure: allowed (refaults never alone)
        let mut s = snapshot();
        s.refaults_per_s = Some(500.0);
        assert!(decide(&s, &settings(), &request(1), measured()).allow);
        s.refaults_per_s = Some(499.9);
        assert!(decide(&s, &settings(), &request(1), measured()).allow);
        // refaults absent: never a refault refusal
        s.refaults_per_s = None;
        assert!(decide(&s, &settings(), &request(1), measured()).allow);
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
        // want 5 with budget for 3 peaks grants 3
        let mut s = snapshot();
        // budget = avail - 16 GiB reserve + 1.5 GiB arc credit; aim for exactly 9 GiB
        s.arc_size = None;
        s.arc_c_min = None;
        s.mem_available = 25 * 1024 * 1024;
        let d = decide(&s, &settings(), &request(5), measured());
        assert_eq!(d.slots, 3);
        assert_eq!(d.granted, 3);
        assert!(d.allow);
        let text = format_text(&s, &settings(), &request(5), &d);
        assert!(
            text.starts_with("allow 3 of 5 (class builder, peak 3.0 GiB measured over 4 runs):"),
            "{text}"
        );
    }

    #[test]
    fn want_below_slots_is_honoured() {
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
            "allow 3 of 3 (class builder, peak 3.0 GiB measured over 4 runs): budget 39.5 GiB = available 54.0 GiB + 50 % of 3.0 GiB arc above its floor - reserve 16.0 GiB; pressure avg10 0.00 % avg60 0.08 %; refaults 12/s; caller cgroup 1.2 GiB used, no limit"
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
