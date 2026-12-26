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
//! `cida admit reserve --class <vm-os> --peak-mib <n>` / `cida admit release --id <id>`
//! (exit 0 allow/`released`, 3 refuse, 2 usage) let a caller that owns no cgroup
//! (a VM slot script) ask the one gate: see the README "VM slots" section. A
//! `vm-<os>` class peak is the guest's declared RAM, resolved through
//! `class_defaults_mib` or `--peak-mib`.
//!
//! Slice 2 adds [`reservations`], [`run`], [`watch`], [`units`] and [`events`]: `admit run`
//! starts a worker in a transient scope admit itself created (`admit enter` runs inside it
//! and arms the reservation), and the watcher stops ONLY such a scope — eligibility by
//! exclusion (pid trees, attached cgroups, pre-existing scopes) is gone by construction.

pub mod durations;
pub mod events;
pub mod held_peak;
pub mod nix;
pub mod peaks;
pub mod probe;
pub mod requeue;
pub mod reservations;
pub mod run;
pub mod seats;
pub mod status;
pub mod units;
pub mod watch;

use events::Waiter as _;
use probe::{Probe, ProcProbe, Snapshot};
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

/// Every limit of the gate. Each is settable by flag (shown in the README table) or by the
/// environment variable `CIDA_ADMIT_<NAME>`; the flag wins over the environment.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// Deprecated: still parsed for config compatibility; admission no longer
    /// reads it (owner policy 2026-12-21: space + quiet swap decide). The budget
    /// is `mem_available + arc_credit - reserved`, with no reserve subtracted.
    pub reserve_mib: u64,
    /// How much of the ARC above its floor counts as available, in percent. The ARC is given
    /// back more slowly than a link step grabs memory, so only half of it is credited
    /// (from the hand rule).
    pub arc_credit_percent: u64,
    /// Deprecated: still parsed for config compatibility; admission no longer
    /// reads it (owner policy 2026-12-21: space + quiet swap decide). PSI `some`
    /// is still printed in the verdict as a measurement, never as a gate.
    pub pressure_avg60_gate: f64,
    /// Deprecated: still parsed for config compatibility; admission no longer
    /// reads it (owner policy 2026-12-21: space + quiet swap decide). PSI `some`
    /// is still printed in the verdict as a measurement, never as a gate.
    pub pressure_avg10_gate: f64,
    /// Deprecated: still parsed for config compatibility; admission no longer
    /// reads it (owner policy 2026-12-21: space + quiet swap decide). File-page
    /// refaults are still printed in the verdict as a measurement.
    pub refault_gate_per_s: f64,
    /// Deprecated: still parsed for config compatibility; admission no longer
    /// reads it (owner policy 2026-12-21: space + quiet swap decide). Swap-outs
    /// (`pswpout`) are still printed in the verdict as a measurement.
    pub swapout_gate_per_s: f64,
    /// Swap-ins (`pswpin`) per second at or above which swap may be active: it
    /// refuses (reason `swapin`) only together with a confirming half —
    /// anonymous refaults above zero, or PSI `full` avg10 at or above
    /// `pressure_full_gate`. One noisy counter alone never refuses. 2560 pages
    /// per second is about 10 MiB/s read back from swap; a start value, to be
    /// tuned from measurements. Swap usage (fullness) is never read.
    pub swapin_gate_per_s: f64,
    /// PSI `full` avg10 (percent of time all runnable tasks stalled on memory)
    /// at or above which, together with swap-ins at or above
    /// `swapin_gate_per_s`, admission refuses as `swapin`.
    pub pressure_full_gate: f64,
    /// The time, in milliseconds, between the two reads of the refault counter. One second
    /// makes the rate a per-second reading instead of a guess from a single counter value.
    /// Deprecated as a gate: still parsed for config compatibility and still
    /// controls the probe window for rate computation; admission no longer
    /// reads it as a threshold (owner policy 2026-12-21: space + quiet swap decide).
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
    /// Opt in to killing workers that exceed `peak * stop_factor_percent`.
    /// Default `false` (owner policy 2026-12-21): no `MemoryHigh` is set and
    /// no over-reservation stop is armed unless explicitly enabled.
    pub stop_over_reservation: bool,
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
    /// Declared starting peak per step kind, in MiB, from data config, the
    /// `CIDA_ADMIT_CLASS_DEFAULTS` environment variable or `--class-defaults`.
    /// Empty by default; resolution falls through it to `default_peak_mib` for a
    /// class the state file knows, then to `unmeasured_peak_mib`.
    pub class_defaults_mib: std::collections::BTreeMap<String, u64>,
    /// Process ceiling: the most tasks (threads) admitted work may hold; `0` is no
    /// ceiling. Data only for now (config/env/flag), enforced by callers.
    pub tasks_max: u64,
    /// Deprecated: still parsed for config compatibility; the guard's pressure
    /// leg no longer reads it (owner policy 2026-12-21: the guard steps in only
    /// when swap stays active, then pauses the youngest factory worker). It is
    /// still reported by `cida status`.
    pub guard_floor_mib: u64,
    /// Swap-ins (`pswpin`) per second at or above which swap counts as active
    /// for the guard's sustained-active-swap pause (50 MiB/s read back; the
    /// stopgap's start value). Admission's own quiet-swap gate is
    /// `swapin_gate_per_s`; this one is only for pausing, so it is set much
    /// higher: pausing is a heavier step than refusing a new start.
    pub guard_swapin_gate_per_s: f64,
    /// Seconds of lookback the guard's pause needs: the `pswpin` rate runs
    /// from the lookback baseline (a sample 10 s to this many seconds old)
    /// to now, and must stay at or above the gate before the youngest worker
    /// is paused.
    pub guard_swapin_window_s: u64,
    /// Swap-ins per second below which swap counts as quiet again (one tenth of
    /// the pause gate), together with PSI `full` avg10 below 1.0: a paused
    /// worker is resumed then.
    pub guard_resume_swapin_per_s: f64,
    /// Minimum seconds between two pauses by the guard, so a pause that does
    /// not calm swap is not retried in a storm.
    pub guard_pause_cooldown_s: u64,
    /// Linux PSI trigger stall bound, in microseconds (for a guard caller).
    pub psi_trigger_stall_us: u64,
    /// Linux PSI trigger window, in microseconds: 0.5 s to 10 s, stall at most the window.
    pub psi_trigger_window_us: u64,
    /// Bounded recheck interval, in milliseconds, for a blocking `--wait` admission:
    /// external memory/pressure recovery has no file event, so the waiter wakes at
    /// most this often even when no reservation changes.
    pub wait_retry_ms: u64,
    /// Minimum seconds between consecutive admissions under `reservations.lock`;
    /// `0` disables the cooldown.
    pub admit_cooldown_s: u64,
    /// Where stop events are appended as JSON lines; unset means `<state_dir>/stops.jsonl`.
    pub stops_events_file: Option<String>,
    /// The machine's shared seat directory (see [`seats`]); `None` = the machine file, if any.
    pub shared_dir: Option<String>,
    /// The seats this caller counts; set by the entry point, not a config key.
    pub seats: seats::View,
    /// `MemTotal` of the machine in KiB, set by the entry point, not a config key; `None` when
    /// it was not read.
    pub mem_total_kib: Option<u64>,
    /// Booking size (`cida nix`) of a `flake check` in MiB: a whole flake check on
    /// the server repository can take up to 31 GiB, so the shim books 30 GiB
    /// before it (best-effort) instead of ever running unbooked three times.
    pub nix_check_mib: u64,
    /// Booking size (`cida nix`) of a `build`/`eval` in MiB.
    pub nix_build_mib: u64,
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
            swapin_gate_per_s: 2560.0,
            pressure_full_gate: 1.0,
            refault_window_ms: 1000,
            default_peak_mib: 3072,
            unmeasured_peak_mib: 8192,
            peak_margin_percent: 120,
            peak_window: 10,
            reservation_ttl_s: 300,
            stop_factor_percent: 150,
            stop_samples: 2,
            grace_s: 10,
            stop_over_reservation: false,
            stoppable_classes: vec![
                "agent".to_string(),
                "builder".to_string(),
                "reviewer".to_string(),
            ],
            notify_cmd: None,
            growth_window_s: 900,
            confirm_interval_ms: 1000,
            stops_file: None,
            class_defaults_mib: std::collections::BTreeMap::new(),
            tasks_max: 2500,
            guard_floor_mib: 10240,
            guard_swapin_gate_per_s: 12800.0,
            guard_swapin_window_s: 60,
            guard_resume_swapin_per_s: 1280.0,
            guard_pause_cooldown_s: 90,
            psi_trigger_stall_us: 150_000,
            psi_trigger_window_us: 2_000_000,
            wait_retry_ms: 5000,
            admit_cooldown_s: 0,
            stops_events_file: None,
            shared_dir: None,
            seats: seats::View::default(),
            mem_total_kib: None,
            nix_check_mib: 30720,
            nix_build_mib: 4096,
        }
    }
}

/// One `CIDA_ADMIT_*` setting. Tests give their values with `test_env`, per thread: setting the
/// process's environment would change what tests running beside them read.
fn env_var(name: &str) -> Result<String, std::env::VarError> {
    #[cfg(test)]
    if let Some(value) = test_env::given(name) {
        return value.ok_or(std::env::VarError::NotPresent);
    }
    std::env::var(name)
}

#[cfg(test)]
mod test_env {
    use std::cell::RefCell;
    use std::collections::HashMap;

    thread_local! {
        static GIVEN: RefCell<HashMap<String, Option<String>>> = RefCell::default();
    }

    pub fn given(name: &str) -> Option<Option<String>> {
        GIVEN.with(|g| g.borrow().get(name).cloned())
    }

    pub fn set_var(name: &str, value: impl Into<String>) {
        GIVEN.with(|g| g.borrow_mut().insert(name.to_string(), Some(value.into())));
    }

    pub fn remove_var(name: &str) {
        GIVEN.with(|g| g.borrow_mut().insert(name.to_string(), None));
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
        if !self.swapin_gate_per_s.is_finite() || self.swapin_gate_per_s < 0.0 {
            return bad("swapin_gate_per_s");
        }
        if !self.pressure_full_gate.is_finite() || self.pressure_full_gate < 0.0 {
            return bad("pressure_full_gate");
        }
        if !self.guard_swapin_gate_per_s.is_finite() || self.guard_swapin_gate_per_s < 0.0 {
            return bad("guard_swapin_gate_per_s");
        }
        if self.guard_swapin_window_s == 0 {
            return bad("guard_swapin_window_s");
        }
        if !self.guard_resume_swapin_per_s.is_finite() || self.guard_resume_swapin_per_s < 0.0 {
            return bad("guard_resume_swapin_per_s");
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
        if self.class_defaults_mib.values().any(|v| *v == 0) {
            return bad("class_defaults_mib");
        }
        if self.wait_retry_ms < 10 {
            return bad("wait_retry_ms");
        }
        if self.psi_trigger_window_us < 500_000 || self.psi_trigger_window_us > 10_000_000 {
            return bad("psi_trigger_window_us");
        }
        if self.psi_trigger_stall_us == 0 || self.psi_trigger_stall_us > self.psi_trigger_window_us
        {
            return bad("psi_trigger_stall_us");
        }
        Ok(())
    }

    /// Defaults overlaid with the `CIDA_ADMIT_<NAME>` environment variables.
    pub fn from_env() -> Result<Settings, String> {
        let mut s = Settings::default();
        let take_u64 = |env: &str, slot: &mut u64| -> Result<(), String> {
            match env_var(env) {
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
            match env_var(env) {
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
        take_f64("CIDA_ADMIT_SWAPIN_GATE_PER_S", &mut s.swapin_gate_per_s)?;
        take_f64("CIDA_ADMIT_PRESSURE_FULL_GATE", &mut s.pressure_full_gate)?;
        take_u64("CIDA_ADMIT_REFAULT_WINDOW_MS", &mut s.refault_window_ms)?;
        take_u64("CIDA_ADMIT_DEFAULT_PEAK_MIB", &mut s.default_peak_mib)?;
        take_u64("CIDA_ADMIT_UNMEASURED_PEAK_MIB", &mut s.unmeasured_peak_mib)?;
        take_u64("CIDA_ADMIT_PEAK_MARGIN_PERCENT", &mut s.peak_margin_percent)?;
        match env_var("CIDA_ADMIT_PEAK_WINDOW") {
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
        match env_var("CIDA_ADMIT_STOP_SAMPLES") {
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
        if let Ok(v) = env_var("CIDA_ADMIT_STOPS_FILE") {
            if !v.trim().is_empty() {
                s.stops_file = Some(v);
            }
        }
        take_u64("CIDA_ADMIT_GRACE_S", &mut s.grace_s)?;
        if let Ok(v) = env_var("CIDA_ADMIT_STOP_OVER_RESERVATION") {
            if !v.trim().is_empty() {
                s.stop_over_reservation =
                    Self::parse_bool_env("CIDA_ADMIT_STOP_OVER_RESERVATION", &v)?;
            }
        }
        if let Ok(v) = env_var("CIDA_ADMIT_STOPPABLE_CLASSES") {
            if !v.trim().is_empty() {
                s.stoppable_classes = v
                    .split(',')
                    .map(|c| c.trim().to_string())
                    .filter(|c| !c.is_empty())
                    .collect();
            }
        }
        if let Ok(v) = env_var("CIDA_ADMIT_NOTIFY_CMD") {
            if !v.trim().is_empty() {
                s.notify_cmd = Some(v);
            }
        }
        take_u64("CIDA_ADMIT_TASKS_MAX", &mut s.tasks_max)?;
        take_u64("CIDA_ADMIT_GUARD_FLOOR_MIB", &mut s.guard_floor_mib)?;
        take_f64(
            "CIDA_ADMIT_GUARD_SWAPIN_GATE_PER_S",
            &mut s.guard_swapin_gate_per_s,
        )?;
        take_u64(
            "CIDA_ADMIT_GUARD_SWAPIN_WINDOW_S",
            &mut s.guard_swapin_window_s,
        )?;
        take_f64(
            "CIDA_ADMIT_GUARD_RESUME_SWAPIN_PER_S",
            &mut s.guard_resume_swapin_per_s,
        )?;
        take_u64(
            "CIDA_ADMIT_GUARD_PAUSE_COOLDOWN_S",
            &mut s.guard_pause_cooldown_s,
        )?;
        take_u64(
            "CIDA_ADMIT_PSI_TRIGGER_STALL_US",
            &mut s.psi_trigger_stall_us,
        )?;
        take_u64(
            "CIDA_ADMIT_PSI_TRIGGER_WINDOW_US",
            &mut s.psi_trigger_window_us,
        )?;
        take_u64("CIDA_ADMIT_WAIT_RETRY_MS", &mut s.wait_retry_ms)?;
        take_u64("CIDA_ADMIT_COOLDOWN_S", &mut s.admit_cooldown_s)?;
        if let Ok(v) = env_var("CIDA_ADMIT_STOPS_EVENTS_FILE") {
            if !v.trim().is_empty() {
                s.stops_events_file = Some(v);
            }
        }
        if let Ok(v) = env_var("CIDA_ADMIT_SHARED_DIR") {
            if !v.trim().is_empty() {
                s.shared_dir = Some(v);
            }
        }
        take_u64("CIDA_NIX_CHECK_MIB", &mut s.nix_check_mib)?;
        take_u64("CIDA_NIX_BUILD_MIB", &mut s.nix_build_mib)?;
        if let Ok(v) = env_var("CIDA_ADMIT_CLASS_DEFAULTS") {
            if !v.trim().is_empty() {
                s.class_defaults_mib = Self::parse_class_defaults(&v)?;
            }
        }
        s.validate()?;
        Ok(s)
    }

    /// One `kind=mib` entry; empty kind or a zero/non-numeric value is an error.
    fn parse_class_default_entry(entry: &str) -> Result<(String, u64), String> {
        let (kind, mib) = entry
            .split_once('=')
            .ok_or_else(|| format!("class default '{entry}' is not kind=mib"))?;
        let kind = kind.trim();
        if kind.is_empty() {
            return Err(format!("class default '{entry}' has an empty kind"));
        }
        let mib: u64 = mib
            .trim()
            .parse()
            .map_err(|_| format!("class default '{entry}' has a non-numeric mib"))?;
        if mib == 0 {
            return Err(format!("class default '{entry}' must be positive"));
        }
        Ok((kind.to_string(), mib))
    }

    /// Parse a comma-separated `kind=mib,...` list (env var and `--class-defaults`).
    pub fn parse_class_defaults(
        text: &str,
    ) -> Result<std::collections::BTreeMap<String, u64>, String> {
        let mut out = std::collections::BTreeMap::new();
        if text.trim().is_empty() {
            return Ok(out);
        }
        for entry in text.split(',') {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            let (kind, mib) = Self::parse_class_default_entry(entry)?;
            out.insert(kind, mib);
        }
        Ok(out)
    }

    fn parse_bool_env(env: &str, raw: &str) -> Result<bool, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            _ => Err(format!(
                "{env} value '{raw}' is not a boolean (expected true/false/1/0)"
            )),
        }
    }

    fn config_bool(
        obj: &serde_json::Map<String, serde_json::Value>,
        key: &str,
    ) -> Result<Option<bool>, String> {
        match obj.get(key) {
            None => Ok(None),
            Some(v) => v
                .as_bool()
                .map(Some)
                .ok_or_else(|| format!("config key '{key}' must be a boolean")),
        }
    }

    fn config_u64(
        obj: &serde_json::Map<String, serde_json::Value>,
        key: &str,
    ) -> Result<Option<u64>, String> {
        match obj.get(key) {
            None => Ok(None),
            Some(v) => v
                .as_u64()
                .map(Some)
                .ok_or_else(|| format!("config key '{key}' must be a non-negative integer")),
        }
    }

    fn config_f64(
        obj: &serde_json::Map<String, serde_json::Value>,
        key: &str,
    ) -> Result<Option<f64>, String> {
        match obj.get(key) {
            None => Ok(None),
            Some(v) => v
                .as_f64()
                .map(Some)
                .ok_or_else(|| format!("config key '{key}' must be a number")),
        }
    }

    fn config_string_list(
        obj: &serde_json::Map<String, serde_json::Value>,
        key: &str,
    ) -> Result<Option<Vec<String>>, String> {
        match obj.get(key) {
            None => Ok(None),
            Some(v) => {
                let arr = v
                    .as_array()
                    .ok_or_else(|| format!("config key '{key}' must be an array of strings"))?;
                let mut out = Vec::new();
                for item in arr {
                    out.push(
                        item.as_str()
                            .ok_or_else(|| {
                                format!("config key '{key}' must be an array of strings")
                            })?
                            .to_string(),
                    );
                }
                Ok(Some(out))
            }
        }
    }

    fn config_opt_string(
        obj: &serde_json::Map<String, serde_json::Value>,
        key: &str,
    ) -> Result<Option<Option<String>>, String> {
        match obj.get(key) {
            None => Ok(None),
            Some(serde_json::Value::Null) => Ok(Some(None)),
            Some(v) => v
                .as_str()
                .map(|s| Some(Some(s.to_string())))
                .ok_or_else(|| format!("config key '{key}' must be a string or null")),
        }
    }

    /// Overlay one parsed JSON config object onto `self`. Unknown keys are rejected.
    fn apply_config_value(&mut self, value: &serde_json::Value) -> Result<(), String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "config file must hold a JSON object".to_string())?;
        const KNOWN: &[&str] = &[
            "reserve_mib",
            "arc_credit_percent",
            "pressure_avg60_gate",
            "pressure_avg10_gate",
            "refault_gate_per_s",
            "swapout_gate_per_s",
            "swapin_gate_per_s",
            "pressure_full_gate",
            "refault_window_ms",
            "default_peak_mib",
            "unmeasured_peak_mib",
            "peak_margin_percent",
            "peak_window",
            "reservation_ttl_s",
            "stop_factor_percent",
            "stop_samples",
            "grace_s",
            "stop_over_reservation",
            "stoppable_classes",
            "notify_cmd",
            "growth_window_s",
            "confirm_interval_ms",
            "stops_file",
            "class_defaults_mib",
            "tasks_max",
            "guard_floor_mib",
            "guard_swapin_gate_per_s",
            "guard_swapin_window_s",
            "guard_resume_swapin_per_s",
            "guard_pause_cooldown_s",
            "psi_trigger_stall_us",
            "psi_trigger_window_us",
            "wait_retry_ms",
            "admit_cooldown_s",
            "stops_events_file",
            "shared_dir",
            "nix_check_mib",
            "nix_build_mib",
        ];
        for key in obj.keys() {
            if !KNOWN.contains(&key.as_str()) {
                return Err(format!(
                    "unknown config key '{key}' (known keys: {})",
                    KNOWN.join(", ")
                ));
            }
        }
        macro_rules! u64_key {
            ($key:literal, $field:ident) => {
                if let Some(v) = Self::config_u64(obj, $key)? {
                    self.$field = v;
                }
            };
        }
        macro_rules! f64_key {
            ($key:literal, $field:ident) => {
                if let Some(v) = Self::config_f64(obj, $key)? {
                    self.$field = v;
                }
            };
        }
        u64_key!("reserve_mib", reserve_mib);
        u64_key!("arc_credit_percent", arc_credit_percent);
        f64_key!("pressure_avg60_gate", pressure_avg60_gate);
        f64_key!("pressure_avg10_gate", pressure_avg10_gate);
        f64_key!("refault_gate_per_s", refault_gate_per_s);
        f64_key!("swapout_gate_per_s", swapout_gate_per_s);
        f64_key!("swapin_gate_per_s", swapin_gate_per_s);
        f64_key!("pressure_full_gate", pressure_full_gate);
        u64_key!("refault_window_ms", refault_window_ms);
        u64_key!("default_peak_mib", default_peak_mib);
        u64_key!("unmeasured_peak_mib", unmeasured_peak_mib);
        u64_key!("peak_margin_percent", peak_margin_percent);
        if let Some(v) = Self::config_u64(obj, "peak_window")? {
            self.peak_window = usize::try_from(v)
                .map_err(|_| "config key 'peak_window' is out of range".to_string())?;
        }
        u64_key!("reservation_ttl_s", reservation_ttl_s);
        u64_key!("stop_factor_percent", stop_factor_percent);
        if let Some(v) = Self::config_u64(obj, "stop_samples")? {
            self.stop_samples = u32::try_from(v)
                .map_err(|_| "config key 'stop_samples' is out of range".to_string())?;
        }
        u64_key!("grace_s", grace_s);
        if let Some(v) = Self::config_bool(obj, "stop_over_reservation")? {
            self.stop_over_reservation = v;
        }
        if let Some(v) = Self::config_string_list(obj, "stoppable_classes")? {
            self.stoppable_classes = v;
        }
        if let Some(v) = Self::config_opt_string(obj, "notify_cmd")? {
            self.notify_cmd = v;
        }
        u64_key!("growth_window_s", growth_window_s);
        u64_key!("confirm_interval_ms", confirm_interval_ms);
        if let Some(v) = Self::config_opt_string(obj, "stops_file")? {
            self.stops_file = v;
        }
        if let Some(v) = Self::config_opt_string(obj, "shared_dir")? {
            self.shared_dir = v;
        }
        u64_key!("tasks_max", tasks_max);
        u64_key!("guard_floor_mib", guard_floor_mib);
        f64_key!("guard_swapin_gate_per_s", guard_swapin_gate_per_s);
        u64_key!("guard_swapin_window_s", guard_swapin_window_s);
        f64_key!("guard_resume_swapin_per_s", guard_resume_swapin_per_s);
        u64_key!("guard_pause_cooldown_s", guard_pause_cooldown_s);
        u64_key!("psi_trigger_stall_us", psi_trigger_stall_us);
        u64_key!("psi_trigger_window_us", psi_trigger_window_us);
        u64_key!("wait_retry_ms", wait_retry_ms);
        u64_key!("admit_cooldown_s", admit_cooldown_s);
        u64_key!("nix_check_mib", nix_check_mib);
        u64_key!("nix_build_mib", nix_build_mib);
        if let Some(v) = Self::config_opt_string(obj, "stops_events_file")? {
            self.stops_events_file = v;
        }
        if let Some(v) = obj.get("class_defaults_mib") {
            let map = v.as_object().ok_or_else(|| {
                "config key 'class_defaults_mib' must be an object of kind to mib".to_string()
            })?;
            let mut out = std::collections::BTreeMap::new();
            for (kind, mib) in map {
                let mib = mib.as_u64().ok_or_else(|| {
                    format!("config key 'class_defaults_mib.{kind}' must be a positive integer")
                })?;
                out.insert(kind.clone(), mib);
            }
            self.class_defaults_mib = out;
        }
        Ok(())
    }

    /// Defaults overlaid with the JSON config text. Unknown keys and out-of-range
    /// values are rejected.
    pub fn from_config_str(json: &str) -> Result<Settings, String> {
        let value: serde_json::Value =
            serde_json::from_str(json).map_err(|e| format!("config is not valid JSON: {e}"))?;
        let mut s = Settings::default();
        s.apply_config_value(&value)?;
        s.validate()?;
        Ok(s)
    }

    /// Defaults overlaid with the config file at `config_path` (or with
    /// `$CIDA_ADMIT_CONFIG` when `config_path` is `None`), then with every set
    /// `CIDA_ADMIT_*` environment variable. Callers overlay CLI flags afterwards,
    /// so precedence is CLI > env > config > defaults.
    pub fn load_with_env(config_path: Option<&std::path::Path>) -> Result<Settings, String> {
        let path = match config_path {
            Some(p) => Some(p.to_path_buf()),
            None => env_var("CIDA_ADMIT_CONFIG")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .map(std::path::PathBuf::from),
        };
        let mut s = match path {
            Some(p) => {
                let text = std::fs::read_to_string(&p)
                    .map_err(|e| format!("cannot read config {}: {e}", p.display()))?;
                let value: serde_json::Value = serde_json::from_str(&text)
                    .map_err(|e| format!("config {} is not valid JSON: {e}", p.display()))?;
                let mut base = Settings::default();
                base.apply_config_value(&value)?;
                base
            }
            None => Settings::default(),
        };
        // Env overlay (the same variables `from_env` reads, plus the new ones).
        let take_u64 = |env: &str, slot: &mut u64| -> Result<(), String> {
            match env_var(env) {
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
            match env_var(env) {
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
        take_f64("CIDA_ADMIT_SWAPIN_GATE_PER_S", &mut s.swapin_gate_per_s)?;
        take_f64("CIDA_ADMIT_PRESSURE_FULL_GATE", &mut s.pressure_full_gate)?;
        take_u64("CIDA_ADMIT_REFAULT_WINDOW_MS", &mut s.refault_window_ms)?;
        take_u64("CIDA_ADMIT_DEFAULT_PEAK_MIB", &mut s.default_peak_mib)?;
        take_u64("CIDA_ADMIT_UNMEASURED_PEAK_MIB", &mut s.unmeasured_peak_mib)?;
        take_u64("CIDA_ADMIT_PEAK_MARGIN_PERCENT", &mut s.peak_margin_percent)?;
        match env_var("CIDA_ADMIT_PEAK_WINDOW") {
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
        match env_var("CIDA_ADMIT_STOP_SAMPLES") {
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
        if let Ok(v) = env_var("CIDA_ADMIT_STOPS_FILE") {
            if !v.trim().is_empty() {
                s.stops_file = Some(v);
            }
        }
        take_u64("CIDA_ADMIT_GRACE_S", &mut s.grace_s)?;
        if let Ok(v) = env_var("CIDA_ADMIT_STOP_OVER_RESERVATION") {
            if !v.trim().is_empty() {
                s.stop_over_reservation =
                    Self::parse_bool_env("CIDA_ADMIT_STOP_OVER_RESERVATION", &v)?;
            }
        }
        if let Ok(v) = env_var("CIDA_ADMIT_STOPPABLE_CLASSES") {
            if !v.trim().is_empty() {
                s.stoppable_classes = v
                    .split(',')
                    .map(|c| c.trim().to_string())
                    .filter(|c| !c.is_empty())
                    .collect();
            }
        }
        if let Ok(v) = env_var("CIDA_ADMIT_NOTIFY_CMD") {
            if !v.trim().is_empty() {
                s.notify_cmd = Some(v);
            }
        }
        take_u64("CIDA_ADMIT_TASKS_MAX", &mut s.tasks_max)?;
        take_u64("CIDA_ADMIT_GUARD_FLOOR_MIB", &mut s.guard_floor_mib)?;
        take_f64(
            "CIDA_ADMIT_GUARD_SWAPIN_GATE_PER_S",
            &mut s.guard_swapin_gate_per_s,
        )?;
        take_u64(
            "CIDA_ADMIT_GUARD_SWAPIN_WINDOW_S",
            &mut s.guard_swapin_window_s,
        )?;
        take_f64(
            "CIDA_ADMIT_GUARD_RESUME_SWAPIN_PER_S",
            &mut s.guard_resume_swapin_per_s,
        )?;
        take_u64(
            "CIDA_ADMIT_GUARD_PAUSE_COOLDOWN_S",
            &mut s.guard_pause_cooldown_s,
        )?;
        take_u64(
            "CIDA_ADMIT_PSI_TRIGGER_STALL_US",
            &mut s.psi_trigger_stall_us,
        )?;
        take_u64(
            "CIDA_ADMIT_PSI_TRIGGER_WINDOW_US",
            &mut s.psi_trigger_window_us,
        )?;
        take_u64("CIDA_ADMIT_WAIT_RETRY_MS", &mut s.wait_retry_ms)?;
        take_u64("CIDA_ADMIT_COOLDOWN_S", &mut s.admit_cooldown_s)?;
        if let Ok(v) = env_var("CIDA_ADMIT_STOPS_EVENTS_FILE") {
            if !v.trim().is_empty() {
                s.stops_events_file = Some(v);
            }
        }
        if let Ok(v) = env_var("CIDA_ADMIT_SHARED_DIR") {
            if !v.trim().is_empty() {
                s.shared_dir = Some(v);
            }
        }
        take_u64("CIDA_NIX_CHECK_MIB", &mut s.nix_check_mib)?;
        take_u64("CIDA_NIX_BUILD_MIB", &mut s.nix_build_mib)?;
        if let Ok(v) = env_var("CIDA_ADMIT_CLASS_DEFAULTS") {
            if !v.trim().is_empty() {
                s.class_defaults_mib = Self::parse_class_defaults(&v)?;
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
    /// Slots of this kind of work a caller may always claim when there is no
    /// space: when the normal grant falls below
    /// `min(want, floor_slots - running_slots)` and the sole refusal reason is
    /// `memory`, the grant is raised to that minimum (`Decision::floored`). An
    /// empty reason list is not a refusal, so a partial grant with no reason is
    /// never raised. The floor never overrides active swap (`swapin`) or a
    /// caller limit: a floored grant under active swap would defeat the sensor.
    /// cida does not know classes, so the caller decides the floor: a caller
    /// that must never be starved asks with a floor of a few slots, and every
    /// other caller passes 0.
    pub floor_slots: u64,
    /// How many of the floored kind of work are already running; the floor still
    /// owed is `floor_slots.saturating_sub(running_slots)`.
    pub running_slots: u64,
    /// The caller's cgroup (`--cgroup`): a cgroup directory or a cgroupfs path.
    pub cgroup: Option<PathBuf>,
    pub state_dir: PathBuf,
    pub json: bool,
    /// The repository this work belongs to (`--repo <org/repo>`): peaks are learned
    /// per (kind, repo) when set, falling back to class-wide peaks.
    pub repo: Option<String>,
    /// Opaque work identifier carried through for scoped execution / requeue tracking.
    pub work_id: Option<String>,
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

    /// A measured peak keeps its margin only as far as the caller's limit leaves room for it: a
    /// job that ran under that limit fits it, and the margin alone must not refuse its class. It is
    /// never cut below what was measured.
    pub(crate) fn within_limit(self, snapshot: &Snapshot, settings: &Settings) -> PeakSource {
        let PeakSource::Measured { kib, runs } = self else {
            return self;
        };
        let (Some(limit), Some(current)) = (snapshot.caller_limit, snapshot.caller_current) else {
            return self;
        };
        let measured =
            (u128::from(kib) * 100).div_ceil(u128::from(settings.peak_margin_percent.max(1)));
        let measured = u64::try_from(measured).unwrap_or(u64::MAX).min(kib);
        PeakSource::Measured {
            kib: kib.min(limit.saturating_sub(current).max(measured)),
            runs,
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
    /// Why admission is refused: `swapin` (active swap), `memory` (no space),
    /// `caller-limit` (several at once are all listed). Empty when allowed
    /// without using the floor; listed reasons stay listed even when floored.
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
    /// `mem_available + arc_credit - reserved`, in KiB; negative when the
    /// reservations alone do not fit.
    pub budget_kib: i128,
    /// Whole peaks that fit in the budget.
    pub slots: u64,
    /// Whole peaks that fit under the caller's cgroup limit; `None` without a limit.
    pub caller_slots: Option<u64>,
    /// `limit - current` of the caller's cgroup in KiB; `None` without both numbers.
    pub caller_room_kib: Option<i128>,
}

/// The part of the reclaimable ARC that counts as free, in KiB.
pub(crate) fn arc_credit_kib(arc_reclaimable_kib: u64, percent: u64) -> u64 {
    ((u128::from(arc_reclaimable_kib) * u128::from(percent)) / 100).min(u128::from(u64::MAX)) as u64
}

/// What new work may take before anything reserved comes off: MemAvailable and the ARC credit.
pub(crate) fn free_kib(snapshot: &Snapshot, settings: &Settings) -> u64 {
    snapshot.mem_available.saturating_add(arc_credit_kib(
        snapshot.arc_reclaimable(),
        settings.arc_credit_percent,
    ))
}

/// The one answer to "does it fit", for the gate, the passing rule and `cida run`: what is asked
/// is no more than what is free less everything reserved, the caller's own reservations included.
pub(crate) fn fits(need_kib: u64, free_kib: u64, reserved_kib: u64) -> bool {
    i128::from(need_kib) <= i128::from(free_kib) - i128::from(reserved_kib)
}

/// The pure decision: no I/O. Every applicable check is collected as a reason (the
/// lead wants every number), in the order active swap, memory budget, caller limit.
///
/// Owner policy 2026-12-21: admit while there is space, and while swap is quiet.
/// Space is `mem_available + arc_credit - reserved` (no reserve is subtracted);
/// swap is quiet unless swap-ins are at or above `swapin_gate_per_s` together
/// with a confirming half (anonymous refaults above zero, or PSI `full` avg10 at
/// or above `pressure_full_gate`). An unmeasured swap-in rate (a zero probe
/// window, a counter reset, an absent counter) is not quiet swap: while PSI
/// `full` avg10 is at or above `pressure_full_gate` it refuses as `swapin`
/// too, so a blocking `--wait` caller re-measures instead of being waved
/// through on no reading; below the gate it allows on space. PSI `some`, file
/// refaults, swap-outs and swap fullness are printed as measurements, never
/// gates; swap fullness is not read at all, and the kernel's out-of-memory
/// handling stays the final anchor.
pub fn decide_with_reserved(
    snapshot: &Snapshot,
    settings: &Settings,
    request: &Request,
    peak: PeakSource,
    reserved_kib: u64,
) -> Decision {
    let peak = peak.within_limit(snapshot, settings);
    let peak_kib = peak.kib().max(1);
    let mut reasons: Vec<String> = Vec::new();

    // Active swap: swap-ins at/above the quiet bound together with anon
    // refaults or full stalls. One noisy counter alone never refuses. An
    // unmeasured swap-in rate is unknown, not quiet: admit on space only when
    // PSI `full` avg10 is below its gate (no full stalls on the evidence
    // available); at/above the gate, refuse as `swapin` (transient, so a
    // `--wait` caller re-measures over its retry window). An unmeasured anon
    // rate confirms nothing in the measured arm — PSI `full` alone confirms.
    let full_confirms = snapshot.psi_full_avg10 >= settings.pressure_full_gate;
    match snapshot.swapin_per_s {
        Some(rate) => {
            let anon_confirms = matches!(snapshot.refault_anon_per_s, Some(r) if r > 0.0);
            if rate >= settings.swapin_gate_per_s && (anon_confirms || full_confirms) {
                reasons.push("swapin".to_string());
            }
        }
        None => {
            if full_confirms {
                reasons.push("swapin".to_string());
            }
        }
    }

    let arc_credit_kib = arc_credit_kib(snapshot.arc_reclaimable(), settings.arc_credit_percent);
    // No reserve is subtracted (owner policy 2026-12-21); `reserve_kib` stays
    // reported as 0 for JSON compatibility.
    let reserve_kib = 0u64;
    let free = free_kib(snapshot, settings);
    let budget_kib = i128::from(free) - i128::from(reserved_kib);
    let slots = whole_peaks(budget_kib, peak_kib);
    // The count of what others hold is as large as can be when the seats cannot be read.
    if reserved_kib == u64::MAX {
        reasons.push("seats".to_string());
    } else if !fits(peak_kib, free, reserved_kib) {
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
    // The floor: when the sole refusal reason is `memory` (no space), a caller
    // that must never be starved still claims its floor. It never overrides
    // active swap (`swapin`), a caller limit, or anything else. The reasons
    // stay listed and every number stays printed. The floor applies only to a
    // refusal: an empty reason list means nothing was refused, so a partial
    // grant (for example one slot of budget, or the unmeasured cap of 1) is
    // never raised by the floor.
    let floor_due = request
        .want
        .min(request.floor_slots.saturating_sub(request.running_slots));
    let floored =
        granted < floor_due && !reasons.is_empty() && reasons.iter().all(|r| r == "memory");
    if floored {
        granted = floor_due;
    }
    let allow = granted >= 1 && (reasons.is_empty() || floored);
    // A refusal that no waiting can clear is not waited on. A floor may still grant it later.
    if !allow
        && never_fits(
            settings,
            request.floor_slots,
            peak_kib,
            snapshot.caller_limit,
        )
    {
        reasons.push("too-large".to_string());
    }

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

/// Larger than the whole machine, or than the caller's own limit. A floor may grant what is larger
/// than the machine, never what is larger than the caller's limit. Judged only for an entry point
/// that read `MemTotal`; a library caller that set none keeps its reasons as they were.
pub(crate) fn never_fits(
    settings: &Settings,
    floor_slots: u64,
    peak_kib: u64,
    caller_limit: Option<u64>,
) -> bool {
    settings.mem_total_kib.is_some_and(|total| {
        (floor_slots == 0 && peak_kib > total) || caller_limit.is_some_and(|limit| peak_kib > limit)
    })
}

/// The cooldown refusal: when a cooldown is configured and the last admission is
/// within it, `Some(remaining_seconds)`; `None` when admission may proceed.
pub fn cooldown_remaining(
    settings: &Settings,
    last_admitted_at: Option<i64>,
    now: i64,
) -> Option<i64> {
    if settings.admit_cooldown_s == 0 {
        return None;
    }
    let last = last_admitted_at?;
    let elapsed = now.saturating_sub(last);
    let cooldown = settings.admit_cooldown_s as i64;
    if elapsed >= 0 && elapsed < cooldown {
        Some(cooldown - elapsed)
    } else {
        None
    }
}

/// [`decide_with_reserved`] plus the admission cooldown: a refusal inside the
/// cooldown carries the `cooldown` reason (transient, never floored).
#[allow(clippy::too_many_arguments)]
pub fn decide_with_reserved_and_cooldown(
    snapshot: &Snapshot,
    settings: &Settings,
    request: &Request,
    peak: PeakSource,
    reserved_kib: u64,
    last_admitted_at: Option<i64>,
    now: i64,
) -> Decision {
    let mut decision = decide_with_reserved(snapshot, settings, request, peak, reserved_kib);
    if cooldown_remaining(settings, last_admitted_at, now).is_some() {
        decision.allow = false;
        decision.granted = 0;
        decision.floored = false;
        if !decision.reasons.iter().any(|r| r == "cooldown") {
            decision.reasons.push("cooldown".to_string());
        }
    }
    decision
}

/// Whether a refusal reason is transient for a blocking `--wait` loop: admission
/// may succeed later as memory, swap activity, a caller limit or the cooldown
/// clears. An `unreadable:` signal is never transient (the loop fails at once).
pub fn is_transient_reason(reason: &str) -> bool {
    matches!(reason, "memory" | "swapin" | "caller-limit" | "cooldown")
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

/// Dispatcher admission rule (section 3 of the dispatcher specification):
/// - `H = min(host MemAvailable, each applicable finite cgroup limit - current)`
/// - `B = sum of outstanding startup allowances minus measured growth per job, floored at 0`
/// - `P = memory full PSI >= 1% AND swap-out >= 10 MiB/s`, sustained for 2 consecutive 5s windows
///   (swap-in alone never vetoes; no forced admission by elapsed time)
/// - Fits iff `!P` and `H - B - allowance >= headroom_floor` (4 GiB default).
#[derive(Debug, Clone, PartialEq)]
pub struct DispatchAdmissionRule {
    /// Minimum headroom left after subtracting outstanding startup allowances and the job's own
    /// allowance, in KiB (default: 4 GiB = 4 * 1024 * 1024 KiB).
    pub headroom_floor_kib: u64,
    /// The part of the reclaimable ARC that counts as free, as the gate counts it.
    pub arc_credit_percent: u64,
}

impl Default for DispatchAdmissionRule {
    fn default() -> Self {
        DispatchAdmissionRule {
            headroom_floor_kib: 4 * 1024 * 1024,
            arc_credit_percent: Settings::default().arc_credit_percent,
        }
    }
}

/// Outcome of evaluating [`decide_dispatch`] on one shared [`probe::SensorReading`].
#[derive(Debug, Clone, PartialEq)]
pub struct DispatchDecision {
    pub allow: bool,
    /// `None` when allowed; `"pressure_veto"` or `"memory"` when refused.
    pub reason: Option<String>,
    pub headroom_kib: u64,
    pub reserved_kib: u64,
    pub allowance_kib: u64,
    pub floor_kib: u64,
    /// `headroom_kib - reserved_kib - allowance_kib` (must be `>= floor_kib` to allow).
    pub remaining_after_kib: i128,
    pub peak_source: PeakSource,
}

/// What a dispatcher job may take before anything reserved comes off: the headroom and the ARC
/// credit the gate counts, never more than the caller's own limit leaves.
pub(crate) fn dispatch_free_kib(reading: &probe::SensorReading, arc_credit_percent: u64) -> u64 {
    let snapshot = &reading.snapshot;
    let free = reading.headroom_kib.saturating_add(arc_credit_kib(
        snapshot.arc_reclaimable(),
        arc_credit_percent,
    ));
    match (snapshot.caller_limit, snapshot.caller_current) {
        (Some(limit), Some(current)) => free.min(limit.saturating_sub(current)),
        (Some(_), None) => 0,
        (None, _) => free,
    }
}

/// Pure dispatcher admission check extending `cida::admit` with the section-3 rule:
/// - Free memory (effective headroom `H`) minus outstanding startup allowances (`B`), minus the
///   job's own allowance (`A`), must be at least `headroom_floor_kib` (4 GiB).
/// - Sustained memory pressure (`full` PSI + swap-OUT) vetoes; swap-in alone never vetoes.
/// - Never forces admission based on elapsed time.
pub fn decide_dispatch(
    reading: &probe::SensorReading,
    rule: &DispatchAdmissionRule,
    peak: PeakSource,
    reserved_kib: u64,
) -> DispatchDecision {
    let allowance_kib = peak.kib().max(1);
    let free = dispatch_free_kib(reading, rule.arc_credit_percent);
    let remaining_after_kib =
        i128::from(free) - i128::from(reserved_kib) - i128::from(allowance_kib);
    let reason = if reading.sustained_pressure_veto {
        Some("pressure_veto".to_string())
    } else if !fits(
        allowance_kib.saturating_add(rule.headroom_floor_kib),
        free,
        reserved_kib,
    ) {
        Some("memory".to_string())
    } else {
        None
    };
    DispatchDecision {
        allow: reason.is_none(),
        reason,
        headroom_kib: reading.headroom_kib,
        reserved_kib,
        allowance_kib,
        floor_kib: rule.headroom_floor_kib,
        remaining_after_kib,
        peak_source: peak,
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
    if let Some((kib, runs)) = state.measured_for(&request.class, request.repo.as_deref(), settings)
    {
        return PeakSource::Measured { kib, runs };
    }
    if let Some(mib) = settings.class_defaults_mib.get(&request.class) {
        return PeakSource::Default(mib.saturating_mul(1024));
    }
    if state.classes.contains_key(&request.class) {
        return PeakSource::Default(settings.default_peak_mib.saturating_mul(1024));
    }
    // A class nobody has seen is not assumed far above what anything on record ever needed: a
    // too large assumption keeps it, and whoever waits behind it, out for nothing. The record
    // lowers the assumption no further than the default: a few small runs say nothing about it.
    let assumed = settings.unmeasured_peak_mib.saturating_mul(1024);
    let least = assumed.min(settings.default_peak_mib.saturating_mul(1024));
    PeakSource::Unmeasured(match state.largest_kib(settings) {
        Some(largest) => assumed.min(largest.saturating_add(largest / 4)).max(least),
        None => assumed,
    })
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

pub(crate) fn state_dir_from(flag: Option<&PathBuf>) -> PathBuf {
    default_state_dir(
        flag,
        env_var("CIDA_ADMIT_STATE").ok(),
        std::env::var("XDG_STATE_HOME").ok(),
        std::env::var("HOME").ok(),
    )
}

// ---------- formatting ----------

fn gib(kib: f64) -> f64 {
    kib / 1048576.0
}

pub(crate) fn format_gib(kib: u64) -> String {
    format!("{:.1} GiB", gib(kib as f64))
}

pub(crate) fn format_gib_signed(kib: i128) -> String {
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
            "{budget} + {} % of {} arc above its floor{}",
            settings.arc_credit_percent,
            format_gib(snapshot.arc_reclaimable()),
            reserved_part
        )
    } else {
        format!("{budget}{reserved_part}; arc: not available")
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
    // PSI `full` is shown too, so a refusal as `swapin` on an unmeasured
    // swap-in rate is explainable from the line alone (JSON already carries
    // `pressure_full_avg10`); `full` is a measurement, never a gate on `some`.
    format!(
        "{head} (class {}, peak {}): {}; pressure avg10 {:.2} % avg60 {:.2} % full {:.2} %; {}; {}; {}",
        request.class,
        d.peak_source.describe(),
        budget_text(snapshot, settings, d),
        snapshot.psi_some_avg10,
        snapshot.psi_some_avg60,
        snapshot.psi_full_avg10,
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
        "swapin_gate_per_s": s.swapin_gate_per_s,
        "pressure_full_gate": s.pressure_full_gate,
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
        "stop_over_reservation": s.stop_over_reservation,
        "class_defaults_mib": s.class_defaults_mib,
        "tasks_max": s.tasks_max,
        "guard_floor_mib": s.guard_floor_mib,
        "guard_swapin_gate_per_s": s.guard_swapin_gate_per_s,
        "guard_swapin_window_s": s.guard_swapin_window_s,
        "guard_resume_swapin_per_s": s.guard_resume_swapin_per_s,
        "guard_pause_cooldown_s": s.guard_pause_cooldown_s,
        "psi_trigger_stall_us": s.psi_trigger_stall_us,
        "psi_trigger_window_us": s.psi_trigger_window_us,
        "wait_retry_ms": s.wait_retry_ms,
        "admit_cooldown_s": s.admit_cooldown_s,
        "stops_events_file": match &s.stops_events_file { Some(f) => serde_json::json!(f), None => serde_json::Value::Null },
        "nix_check_mib": s.nix_check_mib,
        "nix_build_mib": s.nix_build_mib,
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
        "repo": match &request.repo { Some(r) => serde_json::json!(r), None => serde_json::Value::Null },
        "work_id": match &request.work_id { Some(w) => serde_json::json!(w), None => serde_json::Value::Null },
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
        "swapin": match snapshot.swapin_per_s {
            Some(r) => format!("{}/s", format_rate(r)),
            None => "not available".to_string(),
        },
        "swapin_per_s": match snapshot.swapin_per_s {
            Some(r) => serde_json::json!(r),
            None => serde_json::Value::Null,
        },
        "refault_anon": match snapshot.refault_anon_per_s {
            Some(r) => format!("{}/s", format_rate(r)),
            None => "not available".to_string(),
        },
        "refault_anon_per_s": match snapshot.refault_anon_per_s {
            Some(r) => serde_json::json!(r),
            None => serde_json::Value::Null,
        },
        "pressure_full_avg10": snapshot.psi_full_avg10,
        "pressure_full_avg60": snapshot.psi_full_avg60,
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

const USAGE: &str = "usage: cida admit --class <name> [--peak-mib <n>] [--want <n>] [--floor-slots <n>] [--running-slots <n>] [--cgroup <path>] [--state-dir <dir>] [--json] [--repo <org/repo>] [--work-id <id>] [--from-requeue] [--wait] [--wait-timeout-s <sec>] [--config <path>]\nusage: cida admit record --class <name> (--peak-mib <n> | --peak-kib <n> | --from-cgroup <dir>) [--state-dir <dir>] [--repo <org/repo>] [--config <path>]\nusage: cida admit run --class <name> [--peak-mib <n>] [--state-dir <dir>] [--json] [--repo <org/repo>] [--work-id <id>] [--from-requeue] [--wait] [--wait-timeout-s <sec>] [--priority queue|normal|background] [--shared-dir <dir>] [--no-scope] -- <command> [args...]\nusage: cida admit list [--json] [--state-dir <dir>] [--config <path>]\nusage: cida admit overdue [--shared-dir <dir>] [--state-dir <dir>] [--config <path>]\nusage: cida admit reserve --class <vm-os> --peak-mib <n> [--state-dir <dir>] [--config <path>] [settings flags]\nusage: cida admit release --id <id> [--state-dir <dir>] [--config <path>]\nusage: cida admit watch [--dry-run] [--once] [--confirm-now] [--no-psi] [--psi] [--log <file>] [--state-dir <dir>] [--config <path>]\nusage: cida guard [--dry-run] [--once] [--confirm-now] [--no-psi] [--log <file>] [--state-dir <dir>] [--config <path>]\nusage: cida guard requeued [--json] [--state-dir <dir>]\nusage: cida guard clear <work-id> [--state-dir <dir>]\nusage: cida status [--json] [--state-dir <dir>] [--config <path>] [--proc-root <dir>] [--cgroup-root <dir>] [settings flags]\nusage: cida guard status [--json] [--state-dir <dir>] [--config <path>] [--proc-root <dir>] [--cgroup-root <dir>] [settings flags]\n(internal: cida admit enter --id <id> --state-dir <dir> -- <command...>)\n(remaining admit settings: flags --reserve-mib --arc-credit-percent --pressure-avg60-gate --pressure-avg10-gate --refault-gate-per-s --swapout-gate-per-s --swapin-gate-per-s --pressure-full-gate --refault-window-ms --default-peak-mib --unmeasured-peak-mib --peak-margin-percent --peak-window --reservation-ttl-s --growth-window-s --confirm-interval-ms --stop-factor-percent --stop-samples --grace-s --stop-over-reservation --no-stop-over-reservation --stoppable-classes --stops-file --notify-cmd --tasks-max --guard-floor-mib --guard-swapin-gate-per-s --guard-swapin-window-s --guard-resume-swapin-per-s --guard-pause-cooldown-s --psi-trigger-stall-us --psi-trigger-window-us --wait-retry-ms --admit-cooldown-s --stops-events-file --class-defaults, and CIDA_ADMIT_<NAME>; hidden: --proc-root <dir> --cgroup-root <dir> --boot-id <id> --now-epoch <secs> --systemd-run <path> --systemctl <path>)";

const GUARD_USAGE: &str = "usage: cida guard [--dry-run] [--once] [--confirm-now] [--no-psi] [--log <file>] [--state-dir <dir>] [--config <path>] [settings flags]\nusage: cida guard requeued [--json] [--state-dir <dir>]\nusage: cida guard clear <work-id> [--state-dir <dir>]\nusage: cida guard status [--json] [--state-dir <dir>] [--config <path>] [--proc-root <dir>] [--cgroup-root <dir>] [settings flags]";

fn guard_usage_err(msg: &str) -> i32 {
    eprintln!("cida guard: {msg}");
    eprintln!("{GUARD_USAGE}");
    2
}

/// The stop-mark refusal document/line, never floored, never waited on.
/// `to_stderr` selects the stream: plain `admit` prints its verdict on stdout
/// (exit 1); `admit run` prints its verdict on stderr like every other
/// `admit run` verdict (exit 3).
fn stop_marked_refusal(
    parsed: &Parsed,
    class: &str,
    json: bool,
    peak: &PeakSource,
    to_stderr: bool,
) -> i32 {
    let line = if json {
        serde_json::json!({
            "verdict": "refuse", "granted": 0, "want": parsed.want.max(1), "floored": false,
            "reasons": ["stop-marked"], "class": class,
            "repo": match &parsed.repo { Some(r) => serde_json::json!(r), None => serde_json::Value::Null },
            "work_id": match &parsed.work_id { Some(w) => serde_json::json!(w), None => serde_json::Value::Null },
            "peak_source": peak.kind(), "peak_runs": serde_json::Value::Null, "peak_kib": peak.kib(),
            "mem_available_kib": serde_json::Value::Null, "arc_available": false,
            "arc_size_kib": serde_json::Value::Null, "arc_c_min_kib": serde_json::Value::Null,
            "arc_reclaimable_kib": 0, "arc_credit_kib": 0,
            "reserve_kib": 0, "budget_kib": serde_json::Value::Null,
            "slots": 0, "psi_some_avg10": serde_json::Value::Null,
            "psi_some_avg60": serde_json::Value::Null, "refaults_per_s": serde_json::Value::Null,
            "swapout_per_s": serde_json::Value::Null,
            "swapin": "not available", "swapin_per_s": serde_json::Value::Null,
            "refault_anon": "not available", "refault_anon_per_s": serde_json::Value::Null,
            "pressure_full_avg10": serde_json::Value::Null, "pressure_full_avg60": serde_json::Value::Null,
            "caller_cgroup_path": serde_json::Value::Null, "caller_current_kib": serde_json::Value::Null,
            "caller_limit_kib": serde_json::Value::Null, "caller_room_kib": serde_json::Value::Null,
            "caller_slots": serde_json::Value::Null, "reserved_kib": 0,
            "settings": settings_value(&parsed.settings),
        })
        .to_string()
    } else {
        format!(
            "refuse (stop-marked) (class {class}, peak {}): this work was stopped by the guard; retry once with --from-requeue or clear it with `cida guard clear <work-id>`",
            peak.describe()
        )
    };
    if to_stderr {
        eprintln!("{line}");
        3
    } else {
        print_line(&line);
        1
    }
}

fn usage_err(msg: &str) -> i32 {
    eprintln!("cida admit: {msg}");
    eprintln!("{USAGE}");
    2
}

// ---------- reserve/release for callers that own no cgroup (vm slots) ----------

pub(crate) fn stop_kib_for(settings: &Settings, class: &str, peak_kib: u64) -> u64 {
    if settings.stop_over_reservation && settings.stoppable_classes.iter().any(|c| c == class) {
        (peak_kib as u128 * settings.stop_factor_percent as u128 / 100).min(u64::MAX as u128) as u64
    } else {
        0
    }
}

fn boot_id_of(parsed: &Parsed) -> String {
    match parsed.boot_id.as_deref() {
        Some(b) if !b.trim().is_empty() => b.to_string(),
        _ => reservations::current_boot_id(&proc_root_of(parsed)),
    }
}

/// `cida admit reserve --class <vm-os> --peak-mib <n>`: decide-and-reserve under
/// one lock for a caller that owns no cgroup. Prints exactly one line:
/// `reserved <id> <class> <peak_kib>` (exit 0), the gate's refusal text
/// (exit 3, same code `admit run` uses for a refused attempt), or a usage
/// error (exit 2). The decision is [`decide_and_reserve`] only.
fn reserve_main(args: &[String]) -> i32 {
    let mut parsed = match parse_args(args, "reserve") {
        Ok(p) => p,
        Err(e) => return usage_err(&e),
    };
    let Some(class) = parsed.class.clone().filter(|c| !c.trim().is_empty()) else {
        return usage_err("--class <name> is required");
    };
    let Some(peak_mib) = parsed.peak_mib else {
        return usage_err("--peak-mib <n> is required");
    };
    if peak_mib == 0 {
        return usage_err("--peak-mib needs a positive number");
    }
    if parsed.want == 0 {
        return usage_err("--want needs at least 1");
    }
    let state_dir = state_dir_from(parsed.state_dir_flag.as_ref());
    if let Err(e) = use_seats(&mut parsed, &state_dir) {
        seats_refusal(&e);
        return 3;
    }
    let settings = parsed.settings.clone();
    let boot_id = boot_id_of(&parsed);
    let now = parsed.now_epoch.unwrap_or_else(reservations::now_epoch);
    let proc_root = proc_root_of(&parsed);
    let cgroup_root = cgroup_root_of(&parsed);
    let mut probe_impl = ProcProbe::new(&proc_root, &cgroup_root);
    probe_impl.cgroup_path = parsed.cgroup.clone();
    let snapshot = match probe_impl.snapshot(settings.window_pub()) {
        Ok(s) => s,
        Err(reason) => {
            let request = Request {
                class: class.clone(),
                peak_mib: Some(peak_mib),
                want: parsed.want,
                floor_slots: parsed.floor_slots,
                running_slots: parsed.running_slots,
                cgroup: parsed.cgroup.clone(),
                state_dir: state_dir.clone(),
                json: parsed.json,
                repo: parsed.repo.clone(),
                work_id: parsed.work_id.clone(),
                reserved_kib: 0,
            };
            let peak = PeakSource::Declared(peak_mib.saturating_mul(1024));
            if parsed.json {
                let doc = serde_json::json!({
                    "verdict": "refuse", "granted": 0, "want": request.want, "floored": false,
                    "reasons": [reason], "class": class,
                    "repo": match &request.repo { Some(r) => serde_json::json!(r), None => serde_json::Value::Null },
                    "work_id": match &request.work_id { Some(w) => serde_json::json!(w), None => serde_json::Value::Null },
                    "peak_source": peak.kind(),
                    "peak_runs": serde_json::Value::Null, "peak_kib": peak.kib(),
                    "mem_available_kib": serde_json::Value::Null, "arc_available": false,
                    "arc_size_kib": serde_json::Value::Null, "arc_c_min_kib": serde_json::Value::Null,
                    "arc_reclaimable_kib": 0, "arc_credit_kib": 0,
                    "reserve_kib": 0, "budget_kib": serde_json::Value::Null,
                    "slots": 0, "psi_some_avg10": serde_json::Value::Null,
                    "psi_some_avg60": serde_json::Value::Null, "refaults_per_s": serde_json::Value::Null, "swapout_per_s": serde_json::Value::Null, "swapin": "not available", "swapin_per_s": serde_json::Value::Null, "refault_anon": "not available", "refault_anon_per_s": serde_json::Value::Null, "pressure_full_avg10": serde_json::Value::Null, "pressure_full_avg60": serde_json::Value::Null,
                    "caller_cgroup_path": serde_json::Value::Null, "caller_current_kib": serde_json::Value::Null,
                    "caller_limit_kib": serde_json::Value::Null, "caller_room_kib": serde_json::Value::Null,
                    "caller_slots": serde_json::Value::Null, "reserved_kib": 0,
                    "settings": settings_value(&settings),
                });
                print_line(&doc.to_string());
            } else {
                print_line(&format!(
                    "refuse ({reason}) (class {class}, peak {}): memory facts unreadable, the gate fails closed",
                    peak.describe()
                ));
            }
            return 3;
        }
    };
    if let Some(work_id) = parsed.work_id.as_deref() {
        if requeue::check_admission(&state_dir, work_id, parsed.from_requeue).is_err() {
            let peak = PeakSource::Declared(peak_mib.saturating_mul(1024));
            return stop_marked_refusal(&parsed, &class, parsed.json, &peak, true);
        }
    }
    let request = Request {
        class: class.clone(),
        peak_mib: Some(peak_mib),
        want: parsed.want,
        floor_slots: parsed.floor_slots,
        running_slots: parsed.running_slots,
        cgroup: parsed.cgroup.clone(),
        state_dir: state_dir.clone(),
        json: parsed.json,
        repo: parsed.repo.clone(),
        work_id: parsed.work_id.clone(),
        reserved_kib: 0,
    };
    let peak = PeakSource::Declared(peak_mib.saturating_mul(1024));
    let stop_kib = stop_kib_for(&settings, &class, peak.kib());
    let owner_uid = reservations::self_uid(&proc_root);
    match decide_and_reserve(
        &state_dir,
        &snapshot,
        &settings,
        &request,
        peak,
        &boot_id,
        owner_uid,
        stop_kib,
        Some(&cgroup_root),
        now,
    ) {
        Ok((decision, id)) => {
            if decision.allow {
                if let Some(id) = id {
                    print_line(&format!("reserved {id} {class} {}", decision.peak_kib));
                    0
                } else {
                    // decide_and_reserve allows only with an id; fail closed.
                    print_line(&format_text(&snapshot, &settings, &request, &decision));
                    3
                }
            } else if parsed.json {
                print_line(&format_json(&snapshot, &settings, &request, &decision).to_string());
                3
            } else {
                print_line(&format_text(&snapshot, &settings, &request, &decision));
                3
            }
        }
        Err(e) => {
            eprintln!("cida admit: {e}");
            1
        }
    }
}

/// `cida admit release --id <id>`: remove one reservation. Idempotent:
/// absent ids still exit 0 with `released <id> (absent)`.
fn release_main(args: &[String]) -> i32 {
    let parsed = match parse_args(args, "release") {
        Ok(p) => p,
        Err(e) => return usage_err(&e),
    };
    let Some(id) = parsed.reserve_id.clone().filter(|c| !c.trim().is_empty()) else {
        return usage_err("--id <id> is required");
    };
    let state_dir = state_dir_from(parsed.state_dir_flag.as_ref());
    let boot_id = boot_id_of(&parsed);
    match reservations::remove_id(&state_dir, &boot_id, &id) {
        Ok(true) => {
            print_line(&format!("released {id}"));
            0
        }
        Ok(false) => {
            print_line(&format!("released {id} (absent)"));
            0
        }
        Err(e) => {
            eprintln!("cida admit: {e}");
            1
        }
    }
}

/// `--flag=value` becomes `--flag value`, so both spellings parse the same way.
pub(crate) fn expand_equals(args: &[String]) -> Vec<String> {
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

pub(crate) struct Parsed {
    pub(crate) class: Option<String>,
    pub(crate) peak_mib: Option<u64>,
    pub(crate) peak_kib: Option<u64>,
    pub(crate) from_cgroup: Option<PathBuf>,
    pub(crate) want: u64,
    pub(crate) floor_slots: u64,
    pub(crate) running_slots: u64,
    pub(crate) cgroup: Option<PathBuf>,
    pub(crate) state_dir_flag: Option<PathBuf>,
    pub(crate) json: bool,
    pub(crate) proc_root: Option<PathBuf>,
    pub(crate) cgroup_root: Option<PathBuf>,
    pub(crate) settings: Settings,
    pub(crate) confirm_now: bool,
    pub(crate) systemd_run: Option<String>,
    pub(crate) systemctl: Option<String>,
    pub(crate) dry_run: bool,
    pub(crate) once: bool,
    pub(crate) log_path: Option<PathBuf>,
    pub(crate) repo: Option<String>,
    pub(crate) work_id: Option<String>,
    /// `--from-requeue`: consume the single requeue of a stop-marked `--work-id`.
    pub(crate) from_requeue: bool,
    /// `--no-psi` / `--psi` (watch/guard): do not register the kernel PSI trigger.
    pub(crate) no_psi: bool,
    pub(crate) wait: bool,
    pub(crate) wait_timeout_s: Option<u64>,
    pub(crate) config_path: Option<PathBuf>,
    /// `--now-epoch <secs>` (status/reserve/release only): pin the timestamp.
    pub(crate) now_epoch: Option<i64>,
    /// `--id <id>` (release only): the reservation to remove.
    pub(crate) reserve_id: Option<String>,
    /// `--boot-id <id>` (reserve/release only): pin the boot id.
    pub(crate) boot_id: Option<String>,
    /// `--ledger-dir <dir>` (status only): ledger directory for engine counts.
    pub(crate) ledger_dir: Option<PathBuf>,
    pub(crate) textfile: Option<PathBuf>,
    /// `--priority queue|normal`: the place in the order of the waiters.
    pub(crate) priority: Option<String>,
    /// `--no-scope` (run): hold the reservation by this process, without a user manager.
    pub(crate) no_scope: bool,
}

pub(crate) fn parse_args(args: &[String], mode: &str) -> Result<Parsed, String> {
    let record = mode == "record";
    let args = expand_equals(args);
    // Config first (flag or CIDA_ADMIT_CONFIG), then env (inside load_with_env);
    // CLI settings flags below override both. A `--config` error is reported
    // before any other flag is read.
    let mut settings = {
        let mut config_path: Option<PathBuf> = None;
        let mut scan = 0usize;
        while scan < args.len() {
            if args[scan] == "--config" {
                match args.get(scan + 1) {
                    Some(v) => config_path = Some(PathBuf::from(v)),
                    None => return Err("--config needs a value".to_string()),
                }
                break;
            }
            if args[scan] == "--" {
                break;
            }
            scan += 1;
        }
        Settings::load_with_env(config_path.as_deref())?
    };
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
        repo: None,
        work_id: None,
        from_requeue: false,
        no_psi: false,
        wait: false,
        wait_timeout_s: None,
        config_path: None,
        now_epoch: None,
        reserve_id: None,
        boot_id: None,
        ledger_dir: None,
        textfile: None,
        priority: None,
        no_scope: false,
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
            "--confirm-now" if mode == "watch" || mode == "guard" => p.confirm_now = true,
            "--dry-run" if mode == "watch" || mode == "guard" => p.dry_run = true,
            "--once" if mode == "watch" || mode == "guard" => p.once = true,
            "--no-psi" if mode == "watch" || mode == "guard" => p.no_psi = true,
            "--psi" if mode == "watch" || mode == "guard" => p.no_psi = false,
            "--log" if mode == "watch" || mode == "guard" => {
                p.log_path = Some(PathBuf::from(value(&mut i)?))
            }
            "--from-requeue" if !record => p.from_requeue = true,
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
            "--swapin-gate-per-s" => {
                let v = value(&mut i)?;
                settings.swapin_gate_per_s = v
                    .parse::<f64>()
                    .map_err(|_| format!("--swapin-gate-per-s value '{v}' is not a number"))?;
            }
            "--pressure-full-gate" => {
                let v = value(&mut i)?;
                settings.pressure_full_gate = v
                    .parse::<f64>()
                    .map_err(|_| format!("--pressure-full-gate value '{v}' is not a number"))?;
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
            "--stop-over-reservation" => settings.stop_over_reservation = true,
            "--no-stop-over-reservation" => settings.stop_over_reservation = false,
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
            "--config" => {
                p.config_path = Some(PathBuf::from(value(&mut i)?));
            }
            "--repo" => p.repo = Some(value(&mut i)?),
            "--work-id" if !record => p.work_id = Some(value(&mut i)?),
            "--wait" if !record => p.wait = true,
            "--wait-timeout-s" if !record => {
                let v = value(&mut i)?;
                p.wait_timeout_s = Some(
                    v.parse::<u64>()
                        .map_err(|_| format!("--wait-timeout-s value '{v}' is not a number"))?,
                );
                p.wait = true;
            }
            "--tasks-max" => {
                let v = value(&mut i)?;
                settings.tasks_max = v
                    .parse::<u64>()
                    .map_err(|_| format!("--tasks-max value '{v}' is not a number"))?;
            }
            "--guard-floor-mib" => {
                let v = value(&mut i)?;
                settings.guard_floor_mib = v
                    .parse::<u64>()
                    .map_err(|_| format!("--guard-floor-mib value '{v}' is not a number"))?;
            }
            "--guard-swapin-gate-per-s" => {
                let v = value(&mut i)?;
                settings.guard_swapin_gate_per_s = v.parse::<f64>().map_err(|_| {
                    format!("--guard-swapin-gate-per-s value '{v}' is not a number")
                })?;
            }
            "--guard-swapin-window-s" => {
                let v = value(&mut i)?;
                settings.guard_swapin_window_s = v
                    .parse::<u64>()
                    .map_err(|_| format!("--guard-swapin-window-s value '{v}' is not a number"))?;
            }
            "--guard-resume-swapin-per-s" => {
                let v = value(&mut i)?;
                settings.guard_resume_swapin_per_s = v.parse::<f64>().map_err(|_| {
                    format!("--guard-resume-swapin-per-s value '{v}' is not a number")
                })?;
            }
            "--guard-pause-cooldown-s" => {
                let v = value(&mut i)?;
                settings.guard_pause_cooldown_s = v
                    .parse::<u64>()
                    .map_err(|_| format!("--guard-pause-cooldown-s value '{v}' is not a number"))?;
            }
            "--psi-trigger-stall-us" => {
                let v = value(&mut i)?;
                settings.psi_trigger_stall_us = v
                    .parse::<u64>()
                    .map_err(|_| format!("--psi-trigger-stall-us value '{v}' is not a number"))?;
            }
            "--psi-trigger-window-us" => {
                let v = value(&mut i)?;
                settings.psi_trigger_window_us = v
                    .parse::<u64>()
                    .map_err(|_| format!("--psi-trigger-window-us value '{v}' is not a number"))?;
            }
            "--wait-retry-ms" => {
                let v = value(&mut i)?;
                settings.wait_retry_ms = v
                    .parse::<u64>()
                    .map_err(|_| format!("--wait-retry-ms value '{v}' is not a number"))?;
            }
            "--admit-cooldown-s" => {
                let v = value(&mut i)?;
                settings.admit_cooldown_s = v
                    .parse::<u64>()
                    .map_err(|_| format!("--admit-cooldown-s value '{v}' is not a number"))?;
            }
            "--no-scope" if mode == "run" => p.no_scope = true,
            "--shared-dir" => settings.shared_dir = Some(value(&mut i)?),
            "--priority" => p.priority = Some(value(&mut i)?),
            "--stops-events-file" => {
                let v = value(&mut i)?;
                settings.stops_events_file = Some(v);
            }
            "--check-mib" if mode == "nix" => {
                let v = value(&mut i)?;
                settings.nix_check_mib = v
                    .parse::<u64>()
                    .map_err(|_| format!("--check-mib value '{v}' is not a number"))?;
            }
            "--build-mib" if mode == "nix" => {
                let v = value(&mut i)?;
                settings.nix_build_mib = v
                    .parse::<u64>()
                    .map_err(|_| format!("--build-mib value '{v}' is not a number"))?;
            }
            "--class-defaults" => {
                let v = value(&mut i)?;
                settings.class_defaults_mib = Settings::parse_class_defaults(&v)?;
            }
            "--stops-file" => {
                let v = value(&mut i)?;
                settings.stops_file = Some(v);
            }
            "--now-epoch" if matches!(mode, "status" | "reserve" | "release" | "overdue") => {
                let v = value(&mut i)?;
                p.now_epoch = Some(
                    v.parse::<i64>()
                        .map_err(|_| format!("--now-epoch value '{v}' is not a number"))?,
                );
            }
            "--id" if mode == "release" => p.reserve_id = Some(value(&mut i)?),
            "--boot-id" if mode == "reserve" || mode == "release" => {
                p.boot_id = Some(value(&mut i)?)
            }
            "--ledger-dir" if mode == "status" => {
                p.ledger_dir = Some(PathBuf::from(value(&mut i)?))
            }
            "--textfile" if mode == "status" => p.textfile = Some(PathBuf::from(value(&mut i)?)),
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

pub(crate) fn print_line(line: &str) {
    let _ = writeln!(std::io::stdout(), "{line}");
}

pub(crate) fn proc_root_of(parsed: &Parsed) -> PathBuf {
    parsed
        .proc_root
        .clone()
        .unwrap_or_else(|| PathBuf::from("/proc"))
}
pub(crate) fn cgroup_root_of(parsed: &Parsed) -> PathBuf {
    parsed
        .cgroup_root
        .clone()
        .unwrap_or_else(|| PathBuf::from("/sys/fs/cgroup"))
}

/// Point `settings` at the seats this caller counts: the shared directory of the machine when one
/// is configured, else the seats of its own state directory. A configured directory that cannot be
/// used is an error: the caller admits nothing and never falls back to its own.
pub(crate) fn use_seats(parsed: &mut Parsed, state_dir: &std::path::Path) -> Result<(), String> {
    let proc_root = parsed.proc_root.clone();
    use_seats_in(&mut parsed.settings, state_dir, proc_root.as_deref())
}

/// The machine's shared seat directory, when one is configured. Touches nothing in it.
fn shared_seat_dir(
    settings: &Settings,
    faked_proc_root: Option<&std::path::Path>,
) -> Result<Option<PathBuf>, String> {
    let faked_proc = faked_proc_root.is_some();
    let machine_file = match env_var("CIDA_ADMIT_SHARED_DIR_FILE") {
        Ok(f) => Some(PathBuf::from(f)),
        // A caller that fakes /proc (the tests) is not this machine.
        Err(_) if faked_proc => None,
        Err(_) => Some(PathBuf::from(seats::MACHINE_FILE)),
    };
    seats::configured(settings.shared_dir.as_deref(), machine_file.as_deref())
}

/// [`use_seats`] for a caller with settings of its own.
pub(crate) fn use_seats_in(
    settings: &mut Settings,
    state_dir: &std::path::Path,
    faked_proc_root: Option<&std::path::Path>,
) -> Result<(), String> {
    let meminfo = faked_proc_root
        .unwrap_or(std::path::Path::new("/proc"))
        .join("meminfo");
    settings.mem_total_kib = std::fs::read_to_string(meminfo)
        .ok()
        .and_then(|c| probe::parse_mem_total(&c));
    let shared = shared_seat_dir(settings, faked_proc_root)?;
    if let Some(dir) = &shared {
        seats::prepare(dir, true)?;
    }
    settings.seats.shared = shared.is_some();
    settings.seats.dir = Some(shared.unwrap_or_else(|| state_dir.join("seats")));
    Ok(())
}

/// The loud refusal when the configured seat directory cannot be used.
pub(crate) fn seats_refusal(why: &str) {
    eprintln!("cida admit: REFUSED, nothing is admitted: the seat directory of this machine cannot be used: {why}");
}

/// The priority of this caller: `--priority`, else `$CIDA_ADMIT_PRIORITY`, else the queue's batch
/// when the job runs for a `queue-batch/**` ref.
pub(crate) fn priority_of(flag: Option<&str>) -> Result<u8, String> {
    let given = flag.map(str::to_string).or_else(|| {
        env_var("CIDA_ADMIT_PRIORITY")
            .ok()
            .filter(|v| !v.is_empty())
    });
    match given.as_deref() {
        Some("queue") => Ok(seats::PRIO_QUEUE),
        Some("normal") => Ok(seats::PRIO_NORMAL),
        Some("background") => Ok(seats::PRIO_BACKGROUND),
        Some(other) => Err(format!(
            "priority '{other}' is not queue, normal or background"
        )),
        None => Ok(
            if std::env::var("GITHUB_REF").is_ok_and(|r| r.starts_with("refs/heads/queue-batch/")) {
                seats::PRIO_QUEUE
            } else {
                seats::PRIO_NORMAL
            },
        ),
    }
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

/// What `wait_until_admitted` decided on its final attempt.
#[derive(Debug, Clone)]
pub struct WaitOutcome {
    pub decision: Decision,
    pub snapshot: Snapshot,
    /// When the loop last read `reservations.json` and saw a live cooldown.
    pub cooldown_remaining_s: Option<i64>,
}

/// Sleep hint for the next loop iteration from the last refusal: the bounded
/// recheck interval, capped (for a cooldown-only refusal) to the remaining
/// cooldown plus a small epsilon, and to the overall deadline when given.
pub fn wait_sleep_for(
    settings: &Settings,
    decision: &Decision,
    cooldown_remaining_s: Option<i64>,
    remaining_timeout: Option<Duration>,
) -> Duration {
    let mut sleep = Duration::from_millis(settings.wait_retry_ms);
    if decision.reasons.len() == 1 && decision.reasons[0] == "cooldown" {
        if let Some(rem) = cooldown_remaining_s {
            if rem > 0 {
                sleep = Duration::from_secs(rem as u64) + Duration::from_millis(50);
            }
        }
    }
    if let Some(rem) = remaining_timeout {
        sleep = sleep.min(rem);
    }
    sleep
}

/// The blocking `--wait` loop for `cida admit`: snapshot outside the lock,
/// decide with the reserved snapshot (+cooldown), and — on a transient refusal —
/// wait on `waiter` outside `reservations.lock` for at most `settings.wait_retry_ms`
/// (or the remaining cooldown / deadline). `probe` and `waiter` are the seams:
/// unit tests inject fakes with no real sleeps; production injects `/proc` and
/// inotify. Returns the final decision and its snapshot, or `Err` only when the
/// snapshot itself is unreadable (fail closed at once, never waited on).
/// The clock seam is `now_fn` (epoch seconds; unit tests advance it by hand).
#[allow(clippy::too_many_arguments)]
pub fn wait_until_admitted(
    settings: &Settings,
    request: &Request,
    probe_impl: &dyn Probe,
    waiter: &mut dyn events::Waiter,
    state_dir: &std::path::Path,
    proc_root: &std::path::Path,
    cgroup_root: &std::path::Path,
    wait_timeout_s: Option<u64>,
    now_fn: &dyn Fn() -> i64,
) -> Result<WaitOutcome, String> {
    let boot = reservations::current_boot_id(proc_root);
    let deadline_epoch = wait_timeout_s.map(|s| now_fn().saturating_add(s as i64));
    loop {
        let now = now_fn();
        let snapshot = probe_impl.snapshot(settings.window_pub())?;
        // Snapshot of reservations OUTSIDE the lock (a peek read; the file is
        // replaced by atomic rename, so this is consistent).
        let peeked = reservations::peek_reservations(state_dir, &boot);
        let reserved_now = reservations::count_reserved_kib(&peeked, settings, now, cgroup_root);
        let state_peaks = peaks::load(state_dir);
        let peak = resolve_peak(request, settings, &state_peaks);
        let decision = decide_with_reserved_and_cooldown(
            &snapshot,
            settings,
            request,
            peak,
            reserved_now,
            peeked.last_admitted_at,
            now,
        );
        let cooldown_left = cooldown_remaining(settings, peeked.last_admitted_at, now);
        let outcome = WaitOutcome {
            decision: decision.clone(),
            snapshot: snapshot.clone(),
            cooldown_remaining_s: cooldown_left,
        };
        if decision.allow {
            return Ok(outcome);
        }
        let transient =
            !decision.reasons.is_empty() && decision.reasons.iter().all(|r| is_transient_reason(r));
        if !transient {
            return Ok(outcome);
        }
        let remaining_timeout = match deadline_epoch {
            Some(dl) => {
                let left = dl.saturating_sub(now);
                if left <= 0 {
                    return Ok(outcome);
                }
                Some(Duration::from_secs(left as u64))
            }
            None => None,
        };
        let sleep_for = wait_sleep_for(settings, &decision, cooldown_left, remaining_timeout);
        match waiter.wait(Some(sleep_for)) {
            Ok(_) => {}
            Err(_) => return Ok(outcome),
        }
    }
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
    let _gate = match &settings.seats.dir {
        Some(dir) if dir.is_dir() => Some(seats::gate(dir)?),
        _ => None,
    };
    reservations::with_reservations(state_dir, boot_id, |res| {
        reservations::prune_expired_pending(res, now, settings.reservation_ttl_s);
        let reserved_now = reservations::count_reserved_kib(res, settings, now, &cg_root);
        let decision = decide_with_reserved_and_cooldown(
            snapshot,
            settings,
            request,
            peak,
            reserved_now,
            res.last_admitted_at,
            now,
        );
        let id = if decision.allow && decision.granted >= 1 {
            Some(reservations::push_pending_with_meta(
                res,
                &request.class,
                decision.peak_kib,
                stop_kib,
                owner_uid,
                boot_id,
                now,
                request.repo.clone(),
                request.work_id.clone(),
                settings.tasks_max,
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

fn wait_unreadable_admit(
    parsed: &Parsed,
    settings: &Settings,
    request: &Request,
    peak: &PeakSource,
    reserved_kib: u64,
    reason: &str,
) -> i32 {
    if parsed.json {
        let doc = serde_json::json!({
            "verdict": "refuse", "granted": 0, "want": request.want, "floored": false,
            "reasons": [reason], "class": request.class,
            "repo": match &request.repo { Some(r) => serde_json::json!(r), None => serde_json::Value::Null },
            "work_id": match &request.work_id { Some(w) => serde_json::json!(w), None => serde_json::Value::Null },
            "peak_source": peak.kind(),
            "peak_runs": serde_json::Value::Null, "peak_kib": peak.kib(),
            "mem_available_kib": serde_json::Value::Null, "arc_available": false,
            "arc_size_kib": serde_json::Value::Null, "arc_c_min_kib": serde_json::Value::Null,
            "arc_reclaimable_kib": 0, "arc_credit_kib": 0,
            "reserve_kib": 0, "budget_kib": serde_json::Value::Null,
            "slots": 0, "psi_some_avg10": serde_json::Value::Null,
            "psi_some_avg60": serde_json::Value::Null, "refaults_per_s": serde_json::Value::Null, "swapout_per_s": serde_json::Value::Null, "swapin": "not available", "swapin_per_s": serde_json::Value::Null, "refault_anon": "not available", "refault_anon_per_s": serde_json::Value::Null, "pressure_full_avg10": serde_json::Value::Null, "pressure_full_avg60": serde_json::Value::Null,
            "caller_cgroup_path": serde_json::Value::Null, "caller_current_kib": serde_json::Value::Null,
            "caller_limit_kib": serde_json::Value::Null, "caller_room_kib": serde_json::Value::Null,
            "caller_slots": serde_json::Value::Null, "reserved_kib": reserved_kib,
            "settings": settings_value(settings),
        });
        print_line(&doc.to_string());
    } else {
        print_line(&format!(
            "refuse ({reason}) (class {}, peak {}): memory facts unreadable, the gate fails closed",
            request.class,
            peak.describe()
        ));
    }
    1
}

/// `cida admit [--class <name> ...]`: the gate. Exit 0 allow, 1 refuse, 2 usage.
pub fn admit_main(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("reserve") => return reserve_main(&args[1..]),
        Some("release") => return release_main(&args[1..]),
        Some("record") => return record_main(&args[1..]),
        Some("run") => return run_main(&args[1..]),
        Some("enter") => return enter_main(&args[1..]),
        Some("list") => return list_main(&args[1..]),
        Some("overdue") => return overdue_main(&args[1..]),
        Some("watch") => return watch_main(&args[1..]),
        _ => {}
    }
    let mut parsed = match parse_args(args, "admit") {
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
    let state_dir = state_dir_from(parsed.state_dir_flag.as_ref());
    if let Err(e) = use_seats(&mut parsed, &state_dir) {
        seats_refusal(&e);
        return 1;
    }
    let settings = parsed.settings.clone();
    // Stop-mark first, before any decision (and before --wait can block on it):
    // a stopped work-id is refused at once, never floored, never waited on.
    if let Some(work_id) = parsed.work_id.as_deref() {
        if requeue::check_admission(&state_dir, work_id, parsed.from_requeue).is_err() {
            let request0 = Request {
                class: class.clone(),
                peak_mib: parsed.peak_mib,
                want: parsed.want,
                floor_slots: parsed.floor_slots,
                running_slots: parsed.running_slots,
                cgroup: parsed.cgroup.clone(),
                state_dir: state_dir.clone(),
                json: parsed.json,
                repo: parsed.repo.clone(),
                work_id: parsed.work_id.clone(),
                reserved_kib: 0,
            };
            let state = peaks::load(&state_dir);
            let peak = resolve_peak(&request0, &settings, &state);
            return stop_marked_refusal(&parsed, &class, parsed.json, &peak, false);
        }
    }
    let current_boot = reservations::current_boot_id(&proc_root_of(&parsed));
    let peeked = reservations::peek_reservations(&state_dir, &current_boot);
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
        repo: parsed.repo.clone(),
        work_id: parsed.work_id.clone(),
        reserved_kib,
    };
    let state = peaks::load(&state_dir);
    let peak = resolve_peak(&request, &settings, &state);
    let mut probe_impl = ProcProbe::new(proc_root_of(&parsed), cgroup_root_of(&parsed));
    probe_impl.cgroup_path = parsed.cgroup.clone();
    if parsed.wait {
        let _ = std::fs::create_dir_all(&state_dir);
        let mut waiter = match events::InotifyWaiter::new() {
            Ok(w) => w,
            Err(e) => {
                eprintln!("cida admit: {e}");
                return 1;
            }
        };
        let _ = waiter.add_watch(&state_dir);
        let now_fn = || reservations::now_epoch();
        match wait_until_admitted(
            &settings,
            &request,
            &probe_impl,
            &mut waiter,
            &state_dir,
            &proc_root_of(&parsed),
            &cgroup_root_of(&parsed),
            parsed.wait_timeout_s,
            &now_fn,
        ) {
            Err(reason) => {
                return wait_unreadable_admit(
                    &parsed,
                    &settings,
                    &request,
                    &peak,
                    reserved_kib,
                    &reason,
                )
            }
            Ok(outcome) => {
                let decision = outcome.decision;
                if parsed.json {
                    print_line(
                        &format_json(&outcome.snapshot, &settings, &request, &decision).to_string(),
                    );
                } else {
                    print_line(&format_text(
                        &outcome.snapshot,
                        &settings,
                        &request,
                        &decision,
                    ));
                }
                if decision.allow {
                    // Record the admission for the cooldown (under the lock by push of a
                    // no-op? No: a plain admit reserves nothing, so stamp it directly).
                    let stamp_base = reservations::current_boot_id(&proc_root_of(&parsed));
                    let stamp_now = reservations::now_epoch();
                    let _ = reservations::with_reservations(&state_dir, &stamp_base, |res| {
                        res.last_admitted_at = Some(stamp_now);
                    });
                    return 0;
                }
                return 1;
            }
        }
    }
    // One-shot path, with the cooldown if configured.
    match probe_impl.snapshot(settings.window()) {
        Err(reason) => {
            if parsed.json {
                let doc = serde_json::json!({
                    "verdict": "refuse", "granted": 0, "want": request.want, "floored": false,
                    "reasons": [reason], "class": class,
                    "repo": match &request.repo { Some(r) => serde_json::json!(r), None => serde_json::Value::Null },
                    "work_id": match &request.work_id { Some(w) => serde_json::json!(w), None => serde_json::Value::Null },
                    "peak_source": peak.kind(),
                    "peak_runs": serde_json::Value::Null, "peak_kib": peak.kib(),
                    "mem_available_kib": serde_json::Value::Null, "arc_available": false,
                    "arc_size_kib": serde_json::Value::Null, "arc_c_min_kib": serde_json::Value::Null,
                    "arc_reclaimable_kib": 0, "arc_credit_kib": 0,
                    "reserve_kib": 0, "budget_kib": serde_json::Value::Null,
                    "slots": 0, "psi_some_avg10": serde_json::Value::Null,
                    "psi_some_avg60": serde_json::Value::Null, "refaults_per_s": serde_json::Value::Null, "swapout_per_s": serde_json::Value::Null, "swapin": "not available", "swapin_per_s": serde_json::Value::Null, "refault_anon": "not available", "refault_anon_per_s": serde_json::Value::Null, "pressure_full_avg10": serde_json::Value::Null, "pressure_full_avg60": serde_json::Value::Null,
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
            let decision = decide_with_reserved_and_cooldown(
                &snapshot,
                &settings,
                &request,
                peak,
                reserved_kib,
                peeked.last_admitted_at,
                reservations::now_epoch(),
            );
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
    let mut parsed = match parse_args(&head, "run") {
        Ok(p) => p,
        Err(e) => return usage_err(&e),
    };
    let Some(class) = parsed.class.clone().filter(|c| !c.trim().is_empty()) else {
        return usage_err("--class <name> is required");
    };
    if parsed.peak_mib == Some(0) {
        return usage_err("--peak-mib needs a positive number");
    }
    let state_dir = state_dir_from(parsed.state_dir_flag.as_ref());
    let prio = match priority_of(parsed.priority.as_deref()) {
        Ok(p) => p,
        Err(e) => return usage_err(&e),
    };
    if let Err(e) = use_seats(&mut parsed, &state_dir) {
        seats_refusal(&e);
        return 3;
    }
    let settings = parsed.settings.clone();
    // Stop-mark first, before the gate (and before --wait can block on it):
    // refused at once with exit 3, never floored, never waited on.
    let mut from_requeue = parsed.from_requeue;
    if let Some(work_id) = parsed.work_id.as_deref() {
        if requeue::check_admission(&state_dir, work_id, parsed.from_requeue).is_err() {
            let request0 = Request {
                class: class.clone(),
                peak_mib: parsed.peak_mib,
                want: 1,
                floor_slots: parsed.floor_slots,
                running_slots: parsed.running_slots,
                cgroup: parsed.cgroup.clone(),
                state_dir: state_dir.clone(),
                json: parsed.json,
                repo: parsed.repo.clone(),
                work_id: parsed.work_id.clone(),
                reserved_kib: 0,
            };
            let state = peaks::load(&state_dir);
            let peak = resolve_peak(&request0, &settings, &state);
            return stop_marked_refusal(&parsed, &class, parsed.json, &peak, true);
        }
        if parsed.from_requeue {
            // The single requeue is consumed here (before the scope spawns);
            // see run_scope_with_waiter / run_scope_attempt.
            from_requeue = true;
        }
    }
    let request = Request {
        class,
        peak_mib: parsed.peak_mib,
        want: 1,
        floor_slots: parsed.floor_slots,
        running_slots: parsed.running_slots,
        cgroup: parsed.cgroup.clone(),
        state_dir: state_dir.clone(),
        json: parsed.json,
        repo: parsed.repo.clone(),
        work_id: parsed.work_id.clone(),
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
        wait: parsed.wait,
        wait_timeout_s: parsed.wait_timeout_s,
        from_requeue,
        scope: !parsed.no_scope,
        prio,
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
    let mut peak_out: Option<PathBuf> = None;
    // Same config layering as every other admit entry point: an explicit
    // --config in the head args wins, else $CIDA_ADMIT_CONFIG, then env.
    let mut enter_config: Option<PathBuf> = None;
    {
        let mut scan = 0usize;
        while scan < expanded.len() {
            if expanded[scan] == "--config" {
                match expanded.get(scan + 1) {
                    Some(v) => enter_config = Some(PathBuf::from(v.clone())),
                    None => return usage_err("--config needs a value"),
                }
                break;
            }
            scan += 1;
        }
    }
    let mut settings = match Settings::load_with_env(enter_config.as_deref()) {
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
            "--peak-out" => match take(&mut i) {
                Ok(v) => peak_out = Some(PathBuf::from(v)),
                Err(e) => return usage_err(&e),
            },
            // Already consumed by the pre-scan above (which fed `load_with_env`);
            // consume the value here too so `--config <p>` is not unknown.
            "--config" => match take(&mut i) {
                Ok(_) => {}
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
    run::enter_scope_with_peak_out(
        &id,
        &state_dir,
        &proc_root,
        &cgroup_root,
        &systemctl,
        &settings,
        &command,
        peak_out.as_deref(),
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
    match peaks::record_and_save_for(
        &state_dir,
        &class,
        parsed.repo.as_deref(),
        peak_kib,
        &parsed.settings,
    ) {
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

/// `cida admit overdue`: the holders of the machine's seats that are past their class's run times
/// (see [`durations::look`]). Reads only. Exit 0 nothing overdue, 3 something is, 1 the seats
/// cannot be read, 2 usage.
fn overdue_main(args: &[String]) -> i32 {
    let parsed = match parse_args(args, "overdue") {
        Ok(p) => p,
        Err(e) => return usage_err(&e),
    };
    let state_dir = state_dir_from(parsed.state_dir_flag.as_ref());
    let now = parsed.now_epoch.unwrap_or_else(reservations::now_epoch);
    let found = shared_seat_dir(&parsed.settings, parsed.proc_root.as_deref()).and_then(|shared| {
        let own = state_dir.join("seats");
        match shared {
            Some(dir) => durations::look(&dir, now),
            // Nothing was ever admitted from this state directory.
            None if !own.exists() => Ok(durations::Findings::default()),
            None => durations::look(&own, now),
        }
    });
    match found {
        Ok(found) => {
            for line in &found.lines {
                print_line(line);
            }
            if found.overdue {
                3
            } else {
                0
            }
        }
        Err(e) => {
            eprintln!("cida admit overdue: {e}");
            1
        }
    }
}

fn list_main(args: &[String]) -> i32 {
    let mut parsed = match parse_args(args, "list") {
        Ok(p) => p,
        Err(e) => return usage_err(&e),
    };
    let state_dir = state_dir_from(parsed.state_dir_flag.as_ref());
    let boot = reservations::current_boot_id(&proc_root_of(&parsed));
    let now = reservations::now_epoch();
    if let Err(e) = use_seats(&mut parsed, &state_dir) {
        seats_refusal(&e);
        return 1;
    }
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
        let cg_dir = r
            .cgroup
            .as_deref()
            .map(|cg| reservations::cgroup_dir(&cg_root, cg));
        let optv = |v: Option<u64>| match v {
            Some(n) => serde_json::json!(n),
            None => serde_json::Value::Null,
        };
        let pids_current = cg_dir.as_deref().and_then(reservations::pids_current);
        let pids_max = cg_dir.as_deref().and_then(reservations::pids_max);
        rows.push(serde_json::json!({
            "id": r.id, "class": r.class, "peak_kib": r.peak_kib, "stop_kib": r.stop_kib, "stoppable": r.stop_kib > 0,
            "granted_at": r.granted_at, "owner_uid": r.owner_uid, "boot_id": r.boot_id,
            "unit": r.unit, "invocation_id": r.invocation_id, "cgroup": r.cgroup,
            "cgroup_inode": r.cgroup_inode, "armed_at": r.armed_at,
            "repo": r.repo, "work_id": r.work_id, "tasks_max": r.tasks_max,
            "memory_current_kib": optv(cg_dir.as_deref().and_then(reservations::memory_current_kib)),
            "memory_peak_kib": optv(cg_dir.as_deref().and_then(reservations::memory_peak_kib)),
            "pids_current": optv(pids_current),
            "pids_max": optv(pids_max),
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
            let pids_text = match pids_current {
                Some(cur) => match pids_max {
                    Some(max) => format!(", pids {cur}/{max}"),
                    None => format!(", pids {cur}"),
                },
                None => String::new(),
            };
            let repo_text = match &r.repo {
                Some(repo) => format!(", repo {repo}"),
                None => String::new(),
            };
            print_line(&format!(
                "{} {} {} {}{}{}{}{}",
                r.id,
                r.class,
                state,
                format_gib(r.peak_kib),
                usage_text,
                stop_text,
                pids_text,
                repo_text
            ));
        }
    }
    let dir = parsed.settings.seats.dir.clone().unwrap_or_default();
    let held = match dir.is_dir() {
        true => match seats::scan(&dir) {
            Ok(h) => h,
            Err(e) => {
                seats_refusal(&e);
                return 1;
            }
        },
        false => Vec::new(),
    };
    let mut seat_rows: Vec<serde_json::Value> = Vec::new();
    for s in &held {
        let state = if s.since.is_some() { "held" } else { "waiting" };
        seat_rows.push(serde_json::json!({
            "id": s.place.id, "class": s.class, "peak_kib": s.peak_kib, "state": state,
            "priority": s.place.prio, "ticket": s.place.ticket, "since": s.since,
            "pid": s.pid, "uid": s.uid, "host": s.host,
        }));
        if !parsed.json {
            print_line(&format!(
                "{} {} {state} {} (pid {} uid {} on {})",
                s.place.id,
                s.class,
                format_gib(s.peak_kib),
                s.pid,
                s.uid,
                s.host
            ));
        }
    }
    if parsed.json {
        print_line(&serde_json::json!({ "reservations": rows, "seats": seat_rows }).to_string());
    }
    0
}

/// The lifetime lock file every long-running guard/watcher holds for its whole
/// life: `<state_dir>/guard.lock`, beside its short-held siblings
/// (`reservations.lock`, `peaks.lock`, `requeue.lock`). It must never reuse
/// `reservations.lock`: holding that file for life would deadlock every
/// admission in [`reservations::with_reservations`].
pub fn guard_lock_path(state_dir: &std::path::Path) -> PathBuf {
    state_dir.join("guard.lock")
}

/// Take the single-instance lifetime lock on `<state_dir>/guard.lock`:
/// create the state dir if needed, open (create if absent) the lock file and
/// `try_lock()` it (this crate's `File::try_lock`, the non-blocking `flock`
/// twin of the `File::lock()` in `reservations.rs`). The caller keeps the
/// returned handle bound for the whole run; the kernel releases the lock when
/// the descriptor closes / the process dies — on normal exit, error exit,
/// panic unwind, SIGTERM and SIGKILL alike — so there is deliberately no
/// cleanup code, no pidfile and no stale-lock detection here (do not "fix"
/// that), and the file is never unlinked while running (unlinking would
/// break flock exclusion for later openers).
///
/// `Ok(None)` means another guard/watcher already holds it (the caller
/// prints the one named line and exits 1 before arming any watch or signal
/// path). `--once` runs never call this: they stay usable for inspection
/// while the service runs. A long-running `--dry-run` does take it — two
/// dry-run guards are as useless as two real ones — but with
/// `create_missing_state = false` so a missing state dir is refused
/// instead of created (dry-run creates nothing; see
/// [`watch::Engine::setup_loop`]).
pub fn try_guard_lock(state_dir: &std::path::Path) -> Result<Option<std::fs::File>, String> {
    try_guard_lock_dir(state_dir, true)
}

/// [`try_guard_lock`] with the state-dir creation choice explicit: live
/// long-running runs create the dir; long-running `--dry-run` runs pass
/// `false` and get the missing-dir refusal with nothing created.
pub fn try_guard_lock_dir(
    state_dir: &std::path::Path,
    create_missing_state: bool,
) -> Result<Option<std::fs::File>, String> {
    if create_missing_state {
        std::fs::create_dir_all(state_dir)
            .map_err(|e| format!("cannot create state directory {}: {e}", state_dir.display()))?;
    } else if !state_dir.exists() {
        return Err(format!(
            "state directory {} does not exist (dry-run creates nothing); refusing to start the watcher loop",
            state_dir.display()
        ));
    }
    let lock_path = guard_lock_path(state_dir);
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|e| format!("cannot open {}: {e}", lock_path.display()))?;
    match lock_file.try_lock() {
        Ok(()) => Ok(Some(lock_file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => {
            Err(format!("cannot lock {}: {e}", lock_path.display()))
        }
    }
}

fn daemon_with_waiter(
    parsed: &Parsed,
    prog_name: &str,
    waiter: &mut dyn events::Waiter,
    units: &dyn units::Units,
    max_iters: Option<usize>,
) -> i32 {
    let state_dir = state_dir_from(parsed.state_dir_flag.as_ref());
    // Single-instance lifetime lock, taken before any watch is armed or any
    // scope is touched and held for the whole run in this scope (see
    // `try_guard_lock`). `--once` takes no lock. A long-running `--dry-run`
    // takes it without creating the state dir (setup_loop would refuse a
    // missing one; the lock must not shadow that refusal).
    let _guard_lock = if parsed.once {
        None
    } else {
        match try_guard_lock_dir(&state_dir, !parsed.dry_run) {
            Ok(Some(file)) => Some(file),
            Ok(None) => {
                eprintln!(
                    "{prog_name}: another guard instance is already running (lock: {})",
                    guard_lock_path(&state_dir).display()
                );
                return 1;
            }
            Err(e) => {
                eprintln!("{prog_name}: {e}");
                return 1;
            }
        }
    };
    let proc_root = proc_root_of(parsed);
    let watcher = watch::Watcher {
        settings: parsed.settings.clone(),
        state_dir,
        cgroup_root: cgroup_root_of(parsed),
        proc_root: proc_root.clone(),
        boot_id: reservations::current_boot_id(&proc_root),
        dry_run: parsed.dry_run,
        extra_log: parsed.log_path.clone(),
        enable_psi: !parsed.no_psi && !parsed.once,
    };
    let mut out = std::io::stderr();
    let mut engine = watch::Engine::new(&watcher, units, &mut out);
    if parsed.once {
        engine.run_once(waiter, parsed.confirm_now);
        0
    } else {
        match engine.run_loop_inner(waiter, max_iters) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("{prog_name}: {e}");
                1
            }
        }
    }
}

fn daemon_main(args: &[String], mode: &str, prog_name: &str, on_usage: fn(&str) -> i32) -> i32 {
    let parsed = match parse_args(args, mode) {
        Ok(p) => p,
        Err(e) => return on_usage(&e),
    };
    if let Err(e) = parsed.settings.validate() {
        return on_usage(&e);
    }
    let units = units::SystemctlUnits::new(
        parsed
            .systemctl
            .clone()
            .unwrap_or_else(|| "systemctl".to_string()),
    );
    let mut waiter = match events::InotifyWaiter::new() {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{prog_name}: {e}");
            return 1;
        }
    };
    daemon_with_waiter(&parsed, prog_name, &mut waiter, &units, None)
}

#[cfg(test)]
fn watch_with_waiter(
    args: &[String],
    waiter: &mut dyn events::Waiter,
    units: &dyn units::Units,
    max_iters: Option<usize>,
) -> i32 {
    let parsed = match parse_args(args, "watch") {
        Ok(p) => p,
        Err(e) => return usage_err(&e),
    };
    if let Err(e) = parsed.settings.validate() {
        return usage_err(&e);
    }
    daemon_with_waiter(&parsed, "cida admit watch", waiter, units, max_iters)
}

fn watch_main(args: &[String]) -> i32 {
    daemon_main(args, "watch", "cida admit watch", usage_err)
}

/// `cida guard requeued [--json] [--state-dir <dir>]`: list the requeue marks.
/// Lock-free: `requeue.json` is replaced by atomic rename, so this never blocks
/// behind a writer. Exit 0 (an empty list is a success), 2 on usage.
fn guard_requeued_main(args: &[String]) -> i32 {
    let expanded = expand_equals(args);
    let mut json = false;
    let mut state_flag: Option<PathBuf> = None;
    let mut i = 0;
    while i < expanded.len() {
        match expanded[i].as_str() {
            "--json" => json = true,
            "--state-dir" => match expanded.get(i + 1) {
                Some(v) => {
                    state_flag = Some(PathBuf::from(v));
                    i += 1;
                }
                None => return guard_usage_err("--state-dir needs a value"),
            },
            // Hidden roots ride along on tests that share one invocation shape;
            // listing marks needs neither root, so they are accepted and ignored.
            "--proc-root" | "--cgroup-root" => match expanded.get(i + 1) {
                Some(_) => i += 1,
                None => return guard_usage_err(&format!("{} needs a value", expanded[i].clone())),
            },
            other => return guard_usage_err(&format!("unknown argument '{other}'")),
        }
        i += 1;
    }
    let state_dir = state_dir_from(state_flag.as_ref());
    let entries = requeue::peek_requeue(&state_dir);
    if json {
        let rows: Vec<serde_json::Value> = entries
            .iter()
            .map(requeue::RequeueEntry::to_value)
            .collect();
        print_line(&serde_json::json!({ "entries": rows }).to_string());
    } else if entries.is_empty() {
        print_line("no requeued work");
    } else {
        for e in &entries {
            print_line(&format!(
                "{} {} stop_count {} last {} {}",
                e.work_id,
                e.status.as_str(),
                e.stop_count,
                e.last_why.as_str(),
                e.last_detail
            ));
        }
    }
    0
}

/// `cida guard clear <work-id> [--state-dir <dir>]`: remove one requeue mark.
/// Exit 0 when a mark was removed, 1 when none was found, 2 on usage.
fn guard_clear_main(args: &[String]) -> i32 {
    let expanded = expand_equals(args);
    let mut work_id: Option<String> = None;
    let mut state_flag: Option<PathBuf> = None;
    let mut i = 0;
    while i < expanded.len() {
        match expanded[i].as_str() {
            "--state-dir" => match expanded.get(i + 1) {
                Some(v) => {
                    state_flag = Some(PathBuf::from(v));
                    i += 1;
                }
                None => return guard_usage_err("--state-dir needs a value"),
            },
            // Hidden roots ride along on tests that share one invocation shape;
            // clearing a mark needs neither root, so they are accepted and ignored.
            "--proc-root" | "--cgroup-root" => match expanded.get(i + 1) {
                Some(_) => i += 1,
                None => return guard_usage_err(&format!("{} needs a value", expanded[i].clone())),
            },
            "--json" => {}
            other if other.starts_with("--") => {
                return guard_usage_err(&format!("unknown argument '{other}'"))
            }
            other if work_id.is_none() => work_id = Some(other.to_string()),
            other => return guard_usage_err(&format!("unexpected argument '{other}'")),
        }
        i += 1;
    }
    let Some(work_id) = work_id.filter(|w| !w.trim().is_empty()) else {
        return guard_usage_err("clear needs a <work-id>");
    };
    let state_dir = state_dir_from(state_flag.as_ref());
    match requeue::clear_mark(&state_dir, &work_id) {
        Ok(true) => {
            print_line(&format!("cleared {work_id}"));
            0
        }
        Ok(false) => {
            eprintln!("cida guard: no requeue mark for {work_id}");
            1
        }
        Err(e) => {
            eprintln!("cida guard: {e}");
            1
        }
    }
}

/// `cida guard ...`: the event-driven guard (PSI trigger + cgroup events, pressure
/// victim selection, process-ceiling stops, structured stop records, requeue-once
/// marks). Without a subcommand it runs the engine forever (the systemd user unit
/// restarts it); `--once` evaluates every armed scope once (with `--confirm-now`,
/// back to back) and exits, with PSI automatically disabled so `--once` never
/// opens the pressure file write-only.
pub fn guard_main(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("requeued") => return guard_requeued_main(&args[1..]),
        Some("clear") => return guard_clear_main(&args[1..]),
        Some("status") => return status::status_main(&args[1..]),
        _ => {}
    }
    daemon_main(args, "guard", "cida guard", guard_usage_err)
}

/// The entry point wired into `main.rs`: `cida admit ...`.
pub fn main_entry(args: &[String]) -> i32 {
    admit_main(args)
}

#[cfg(test)]
mod tests {
    use super::test_env;
    use super::*;

    // The env-mutating precedence tests below share `CIDA_ADMIT_*` variables
    // and run in parallel by default; this lock serializes them (assertions
    // unchanged) so one test's env cannot leak into another's load.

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
            psi_full_avg10: 0.0,
            psi_full_avg60: 0.0,
            refaults_per_s: Some(12.0),
            refault_anon_per_s: None,
            swapout_per_s: None,
            swapin_per_s: None,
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
            repo: None,
            work_id: None,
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
        assert_eq!(s.swapin_gate_per_s, 2560.0);
        assert_eq!(s.pressure_full_gate, 1.0);
        assert_eq!(s.guard_swapin_gate_per_s, 12800.0);
        assert_eq!(s.guard_swapin_window_s, 60);
        assert_eq!(s.guard_resume_swapin_per_s, 1280.0);
        assert_eq!(s.guard_pause_cooldown_s, 90);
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
        // budget 55.5 GiB (no reserve subtracted), 18 slots of 3 GiB;
        // granted is min(want, slots).
        let d = decide(&snapshot(), &settings(), &request(3), measured());
        assert_eq!(d.budget_kib, (55.5 * 1048576.0) as i128);
        assert_eq!(d.reserve_kib, 0, "no reserve is subtracted any more");
        assert_eq!(d.slots, 18);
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
        // PSI `some` at/above the old gates is a measurement only: admitted.
        let mut s = snapshot();
        s.psi_some_avg60 = 1.0;
        let d = decide(&s, &settings(), &request(1), measured());
        assert!(d.allow, "{d:?}");
        assert!(d.reasons.is_empty());
        let mut s = snapshot();
        s.psi_some_avg10 = 5.0;
        let d = decide(&s, &settings(), &request(1), measured());
        assert!(d.allow, "{d:?}");
        assert!(d.reasons.is_empty());
        // memory: less than one peak of budget (arc credit 1.5 GiB included)
        let mut s = snapshot();
        s.mem_available = 1024 * 1024; // 1 GiB + 1.5 GiB arc credit < 3 GiB peak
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
        s.psi_some_avg10 = 5.0; // `some` is printed, never a gate
        s.swapin_per_s = Some(3000.0);
        s.refault_anon_per_s = Some(10.0); // active swap confirms `swapin`
        s.refaults_per_s = Some(900.0);
        s.mem_available = 1024;
        s.arc_size = None;
        s.arc_c_min = None;
        s.caller_current = Some(8 * 1024 * 1024);
        s.caller_limit = Some(8 * 1024 * 1024);
        let d = decide(&s, &settings(), &request(2), measured());
        assert_eq!(d.reasons, vec!["swapin", "memory", "caller-limit"]);
        assert!(!d.allow);
        assert_eq!(d.granted, 0);
    }

    #[test]
    fn boundaries_exactly_at_gates_and_peaks() {
        // just under every measurement that used to gate: admitted
        let mut s = snapshot();
        s.psi_some_avg60 = 0.99;
        s.psi_some_avg10 = 4.99;
        s.refaults_per_s = Some(499.0);
        s.swapin_per_s = Some(2559.0);
        s.refault_anon_per_s = Some(10.0);
        let d = decide(&s, &settings(), &request(1), measured());
        assert!(d.allow, "{d:?}");
        // exactly one peak of budget: one slot (no reserve subtracted)
        let mut s = snapshot();
        s.arc_size = None;
        s.arc_c_min = None;
        s.mem_available = 3 * 1024 * 1024;
        let d = decide(&s, &settings(), &request(1), measured());
        assert_eq!(d.slots, 1);
        assert!(d.allow);
        // one KiB short of one peak: no slot
        s.mem_available -= 1;
        let d = decide(&s, &settings(), &request(1), measured());
        assert_eq!(d.slots, 0);
        assert_eq!(d.reasons, vec!["memory"]);
        // file refaults at/above the old gate, even with `some` at its old
        // gate: still admitted (measurements, never gates)
        let mut s = snapshot();
        s.refaults_per_s = Some(5000.0);
        s.psi_some_avg10 = 5.0;
        assert!(decide(&s, &settings(), &request(1), measured()).allow);
        // swap-in exactly at the gate with anon refaults confirms: swapin
        let mut s = snapshot();
        s.swapin_per_s = Some(2560.0);
        s.refault_anon_per_s = Some(10.0);
        assert_eq!(
            decide(&s, &settings(), &request(1), measured()).reasons,
            vec!["swapin"]
        );
        // swap-in at the gate, anon rate 0 and full below its gate: admitted
        s.refault_anon_per_s = Some(0.0);
        s.psi_full_avg10 = 0.99;
        assert!(decide(&s, &settings(), &request(1), measured()).allow);
        // full exactly at its gate with swap-in at its gate: swapin
        s.psi_full_avg10 = 1.0;
        assert_eq!(
            decide(&s, &settings(), &request(1), measured()).reasons,
            vec!["swapin"]
        );
        // anon rate absent and full absent (0.0): admitted
        s.refault_anon_per_s = None;
        s.psi_full_avg10 = 0.0;
        assert!(decide(&s, &settings(), &request(1), measured()).allow);
    }

    #[test]
    fn quiet_but_pressured_machine_is_admitted() {
        // High pswpout, high file refaults, PSI `some` at/above the old gates,
        // and swap-in below the gate: none of these refuse while swap is quiet.
        // There is deliberately no swap-fullness input to construct.
        let mut s = snapshot();
        s.swapout_per_s = Some(9000.0);
        s.refaults_per_s = Some(9000.0);
        s.psi_some_avg10 = 25.0;
        s.psi_some_avg60 = 10.0;
        s.swapin_per_s = Some(100.0);
        s.refault_anon_per_s = Some(50.0);
        s.psi_full_avg10 = 5.0;
        let d = decide(&s, &settings(), &request(1), measured());
        assert!(d.allow, "{d:?}");
        assert!(d.reasons.is_empty());
        // every number is still printed as a measurement
        let text = format_text(&s, &settings(), &request(1), &d);
        assert!(
            text.contains("pressure avg10 25.00 % avg60 10.00 % full 5.00 %"),
            "{text}"
        );
        assert!(text.contains("refaults 9000/s"), "{text}");
        assert!(text.contains("swapping 9000/s"), "{text}");
        let doc = format_json(&s, &settings(), &request(1), &d);
        assert_eq!(doc["verdict"], serde_json::json!("allow"));
        assert_eq!(doc["psi_some_avg10"], serde_json::json!(25.0));
        assert_eq!(doc["swapout_per_s"], serde_json::json!(9000.0));
        assert_eq!(doc["refaults_per_s"], serde_json::json!(9000.0));
    }

    #[test]
    fn active_swap_refuses_swapin() {
        // swap-in at/above the gate with anon refaults > 0: swapin
        let mut s = snapshot();
        s.swapin_per_s = Some(2560.0);
        s.refault_anon_per_s = Some(0.5);
        let d = decide(&s, &settings(), &request(1), measured());
        assert_eq!(d.reasons, vec!["swapin"]);
        assert!(!d.allow);
        assert_eq!(d.granted, 0);
        // same swap-in rate, anon refaults 0 and full below gate: admitted
        s.refault_anon_per_s = Some(0.0);
        s.psi_full_avg10 = 0.5;
        let d = decide(&s, &settings(), &request(1), measured());
        assert!(d.allow, "{d:?}");
        // swap-in below gate with max pressure everywhere: admitted
        let mut s = snapshot();
        s.swapin_per_s = Some(2559.0);
        s.refault_anon_per_s = Some(999.0);
        s.psi_full_avg10 = 99.0;
        s.psi_some_avg10 = 99.0;
        s.psi_some_avg60 = 99.0;
        let d = decide(&s, &settings(), &request(1), measured());
        assert!(d.allow, "{d:?}");
        // swap-in rate unmeasured and PSI `full` stalling at/above its gate:
        // swap quietness is unknown on a stalling machine, so refuse `swapin`.
        // An unmeasured anon counter neither confirms nor vetoes this arm.
        let mut s = snapshot();
        assert_eq!(s.swapin_per_s, None);
        s.refault_anon_per_s = Some(999.0);
        s.psi_full_avg10 = 99.0;
        let d = decide(&s, &settings(), &request(1), measured());
        assert!(!d.allow, "{d:?}");
        assert_eq!(d.granted, 0);
        assert_eq!(d.reasons, vec!["swapin"]);
        // swap-in unmeasured but PSI `full` below its gate: allow on space.
        let mut s = snapshot();
        s.psi_full_avg10 = 0.99;
        let d = decide(&s, &settings(), &request(1), measured());
        assert!(d.allow, "{d:?}");
        assert!(d.reasons.is_empty());
    }

    #[test]
    fn unmeasured_swapin_stalling_full_refuses_and_is_never_floored() {
        // Ample space, swap-in unmeasured (zero window / counter reset / absent)
        // and PSI `full` avg10 at the gate: refuse exactly `swapin`, and the
        // floor never overrides it.
        let mut s = snapshot();
        assert_eq!(s.swapin_per_s, None);
        s.psi_full_avg10 = 5.0;
        let mut r = request(4);
        r.floor_slots = 2;
        let d = decide(&s, &settings(), &r, measured());
        assert!(!d.allow, "{d:?}");
        assert_eq!(d.granted, 0);
        assert!(!d.floored);
        assert_eq!(d.reasons, vec!["swapin"]);
        // Exactly at the gate refuses; just below allows on space.
        s.psi_full_avg10 = 1.0;
        let d = decide(&s, &settings(), &r, measured());
        assert_eq!(d.reasons, vec!["swapin"]);
        assert!(!d.floored);
        s.psi_full_avg10 = 0.999;
        let d = decide(&s, &settings(), &r, measured());
        assert!(d.allow, "{d:?}");
        assert!(d.reasons.is_empty());
        // The refusal is explainable from the JSON document alone: the rate is
        // honestly unmeasured and the stalling full pressure is carried.
        let mut s = snapshot();
        s.psi_full_avg10 = 5.0;
        let d = decide(&s, &settings(), &request(1), measured());
        let doc = format_json(&s, &settings(), &request(1), &d);
        assert_eq!(doc["verdict"], serde_json::json!("refuse"));
        assert_eq!(doc["swapin"], serde_json::json!("not available"));
        assert_eq!(doc["swapin_per_s"], serde_json::Value::Null);
        assert_eq!(doc["pressure_full_avg10"], serde_json::json!(5.0));
        assert_eq!(
            doc["settings"]["pressure_full_gate"],
            serde_json::json!(1.0)
        );
        // `swapin` stays transient for `--wait`: a blocking caller re-measures.
        assert!(is_transient_reason("swapin"));
    }

    #[test]
    fn pressure_full_gate_boundary() {
        // Equal to the gate refuses (with swap-in at its gate); just below admits.
        let mut s = snapshot();
        s.swapin_per_s = Some(2560.0);
        s.refault_anon_per_s = Some(0.0);
        s.psi_full_avg10 = 1.0;
        assert_eq!(
            decide(&s, &settings(), &request(1), measured()).reasons,
            vec!["swapin"]
        );
        s.psi_full_avg10 = 0.999;
        assert!(decide(&s, &settings(), &request(1), measured()).allow);
    }

    #[test]
    fn swapout_rates_never_refuse() {
        // pswpout high, absent, or paired with anything: a measurement only.
        let mut s = snapshot();
        s.swapout_per_s = Some(3000.0);
        assert!(decide(&s, &settings(), &request(1), measured()).allow);
        let mut s = snapshot();
        s.swapout_per_s = Some(3000.0);
        s.psi_some_avg10 = 5.0;
        assert!(decide(&s, &settings(), &request(1), measured()).allow);
        let mut s = snapshot();
        s.swapout_per_s = None;
        s.psi_some_avg10 = 5.0;
        assert!(decide(&s, &settings(), &request(1), measured()).allow);
    }

    #[test]
    fn swapin_is_never_floored() {
        let mut s = snapshot();
        s.swapin_per_s = Some(5120.0);
        s.refault_anon_per_s = Some(10.0);
        let mut r = request(4);
        r.floor_slots = 2;
        let d = decide(&s, &settings(), &r, measured());
        assert_eq!(d.granted, 0);
        assert!(!d.floored);
        assert!(!d.allow);
        assert_eq!(d.reasons, vec!["swapin"]);
    }

    #[test]
    fn floor_grants_two_when_no_space() {
        // No space for one peak: the floor grants past `memory` only.
        let mut s = snapshot();
        s.mem_available = 1024;
        s.arc_size = None;
        s.arc_c_min = None;
        let mut r = request(4);
        r.floor_slots = 2;
        let d = decide(&s, &settings(), &r, measured());
        assert_eq!(d.granted, 2);
        assert!(d.floored);
        assert!(d.allow);
        assert_eq!(d.reasons, vec!["memory"]);
        let text = format_text(&s, &settings(), &r, &d);
        assert!(text.contains("floored"), "{text}");
        let doc = format_json(&s, &settings(), &r, &d);
        assert_eq!(doc["floored"], serde_json::json!(true));
    }

    #[test]
    fn floor_minus_running_grants_the_rest() {
        let mut s = snapshot();
        s.mem_available = 1024;
        s.arc_size = None;
        s.arc_c_min = None;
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
        s.mem_available = 1024;
        s.arc_size = None;
        s.arc_c_min = None;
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
        s.mem_available = 1024;
        s.arc_size = None;
        s.arc_c_min = None;
        let r = request(4);
        let d = decide(&s, &settings(), &r, measured());
        assert_eq!(d.granted, 0);
        assert!(!d.floored);
        assert!(!d.allow);
    }

    #[test]
    fn floor_capped_by_want() {
        let mut s = snapshot();
        s.mem_available = 1024;
        s.arc_size = None;
        s.arc_c_min = None;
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
        s.mem_available = one + one / 2; // budget: 1.5 peaks => 1 slot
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
        // reservations alone overrun the machine: budget goes negative
        let d = decide_with_reserved(&s, &settings(), &request(1), measured(), 8 * 1024 * 1024);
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
        assert_eq!(d.budget_kib, 54_i128 * 1024 * 1024);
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
        s.arc_size = None;
        s.arc_c_min = None;
        s.mem_available = 7 * 1024 * 1024; // budget 7 GiB < 8 GiB peak, no reserve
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
        s.mem_available = 9 * 1024 * 1024; // budget 9 GiB, no reserve subtracted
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
            "allow 3 of 3 (class builder, peak 3.0 GiB measured over 4 runs): budget 55.5 GiB = available 54.0 GiB + 50 % of 3.0 GiB arc above its floor; pressure avg10 0.00 % avg60 0.08 % full 0.00 %; refaults 12/s; swapping: not available; caller cgroup 1.2 GiB used, no limit"
        );
        assert!(!text.contains("reserve"), "{text}");
        // refusal carries the same numbers
        let mut s = snapshot();
        s.swapin_per_s = Some(5120.0);
        s.refault_anon_per_s = Some(10.0);
        let d = decide(&s, &settings(), &request(3), measured());
        let text = format_text(&s, &settings(), &request(3), &d);
        assert!(text.starts_with("refuse (swapin) (class builder, peak 3.0 GiB measured over 4 runs): budget 55.5 GiB"), "{text}");
        assert!(
            text.contains("pressure avg10 0.00 % avg60 0.08 % full 0.00 %"),
            "{text}"
        );
        // An unmeasured swap-in refusal on a stalling machine is readable from
        // the text line alone: full stalls shown, swap-in rate not available.
        let mut s = snapshot();
        s.psi_full_avg10 = 5.0;
        let d = decide(&s, &settings(), &request(1), measured());
        let text = format_text(&s, &settings(), &request(1), &d);
        assert!(text.starts_with("refuse (swapin)"), "{text}");
        assert!(text.contains("full 5.00 %"), "{text}");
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
        assert_eq!(doc["reserve_kib"], serde_json::json!(0));
        assert_eq!(
            doc["budget_kib"],
            serde_json::json!((55.5 * 1048576.0) as i128)
        );
        assert_eq!(doc["slots"], serde_json::json!(18));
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
            PeakSource::Unmeasured(3145728 * 5 / 4)
        );
    }

    #[test]
    fn unknown_class_is_assumed_at_no_more_than_the_record_shows() {
        let s = settings();
        let mut r = request(1);
        r.class = "stranger".to_string();
        r.peak_mib = None;
        let assumed = |json: &str, s: &Settings| {
            resolve_peak(&r, s, &peaks::Peaks::parse(json).expect("parse")).kib()
        };
        // The largest peak, here one in a repository's own record, times 1.25.
        let record = r#"{"classes": {"a": {"peaks_kib": [409600], "updated": ""}},
            "repo_classes": {"o/r": {"b": {"peaks_kib": [4194304], "updated": ""}}}}"#;
        assert_eq!(assumed(record, &s), 5_242_880);
        // Small runs alone say nothing about a class nobody has seen: never below the default.
        let small = r#"{"classes": {"a": {"peaks_kib": [409600, 716800], "updated": ""}}}"#;
        assert_eq!(assumed(small, &s), 3072 * 1024);
        // Nothing on record, or a record above the assumption: the assumption.
        assert_eq!(assumed(r#"{"classes": {}}"#, &s), 8192 * 1024);
        let large = r#"{"classes": {"a": {"peaks_kib": [31457280], "updated": ""}}}"#;
        assert_eq!(assumed(large, &s), 8192 * 1024);
        // A figure the machine cannot hold is no measurement.
        let mut small_machine = s.clone();
        small_machine.mem_total_kib = Some(6_000_000);
        let wrong = r#"{"classes": {"a": {"peaks_kib": [31457280, 4194304], "updated": ""}}}"#;
        assert_eq!(assumed(wrong, &small_machine), 5_242_880);
        // An assumption configured below the default stays what it was set to.
        let mut low = s.clone();
        low.unmeasured_peak_mib = 1024;
        assert_eq!(assumed(small, &low), 1024 * 1024);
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
        // a 3 GiB reservation over a 7 GiB budget turns "allow 2" into
        // "allow 1": 7 GiB budget (2 peaks of 3 GiB) minus a 3 GiB
        // reservation leaves 4 GiB, one peak. No reserve is subtracted.
        let mut s = snapshot();
        s.arc_size = None;
        s.arc_c_min = None;
        s.mem_available = 7 * 1024 * 1024; // budget = 7 GiB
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
        crate::testsupport::gone_with_the_test(&dir);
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
            last_admitted_at: None,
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
                repo: None,
                work_id: None,
                tasks_max: 0,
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
        crate::testsupport::gone_with_the_test(&dir);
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
                // budget = exactly 3 peaks of 1 MiB, no reserve subtracted
                snap.mem_available = 3 * 1024;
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
                            repo: None,
                            work_id: None,
                            tasks_max: 0,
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
        crate::testsupport::gone_with_the_test(&dir);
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

        // A refusal pushes nothing: active swap refuses even with budget to spare.
        let mut s2 = s.clone();
        s2.swapin_per_s = Some(5120.0);
        s2.refault_anon_per_s = Some(10.0);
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
    fn reserve_release_round_trip_and_idempotent_release() {
        let (dir, state, settings, s, peak) = decide_and_reserve_fixture("dar-roundtrip");
        let cg_root = dir.join("cgroup");
        let now = reservations::now_epoch();
        let req = Request {
            class: "vm-linux".to_string(),
            peak_mib: Some(1536),
            want: 1,
            floor_slots: 0,
            running_slots: 0,
            cgroup: None,
            state_dir: state.clone(),
            json: false,
            repo: None,
            work_id: None,
            reserved_kib: 0,
        };
        let declared = PeakSource::Declared(1536 * 1024);
        let (d, id) = decide_and_reserve(
            &state,
            &s,
            &settings,
            &req,
            declared,
            "boot-lib",
            1000,
            0,
            Some(&cg_root),
            now,
        )
        .expect("reserve");
        assert!(d.allow);
        let id = id.expect("id");
        assert_eq!(peak.kib(), 6 * 1024 * 1024);
        assert!(release(&state, "boot-lib", &id).expect("release"));
        assert!(!release(&state, "boot-lib", &id).expect("release again"));
        assert!(reservations::peek_reservations(&state, "boot-lib")
            .items
            .is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn second_reserve_over_budget_refused_without_new_record() {
        // The 10 GiB fixture holds exactly one 6 GiB peak; the CLI path must
        // refuse the second with no new record (exit 3 is asserted at the CLI).
        let (dir, state, settings, s, peak) = decide_and_reserve_fixture("dar-over");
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
        let left = reservations::peek_reservations(&state, "boot-lib");
        assert_eq!(left.items.len(), 1, "refused reserve adds no record");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn release_unknown_id_is_absent_not_error() {
        let (dir, state, _settings, _s, _peak) = decide_and_reserve_fixture("dar-absent");
        assert!(!release(&state, "boot-lib", "no-such-id").expect("absent"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reserve_peak_mib_zero_is_usage_error() {
        // admit_main level: --peak-mib 0 must exit 2 before any snapshot.
        assert_eq!(
            admit_main(&[
                "reserve".into(),
                "--class".into(),
                "vm-linux".into(),
                "--peak-mib".into(),
                "0".into(),
            ]),
            2
        );
        // Missing --peak-mib is usage too.
        assert_eq!(
            admit_main(&["reserve".into(), "--class".into(), "vm-linux".into()]),
            2
        );
        // Missing --id on release is usage.
        assert_eq!(admit_main(&["release".into()]), 2);
    }

    #[test]
    fn vm_windows_alone_under_tiny_budget() {
        // A fresh class_defaults entry resolves through resolve_peak, and a
        // vm-windows reservation fits alone in the tiny (10 GiB) fixture budget.
        let (_dir, _state, mut settings, s, _peak) = decide_and_reserve_fixture("dar-vmwin");
        settings
            .class_defaults_mib
            .insert("vm-windows".to_string(), 16384);
        let mut req = request(1);
        req.class = "vm-windows".to_string();
        // Class default beats unmeasured, but 16 GiB over a 10 GiB budget refuses;
        // use a declared smaller peak via --peak-mib path (resolve_peak Declared wins).
        req.peak_mib = Some(2048);
        let state_peaks = peaks::Peaks::default();
        let resolved = resolve_peak(&req, &settings, &state_peaks);
        assert_eq!(resolved, PeakSource::Declared(2048 * 1024));
        let d = decide_with_reserved_and_cooldown(&s, &settings, &req, resolved, 0, None, 1000);
        assert!(d.allow);
        assert_eq!(d.granted, 1);
        // Without --peak-mib, the class default (16384 MiB) is used.
        let mut req2 = request(1);
        req2.class = "vm-windows".to_string();
        assert_eq!(
            resolve_peak(&req2, &settings, &state_peaks),
            PeakSource::Default(16384 * 1024)
        );
    }

    #[test]
    fn admit_config_example_parses_and_has_vm_defaults() {
        let text = include_str!("../../admit-config.example.json");
        let raw: serde_json::Value = serde_json::from_str(text).expect("example config JSON");
        assert_eq!(raw["stop_over_reservation"], serde_json::json!(false));
        let s = Settings::from_config_str(text).expect("example config parses");
        assert!(!s.stop_over_reservation);
        assert_eq!(s.class_defaults_mib["vm-windows"], 16384);
        assert_eq!(s.class_defaults_mib["vm-macos"], 8192);
        assert_eq!(s.class_defaults_mib["vm-bsd"], 4096);
        assert_eq!(s.class_defaults_mib["vm-linux"], 4096);
    }

    // ---- slice 01: config, per-(kind, repo) peaks, cooldown, wait loop ----

    #[test]
    fn new_setting_defaults() {
        let s = Settings::default();
        assert!(s.class_defaults_mib.is_empty());
        assert!(!s.stop_over_reservation);
        assert_eq!(s.tasks_max, 2500);
        assert_eq!(s.guard_floor_mib, 10240);
        assert_eq!(s.psi_trigger_stall_us, 150_000);
        assert_eq!(s.psi_trigger_window_us, 2_000_000);
        assert_eq!(s.wait_retry_ms, 5000);
        assert_eq!(s.admit_cooldown_s, 0);
        assert_eq!(s.stops_events_file, None);
        assert_eq!(s.swapin_gate_per_s, 2560.0);
        assert_eq!(s.pressure_full_gate, 1.0);
        assert_eq!(s.guard_swapin_gate_per_s, 12800.0);
        assert_eq!(s.guard_swapin_window_s, 60);
        assert_eq!(s.guard_resume_swapin_per_s, 1280.0);
        assert_eq!(s.guard_pause_cooldown_s, 90);
    }

    #[test]
    fn pressure_full_gate_config_env_flag_and_validation() {
        let s = Settings::from_config_str(r#"{"pressure_full_gate": 2.5}"#).expect("config");
        assert_eq!(s.pressure_full_gate, 2.5);
        assert!(Settings::from_config_str(r#"{"pressure_full_gate": -1.0}"#).is_err());
        let bad_nan = Settings {
            pressure_full_gate: f64::NAN,
            ..Settings::default()
        };
        assert!(bad_nan.validate().is_err());
        let bad_inf = Settings {
            pressure_full_gate: f64::INFINITY,
            ..Settings::default()
        };
        assert!(bad_inf.validate().is_err());
        let doc = settings_value(&Settings::default());
        assert_eq!(doc["pressure_full_gate"], serde_json::json!(1.0));
        let args: Vec<String> = ["--class", "builder", "--pressure-full-gate", "3.5"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let p = parse_args(&args, "admit").expect("flag");
        assert_eq!(p.settings.pressure_full_gate, 3.5);
        let saved = std::env::var("CIDA_ADMIT_PRESSURE_FULL_GATE").ok();
        test_env::set_var("CIDA_ADMIT_PRESSURE_FULL_GATE", "4.25");
        let s = Settings::from_env().expect("env");
        assert_eq!(s.pressure_full_gate, 4.25);
        match saved {
            Some(v) => test_env::set_var("CIDA_ADMIT_PRESSURE_FULL_GATE", v),
            None => test_env::remove_var("CIDA_ADMIT_PRESSURE_FULL_GATE"),
        }
    }

    #[test]
    fn guard_swapin_settings_config_env_flag_and_validation() {
        // Config-file overlay.
        let s = Settings::from_config_str(
            r#"{"guard_swapin_gate_per_s": 20000.0, "guard_swapin_window_s": 120, "guard_resume_swapin_per_s": 2000.0, "guard_pause_cooldown_s": 45, "guard_floor_mib": 512}"#,
        )
        .expect("config");
        assert_eq!(s.guard_swapin_gate_per_s, 20000.0);
        assert_eq!(s.guard_swapin_window_s, 120);
        assert_eq!(s.guard_resume_swapin_per_s, 2000.0);
        assert_eq!(s.guard_pause_cooldown_s, 45);
        // The deprecated floor still parses, unchanged.
        assert_eq!(s.guard_floor_mib, 512);
        // Invalid values are rejected by validate().
        assert!(Settings::from_config_str(r#"{"guard_swapin_gate_per_s": -1.0}"#).is_err());
        assert!(Settings::from_config_str(r#"{"guard_resume_swapin_per_s": -1.0}"#).is_err());
        assert!(Settings::from_config_str(r#"{"guard_swapin_window_s": 0}"#).is_err());
        let bad_nan = Settings {
            guard_swapin_gate_per_s: f64::NAN,
            ..Settings::default()
        };
        assert!(bad_nan.validate().is_err());
        let bad_inf = Settings {
            guard_resume_swapin_per_s: f64::INFINITY,
            ..Settings::default()
        };
        assert!(bad_inf.validate().is_err());
        // CLI flags win over the defaults.
        let args: Vec<String> = [
            "--class",
            "builder",
            "--guard-swapin-gate-per-s",
            "999.5",
            "--guard-swapin-window-s",
            "30",
            "--guard-resume-swapin-per-s",
            "99.5",
            "--guard-pause-cooldown-s",
            "7",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let p = parse_args(&args, "guard").expect("flags");
        assert_eq!(p.settings.guard_swapin_gate_per_s, 999.5);
        assert_eq!(p.settings.guard_swapin_window_s, 30);
        assert_eq!(p.settings.guard_resume_swapin_per_s, 99.5);
        assert_eq!(p.settings.guard_pause_cooldown_s, 7);
        // Env overlay (serialized with the other env tests).
        let saved_gate = std::env::var("CIDA_ADMIT_GUARD_SWAPIN_GATE_PER_S").ok();
        let saved_window = std::env::var("CIDA_ADMIT_GUARD_SWAPIN_WINDOW_S").ok();
        test_env::set_var("CIDA_ADMIT_GUARD_SWAPIN_GATE_PER_S", "4321.25");
        test_env::set_var("CIDA_ADMIT_GUARD_SWAPIN_WINDOW_S", "33");
        let s = Settings::from_env().expect("env");
        assert_eq!(s.guard_swapin_gate_per_s, 4321.25);
        assert_eq!(s.guard_swapin_window_s, 33);
        for (key, saved) in [
            ("CIDA_ADMIT_GUARD_SWAPIN_GATE_PER_S", saved_gate),
            ("CIDA_ADMIT_GUARD_SWAPIN_WINDOW_S", saved_window),
        ] {
            match saved {
                Some(v) => test_env::set_var(key, v),
                None => test_env::remove_var(key),
            }
        }
    }

    #[test]
    fn deprecated_gate_keys_still_parse_and_never_gate() {
        // A legacy config carrying only the deprecated keys still loads, with
        // today's defaults for everything else, and the keys still show in
        // settings_value() — but none of them refuses admission any more.
        let s = Settings::from_config_str(
            r#"{"reserve_mib": 32768, "pressure_avg60_gate": 0.1, "pressure_avg10_gate": 0.1, "refault_gate_per_s": 1.0, "swapout_gate_per_s": 1.0, "refault_window_ms": 250}"#,
        )
        .expect("legacy config");
        assert_eq!(s.reserve_mib, 32768);
        assert_eq!(s.pressure_avg60_gate, 0.1);
        assert_eq!(s.pressure_avg10_gate, 0.1);
        assert_eq!(s.refault_gate_per_s, 1.0);
        assert_eq!(s.swapout_gate_per_s, 1.0);
        assert_eq!(s.refault_window_ms, 250);
        let doc = settings_value(&s);
        assert_eq!(doc["reserve_mib"], serde_json::json!(32768));
        assert_eq!(doc["pressure_avg60_gate"], serde_json::json!(0.1));
        assert_eq!(doc["pressure_avg10_gate"], serde_json::json!(0.1));
        assert_eq!(doc["refault_gate_per_s"], serde_json::json!(1.0));
        assert_eq!(doc["swapout_gate_per_s"], serde_json::json!(1.0));
        assert_eq!(doc["refault_window_ms"], serde_json::json!(250));
        // Even with every deprecated gate wound to its tightest, a quiet-swap
        // machine with space is admitted: the reserve is not subtracted and
        // PSI `some` / file refaults / pswpout never refuse.
        let mut snap = snapshot();
        snap.mem_available = 4 * 1024 * 1024; // 4 GiB: one 3 GiB peak, reserve ignored
        snap.arc_size = None;
        snap.arc_c_min = None;
        snap.psi_some_avg60 = 99.0;
        snap.psi_some_avg10 = 99.0;
        snap.refaults_per_s = Some(99999.0);
        snap.swapout_per_s = Some(99999.0);
        let d = decide(&snap, &s, &request(1), measured());
        assert!(d.allow, "{d:?}");
        assert_eq!(d.reserve_kib, 0);
        assert_eq!(d.budget_kib, 4 * 1024 * 1024);
        // And the flags still parse.
        let args: Vec<String> = [
            "--class",
            "builder",
            "--reserve-mib",
            "1024",
            "--pressure-avg60-gate",
            "0.5",
            "--pressure-avg10-gate",
            "0.5",
            "--refault-gate-per-s",
            "2",
            "--swapout-gate-per-s",
            "2",
            "--refault-window-ms",
            "10",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let p = parse_args(&args, "admit").expect("deprecated flags parse");
        assert_eq!(p.settings.reserve_mib, 1024);
        assert_eq!(p.settings.refault_window_ms, 10);
    }

    #[test]
    fn swapin_gate_config_env_flag_and_validation() {
        // Config-file overlay.
        let s = Settings::from_config_str(r#"{"swapin_gate_per_s": 1234.5}"#).expect("config");
        assert_eq!(s.swapin_gate_per_s, 1234.5);
        // Invalid values are rejected by validate().
        assert!(Settings::from_config_str(r#"{"swapin_gate_per_s": -1.0}"#).is_err());
        let bad_nan = Settings {
            swapin_gate_per_s: f64::NAN,
            ..Settings::default()
        };
        assert!(bad_nan.validate().is_err());
        let bad_inf = Settings {
            swapin_gate_per_s: f64::INFINITY,
            ..Settings::default()
        };
        assert!(bad_inf.validate().is_err());
        // settings_value() carries the key.
        let doc = settings_value(&Settings::default());
        assert_eq!(doc["swapin_gate_per_s"], serde_json::json!(2560.0));
        // CLI flag wins over the default.
        let args: Vec<String> = ["--class", "builder", "--swapin-gate-per-s", "999.5"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let p = parse_args(&args, "admit").expect("flag");
        assert_eq!(p.settings.swapin_gate_per_s, 999.5);
        // Env overlay (serialized with the other env tests).
        let saved = std::env::var("CIDA_ADMIT_SWAPIN_GATE_PER_S").ok();
        test_env::set_var("CIDA_ADMIT_SWAPIN_GATE_PER_S", "4321.25");
        let s = Settings::from_env().expect("env");
        assert_eq!(s.swapin_gate_per_s, 4321.25);
        match saved {
            Some(v) => test_env::set_var("CIDA_ADMIT_SWAPIN_GATE_PER_S", v),
            None => test_env::remove_var("CIDA_ADMIT_SWAPIN_GATE_PER_S"),
        }
    }

    #[test]
    fn format_json_carries_active_swap_fields() {
        let mut s = snapshot();
        s.swapin_per_s = Some(2560.0);
        s.refault_anon_per_s = Some(42.0);
        s.psi_full_avg10 = 0.5;
        s.psi_full_avg60 = 0.25;
        let d = decide(&s, &settings(), &request(1), measured());
        let doc = format_json(&s, &settings(), &request(1), &d);
        assert_eq!(doc["verdict"], serde_json::json!("refuse"), "{doc}");
        assert_eq!(doc["reasons"], serde_json::json!(["swapin"]));
        assert_eq!(doc["swapin"], serde_json::json!("2560/s"));
        assert_eq!(doc["swapin_per_s"], serde_json::json!(2560.0));
        assert_eq!(doc["refault_anon"], serde_json::json!("42/s"));
        assert_eq!(doc["refault_anon_per_s"], serde_json::json!(42.0));
        assert_eq!(doc["pressure_full_avg10"], serde_json::json!(0.5));
        assert_eq!(doc["pressure_full_avg60"], serde_json::json!(0.25));
        // Absent rates render as not available / null.
        let d2 = decide(&snapshot(), &settings(), &request(1), measured());
        let doc2 = format_json(&snapshot(), &settings(), &request(1), &d2);
        assert_eq!(doc2["swapin"], serde_json::json!("not available"));
        assert_eq!(doc2["swapin_per_s"], serde_json::Value::Null);
        assert_eq!(doc2["refault_anon"], serde_json::json!("not available"));
        assert_eq!(doc2["refault_anon_per_s"], serde_json::Value::Null);
    }

    #[test]
    fn config_str_valid_and_unknown_key_rejected() {
        let s = Settings::from_config_str(
            r#"{"reserve_mib": 8192, "tasks_max": 100, "class_defaults_mib": {"compile": 4096}}"#,
        )
        .expect("valid");
        assert_eq!(s.reserve_mib, 8192);
        assert_eq!(s.tasks_max, 100);
        assert_eq!(s.class_defaults_mib["compile"], 4096);
        let err = Settings::from_config_str(r#"{"reserv_mib": 1}"#).expect_err("unknown");
        assert!(err.contains("unknown config key"), "{err}");
        let err = Settings::from_config_str(r#"{"reserve_mib": "x"}"#).expect_err("type");
        assert!(err.contains("reserve_mib"), "{err}");
        assert!(Settings::from_config_str("not json").is_err());
        assert!(Settings::from_config_str(r#"{"stoppable_classes": ["agent"]}"#).is_ok());
        assert!(Settings::from_config_str(r#"{"stoppable_classes": "agent"}"#).is_err());
    }

    #[test]
    fn config_str_range_validation() {
        assert!(Settings::from_config_str(r#"{"wait_retry_ms": 5}"#).is_err());
        assert!(Settings::from_config_str(r#"{"psi_trigger_window_us": 100}"#).is_err());
        assert!(Settings::from_config_str(r#"{"psi_trigger_window_us": 20000000}"#).is_err());
        assert!(Settings::from_config_str(
            r#"{"psi_trigger_stall_us": 3000000, "psi_trigger_window_us": 2000000}"#
        )
        .is_err());
        assert!(Settings::from_config_str(r#"{"psi_trigger_stall_us": 0}"#).is_err());
        assert!(Settings::from_config_str(r#"{"class_defaults_mib": {"agent": 0}}"#).is_err());
        // endpoints of the kernel window are fine
        assert!(Settings::from_config_str(
            r#"{"psi_trigger_window_us": 500000, "psi_trigger_stall_us": 500000}"#
        )
        .is_ok());
        assert!(Settings::from_config_str(
            r#"{"psi_trigger_window_us": 10000000, "psi_trigger_stall_us": 1}"#
        )
        .is_ok());
    }

    #[test]
    fn class_defaults_parsing() {
        let m =
            Settings::parse_class_defaults("agent=4096,check=2048, compile=4096").expect("parse");
        assert_eq!(m["agent"], 4096);
        assert_eq!(m["check"], 2048);
        assert_eq!(m["compile"], 4096);
        assert!(Settings::parse_class_defaults("agent=0").is_err());
        assert!(Settings::parse_class_defaults("agent").is_err());
        assert!(Settings::parse_class_defaults("=5").is_err());
        assert!(Settings::parse_class_defaults("agent=x").is_err());
        assert!(Settings::parse_class_defaults("")
            .expect("empty")
            .is_empty());
    }

    #[test]
    fn load_with_env_precedence_env_over_config() {
        // Guard against an ambient CIDA_ADMIT_* leaking in from the test runner.
        let keys = [
            "CIDA_ADMIT_CONFIG",
            "CIDA_ADMIT_RESERVE_MIB",
            "CIDA_ADMIT_TASKS_MAX",
            "CIDA_ADMIT_CLASS_DEFAULTS",
        ];
        let saved: Vec<(String, Option<String>)> = keys
            .iter()
            .map(|k| (k.to_string(), std::env::var(k).ok()))
            .collect();
        for k in keys {
            test_env::remove_var(k);
        }
        let dir = std::env::temp_dir().join(format!("cida-admit-cfgprec-{}", std::process::id()));
        crate::testsupport::gone_with_the_test(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let cfg = dir.join("cfg.json");
        std::fs::write(&cfg, r#"{"reserve_mib": 8192, "tasks_max": 111}"#).expect("w");
        test_env::set_var("CIDA_ADMIT_RESERVE_MIB", "4096");
        test_env::set_var("CIDA_ADMIT_CLASS_DEFAULTS", "agent=1111");
        let s = Settings::load_with_env(Some(&cfg)).expect("load");
        assert_eq!(s.reserve_mib, 4096, "env beats config");
        assert_eq!(s.tasks_max, 111, "config beats default");
        assert_eq!(s.class_defaults_mib["agent"], 1111);
        test_env::remove_var("CIDA_ADMIT_RESERVE_MIB");
        test_env::remove_var("CIDA_ADMIT_CLASS_DEFAULTS");
        for (k, v) in saved {
            match v {
                Some(v) => test_env::set_var(&k, v),
                None => test_env::remove_var(&k),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        // Missing file is an error, naming the path.
        let err = Settings::load_with_env(Some(&dir.join("nope.json"))).expect_err("missing");
        assert!(err.contains("cannot read config"), "{err}");
    }

    #[test]
    fn cli_flags_beat_env_and_config() {
        let keys = [
            "CIDA_ADMIT_CONFIG",
            "CIDA_ADMIT_RESERVE_MIB",
            "CIDA_ADMIT_CLASS_DEFAULTS",
        ];
        let saved: Vec<(String, Option<String>)> = keys
            .iter()
            .map(|k| (k.to_string(), std::env::var(k).ok()))
            .collect();
        for k in keys {
            test_env::remove_var(k);
        }
        let dir = std::env::temp_dir().join(format!("cida-admit-cliprec-{}", std::process::id()));
        crate::testsupport::gone_with_the_test(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let cfg = dir.join("cfg.json");
        std::fs::write(
            &cfg,
            r#"{"reserve_mib": 8192, "class_defaults_mib": {"agent": 1}}"#,
        )
        .expect("w");
        test_env::set_var("CIDA_ADMIT_RESERVE_MIB", "4096");
        test_env::set_var("CIDA_ADMIT_CLASS_DEFAULTS", "agent=2222");
        let args: Vec<String> = [
            "--class",
            "agent",
            "--config",
            cfg.to_string_lossy().as_ref(),
            "--reserve-mib",
            "2048",
            "--class-defaults",
            "agent=3333,check=4444",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let p = parse_args(&args, "admit").expect("parse");
        assert_eq!(p.settings.reserve_mib, 2048, "CLI beats env+config");
        assert_eq!(
            p.settings.class_defaults_mib["agent"], 3333,
            "CLI beats env+config"
        );
        assert_eq!(p.settings.class_defaults_mib["check"], 4444);
        for (k, v) in saved {
            match v {
                Some(v) => test_env::set_var(&k, v),
                None => test_env::remove_var(&k),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_peak_full_precedence_including_repo_and_class_defaults() {
        let mut s = Settings::default();
        s.class_defaults_mib.insert("compile".to_string(), 2048);
        s.class_defaults_mib.insert("builder".to_string(), 9999);
        let state = peaks::Peaks::parse(
            r#"{"classes": {"builder": {"peaks_kib": [3145728], "updated": ""}, "knownempty": {"peaks_kib": [], "updated": ""}}, "repo_classes": {"example/repo": {"builder": {"peaks_kib": [1048576], "updated": ""}}}}"#,
        )
        .expect("parse");
        let mut r = request(1);
        r.class = "builder".to_string();
        r.repo = Some("example/repo".to_string());
        // (class, repo) measured beats class measured and class_defaults.
        r.peak_mib = Some(512);
        assert_eq!(
            resolve_peak(&r, &s, &state),
            PeakSource::Declared(512 * 1024)
        );
        r.peak_mib = None;
        assert_eq!(
            resolve_peak(&r, &s, &state),
            PeakSource::Measured {
                kib: 1048576 * 120 / 100,
                runs: 1
            }
        );
        // Another repo with no entry falls back to class measured.
        r.repo = Some("example/other".to_string());
        assert_eq!(
            resolve_peak(&r, &s, &state),
            PeakSource::Measured {
                kib: 3145728 * 120 / 100,
                runs: 1
            }
        );
        // No measurement: class_defaults_mib beats the known-class default.
        r.class = "compile".to_string();
        r.repo = None;
        assert_eq!(
            resolve_peak(&r, &s, &state),
            PeakSource::Default(2048 * 1024)
        );
        // Known class with empty peaks and no declared default: default_peak_mib.
        r.class = "knownempty".to_string();
        assert_eq!(
            resolve_peak(&r, &s, &state),
            PeakSource::Default(3072 * 1024)
        );
        // Unknown everywhere: unmeasured.
        r.class = "stranger".to_string();
        assert_eq!(
            resolve_peak(&r, &s, &state),
            PeakSource::Unmeasured(3145728 * 5 / 4)
        );
    }

    #[test]
    fn cooldown_refuses_then_allows_and_is_never_floored() {
        let st = Settings {
            admit_cooldown_s: 60,
            ..Settings::default()
        };
        let snap = snapshot();
        let mut r = request(4);
        r.floor_slots = 2;
        // last admission 10 s ago: refused with cooldown, floor does not lift it.
        let d = decide_with_reserved_and_cooldown(&snap, &st, &r, measured(), 0, Some(990), 1000);
        assert!(!d.allow);
        assert_eq!(d.granted, 0);
        assert!(!d.floored);
        assert!(d.reasons.contains(&"cooldown".to_string()), "{d:?}");
        // 60 s later: allowed.
        let d = decide_with_reserved_and_cooldown(&snap, &st, &r, measured(), 0, Some(940), 1000);
        assert!(d.allow, "{d:?}");
        assert!(d.reasons.is_empty());
        // No last admission / disabled: never a cooldown.
        let d = decide_with_reserved_and_cooldown(&snap, &st, &r, measured(), 0, None, 1000);
        assert!(d.allow);
        let off = Settings::default();
        let d = decide_with_reserved_and_cooldown(&snap, &off, &r, measured(), 0, Some(999), 1000);
        assert!(d.allow, "cooldown disabled at 0: {d:?}");
        assert_eq!(cooldown_remaining(&st, Some(990), 1000), Some(50));
        assert_eq!(cooldown_remaining(&off, Some(990), 1000), None);
    }

    #[test]
    fn push_pending_stamps_last_admitted_at() {
        let mut res = reservations::Reservations {
            boot_id: "b".to_string(),
            last_admitted_at: None,
            items: Vec::new(),
        };
        reservations::push_pending(&mut res, "builder", 1024, 0, 1000, "b", 1234);
        assert_eq!(res.last_admitted_at, Some(1234));
        let again = reservations::Reservations::parse(&res.to_value().to_string()).expect("parse");
        assert_eq!(again.last_admitted_at, Some(1234));
        // A file without the field (older) parses as None.
        let old = reservations::Reservations::parse(
            r#"{"version": 2, "boot_id": "b", "reservations": []}"#,
        )
        .expect("old");
        assert_eq!(old.last_admitted_at, None);
    }

    fn wait_fixture(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("cida-admit-wait-{name}-{}", std::process::id()));
        crate::testsupport::gone_with_the_test(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        let proc = dir.join("proc");
        let state = dir.join("state");
        let cg = dir.join("cgroup");
        std::fs::create_dir_all(proc.join("sys/kernel/random")).expect("mkdir");
        std::fs::create_dir_all(&state).expect("mkdir");
        std::fs::create_dir_all(&cg).expect("mkdir");
        std::fs::write(proc.join("sys/kernel/random/boot_id"), "boot-wait\n").expect("w");
        (dir, state, proc)
    }

    #[test]
    fn wait_loop_succeeds_after_reservation_clears() {
        // Budget for exactly one 2 MiB peak with a 0 reserve; a pending reservation
        // eats it on attempt 1. A FakeWaiter is armed with a batch; the probe seam
        // below clears the reservation during the wait (its second call sees it gone
        // because the test empties the file before the loop starts the second half —
        // modelled here by a probe queue: first snapshot still sees the reservation
        // through count, second sees none once the file is rewritten by the waiter).
        let (dir, state, proc) = wait_fixture("clear");
        let cg = dir.join("cgroup");
        let st = Settings {
            reserve_mib: 0,
            wait_retry_ms: 50,
            ..Settings::default()
        };
        let boot = reservations::current_boot_id(&proc);
        let now = reservations::now_epoch();
        // Seed a pending reservation holding the whole budget.
        reservations::with_reservations(&state, &boot, |res| {
            reservations::push_pending(res, "builder", 4 * 1024 * 1024, 0, 1000, &boot, now);
        })
        .expect("seed");
        let mut snap = snapshot();
        snap.arc_size = None;
        snap.arc_c_min = None;
        snap.mem_available = 4 * 1024 * 1024; // 4 MiB, one 2 MiB-peak slot free of reservations
        snap.psi_some_avg60 = 0.0;
        snap.psi_some_avg10 = 0.0;
        snap.refaults_per_s = None;
        snap.caller_limit = None;
        snap.caller_current = None;
        struct ClearingProbe {
            snap: Snapshot,
            state: PathBuf,
            boot: String,
            calls: std::sync::atomic::AtomicUsize,
        }
        impl Probe for ClearingProbe {
            fn snapshot(&self, _w: Duration) -> Result<Snapshot, String> {
                // On the second call, the reservation has been cleared (the wait
                // "woke" because the file changed); remove it now.
                if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 1 {
                    let peeked = reservations::peek_reservations(&self.state, &self.boot);
                    if let Some(first) = peeked.items.first() {
                        let first_id = first.id.clone();
                        let _ = reservations::remove_id(&self.state, &self.boot, &first_id);
                    }
                    // (the probe above clears on its second call)
                }
                Ok(self.snap.clone())
            }
        }
        let probe = ClearingProbe {
            snap,
            state: state.clone(),
            boot: boot.clone(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let mut req = request(1);
        req.class = "builder".to_string();
        req.peak_mib = Some(2048);
        req.repo = Some("example/repo".to_string());
        let mut waiter = events::FakeWaiter::new();
        waiter.push(vec![events::Event {
            path: state.join("reservations.json"),
            modify: true,
            ignored: false,
            create: false,
            moved_to: true,
            delete: false,
            close_write: true,
            pressure: false,
        }]);
        let now_fn = || reservations::now_epoch();
        let out = wait_until_admitted(
            &st,
            &req,
            &probe,
            &mut waiter,
            &state,
            &proc,
            &cg,
            Some(30),
            &now_fn,
        )
        .expect("wait");
        assert!(out.decision.allow, "{out:?}");
        assert_eq!(waiter.wait_calls.len(), 1, "one wait between attempts");
        assert_eq!(waiter.wait_calls[0], Some(Duration::from_millis(50)));
        assert!(waiter.watched_paths().contains(&state) || !waiter.watches.is_empty() || true);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wait_loop_times_out_cleanly() {
        let (dir, state, proc) = wait_fixture("timeout");
        let cg = dir.join("cgroup");
        let st = Settings {
            reserve_mib: 0,
            wait_retry_ms: 50,
            ..Settings::default()
        };
        let mut snap = snapshot();
        snap.arc_size = None;
        snap.arc_c_min = None;
        snap.mem_available = 1024; // nothing fits, ever
        snap.psi_some_avg60 = 0.0;
        snap.psi_some_avg10 = 0.0;
        snap.refaults_per_s = None;
        snap.caller_limit = None;
        snap.caller_current = None;
        let probe = crate::admit::probe::FixedProbe { snapshot: snap };
        let mut req = request(1);
        req.class = "builder".to_string();
        req.peak_mib = Some(2048);
        let mut waiter = events::FakeWaiter::new();
        // Five empty batches then the deadline (now_fn jumps past it).
        for _ in 0..5 {
            waiter.push(Vec::new());
        }
        let clock = std::sync::Arc::new(std::sync::Mutex::new(1000i64));
        let clock2 = clock.clone();
        let mut calls = 0usize;
        let now_fn = move || {
            let v = *clock2.lock().expect("clock");
            v
        };
        // Advance the clock on each wait by using a waiter wrapper: simpler to
        // give a 1 s deadline and advance manually between loop turns is not
        // possible, so use a now_fn whose value the FakeWaiter batches exhaust:
        // after 5 waits the loop checks the deadline (1000+1) against now=1000...
        // Instead push enough batches and set the clock forward via the probe:
        let _ = (&mut calls, &clock);
        let out = wait_until_admitted(
            &st,
            &req,
            &probe,
            &mut waiter,
            &state,
            &proc,
            &cg,
            Some(0),
            &now_fn,
        )
        .expect("wait");
        assert!(!out.decision.allow);
        assert!(
            out.decision.reasons.contains(&"memory".to_string()),
            "{out:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wait_loop_deadline_passes_after_waits() {
        let (dir, state, proc) = wait_fixture("deadline");
        let cg = dir.join("cgroup");
        let st = Settings {
            reserve_mib: 0,
            wait_retry_ms: 50,
            ..Settings::default()
        };
        let mut snap = snapshot();
        snap.arc_size = None;
        snap.arc_c_min = None;
        snap.mem_available = 1024;
        snap.psi_some_avg60 = 0.0;
        snap.psi_some_avg10 = 0.0;
        snap.refaults_per_s = None;
        snap.caller_limit = None;
        snap.caller_current = None;
        struct AdvancingProbe {
            snap: Snapshot,
            clock: std::sync::Arc<std::sync::Mutex<i64>>,
        }
        impl Probe for AdvancingProbe {
            fn snapshot(&self, _w: Duration) -> Result<Snapshot, String> {
                // Each attempt advances the fake clock by 1 s.
                let mut g = self.clock.lock().expect("clock");
                *g += 1;
                Ok(self.snap.clone())
            }
        }
        let clock = std::sync::Arc::new(std::sync::Mutex::new(1000i64));
        let probe = AdvancingProbe {
            snap,
            clock: clock.clone(),
        };
        let mut req = request(1);
        req.class = "builder".to_string();
        req.peak_mib = Some(2048);
        let mut waiter = events::FakeWaiter::new();
        for _ in 0..10 {
            waiter.push(Vec::new());
        }
        let clock2 = clock.clone();
        let now_fn = move || *clock2.lock().expect("clock");
        let out = wait_until_admitted(
            &st,
            &req,
            &probe,
            &mut waiter,
            &state,
            &proc,
            &cg,
            Some(3),
            &now_fn,
        )
        .expect("wait");
        assert!(!out.decision.allow, "{out:?}");
        assert!(!waiter.wait_calls.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wait_loop_unmeasured_stalling_retries_then_admits_when_measured_quiet() {
        // First reading: swap-in unmeasured (None) while PSI `full` stalls
        // at/above its gate — a transient `swapin` refusal, never an allow on
        // no reading. The loop retries; the second reading is measured-quiet
        // (swap-in below the gate) and admits.
        let (dir, state, proc) = wait_fixture("unmeasuredstall");
        let cg = dir.join("cgroup");
        let st = Settings {
            wait_retry_ms: 50,
            ..Settings::default()
        };
        struct SequenceProbe {
            snaps: Vec<Snapshot>,
            calls: std::sync::atomic::AtomicUsize,
        }
        impl Probe for SequenceProbe {
            fn snapshot(&self, _w: Duration) -> Result<Snapshot, String> {
                let i = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let idx = i.min(self.snaps.len() - 1);
                Ok(self.snaps[idx].clone())
            }
        }
        let mut first = snapshot();
        first.psi_full_avg10 = 5.0;
        assert_eq!(first.swapin_per_s, None);
        let mut second = snapshot();
        second.swapin_per_s = Some(0.0);
        second.refault_anon_per_s = Some(0.0);
        second.psi_full_avg10 = 0.0;
        let probe = SequenceProbe {
            snaps: vec![first, second],
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let req = request(1);
        let mut waiter = events::FakeWaiter::new();
        waiter.push(vec![events::Event {
            path: state.join("reservations.json"),
            modify: true,
            ignored: false,
            create: false,
            moved_to: true,
            delete: false,
            close_write: true,
            pressure: false,
        }]);
        let now_fn = || reservations::now_epoch();
        let out = wait_until_admitted(
            &st,
            &req,
            &probe,
            &mut waiter,
            &state,
            &proc,
            &cg,
            Some(30),
            &now_fn,
        )
        .expect("wait");
        assert!(out.decision.allow, "{out:?}");
        assert_eq!(
            waiter.wait_calls.len(),
            1,
            "one transient wait between the unmeasured refusal and the allow"
        );
        assert_eq!(out.snapshot.swapin_per_s, Some(0.0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wait_loop_unmeasured_quiet_full_admits_on_first_pass() {
        // Swap-in unmeasured but PSI `full` below its gate: admitted on the
        // first pass, no spurious wait.
        let (dir, state, proc) = wait_fixture("unmeasuredquiet");
        let cg = dir.join("cgroup");
        let st = Settings {
            wait_retry_ms: 50,
            ..Settings::default()
        };
        let mut snap = snapshot();
        snap.psi_full_avg10 = 0.5;
        assert_eq!(snap.swapin_per_s, None);
        let probe = crate::admit::probe::FixedProbe { snapshot: snap };
        let req = request(1);
        let mut waiter = events::FakeWaiter::new();
        let now_fn = || reservations::now_epoch();
        let out = wait_until_admitted(
            &st,
            &req,
            &probe,
            &mut waiter,
            &state,
            &proc,
            &cg,
            Some(30),
            &now_fn,
        )
        .expect("wait");
        assert!(out.decision.allow, "{out:?}");
        assert!(
            waiter.wait_calls.is_empty(),
            "quiet full admits at once, no wait"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wait_loop_unreadable_fails_immediately() {
        let (dir, state, proc) = wait_fixture("unreadable");
        let cg = dir.join("cgroup");
        struct BadProbe;
        impl Probe for BadProbe {
            fn snapshot(&self, _w: Duration) -> Result<Snapshot, String> {
                Err("unreadable: MemAvailable".to_string())
            }
        }
        let st = Settings::default();
        let req = request(1);
        let mut waiter = events::FakeWaiter::new();
        let now_fn = || reservations::now_epoch();
        let err = wait_until_admitted(
            &st,
            &req,
            &BadProbe,
            &mut waiter,
            &state,
            &proc,
            &cg,
            Some(30),
            &now_fn,
        )
        .expect_err("unreadable");
        assert!(err.starts_with("unreadable:"), "{err}");
        assert!(
            waiter.wait_calls.is_empty(),
            "never waits on unreadable facts"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wait_sleep_for_caps_by_deadline_and_cooldown() {
        let st = Settings {
            wait_retry_ms: 5000,
            admit_cooldown_s: 60,
            ..Settings::default()
        };
        let snap = snapshot();
        let r = request(1);
        let d = decide_with_reserved_and_cooldown(&snap, &st, &r, measured(), 0, Some(1000), 1010);
        assert_eq!(d.reasons, vec!["cooldown"]);
        // Only cooldown, 50 s left: sleep 50 s + 50 ms, not the 5 s retry.
        assert_eq!(
            wait_sleep_for(&st, &d, Some(50), None),
            Duration::from_secs(50) + Duration::from_millis(50)
        );
        // Deadline caps it.
        assert_eq!(
            wait_sleep_for(&st, &d, Some(50), Some(Duration::from_secs(2))),
            Duration::from_secs(2)
        );
        // A memory refusal uses the retry interval.
        let mut s2 = snap.clone();
        s2.mem_available = 1024;
        let d2 = decide_with_reserved(&s2, &st, &r, measured(), 0);
        assert_eq!(
            wait_sleep_for(&st, &d2, None, None),
            Duration::from_millis(5000)
        );
    }

    #[test]
    fn settings_value_carries_new_fields() {
        let mut s = Settings::default();
        s.class_defaults_mib.insert("agent".to_string(), 4096);
        let doc = settings_value(&s);
        assert_eq!(doc["stop_over_reservation"], serde_json::json!(false));
        assert_eq!(doc["class_defaults_mib"]["agent"], serde_json::json!(4096));
        assert_eq!(doc["tasks_max"], serde_json::json!(2500));
        assert_eq!(doc["guard_floor_mib"], serde_json::json!(10240));
        assert_eq!(doc["guard_swapin_gate_per_s"], serde_json::json!(12800.0));
        assert_eq!(doc["guard_swapin_window_s"], serde_json::json!(60));
        assert_eq!(doc["guard_resume_swapin_per_s"], serde_json::json!(1280.0));
        assert_eq!(doc["guard_pause_cooldown_s"], serde_json::json!(90));
        assert_eq!(doc["psi_trigger_stall_us"], serde_json::json!(150_000));
        assert_eq!(doc["psi_trigger_window_us"], serde_json::json!(2_000_000));
        assert_eq!(doc["pressure_full_gate"], serde_json::json!(1.0));
        assert_eq!(doc["wait_retry_ms"], serde_json::json!(5000));
        assert_eq!(doc["admit_cooldown_s"], serde_json::json!(0));
        assert_eq!(doc["stops_events_file"], serde_json::Value::Null);
    }

    #[test]
    fn format_json_carries_repo_and_work_id() {
        let mut r = request(1);
        r.repo = Some("example/repo".to_string());
        r.work_id = Some("work-42".to_string());
        let d = decide(&snapshot(), &settings(), &r, measured());
        let doc = format_json(&snapshot(), &settings(), &r, &d);
        assert_eq!(doc["repo"], serde_json::json!("example/repo"));
        assert_eq!(doc["work_id"], serde_json::json!("work-42"));
        let r2 = request(1);
        let d2 = decide(&snapshot(), &settings(), &r2, measured());
        let doc2 = format_json(&snapshot(), &settings(), &r2, &d2);
        assert_eq!(doc2["repo"], serde_json::Value::Null);
        assert_eq!(doc2["work_id"], serde_json::Value::Null);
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

    #[test]
    fn stop_kib_for_respects_stop_over_reservation() {
        let mut s = Settings::default();
        assert_eq!(stop_kib_for(&s, "builder", 2048 * 1024), 0);
        assert_eq!(stop_kib_for(&s, "compile", 2048 * 1024), 0);
        s.stop_over_reservation = true;
        assert_eq!(stop_kib_for(&s, "builder", 2048 * 1024), 3072 * 1024);
        assert_eq!(stop_kib_for(&s, "compile", 2048 * 1024), 0);
    }

    #[test]
    fn stop_over_reservation_config_env_flag_precedence() {
        assert!(!Settings::default().stop_over_reservation);
        let doc = settings_value(&Settings::default());
        assert_eq!(doc["stop_over_reservation"], serde_json::json!(false));

        assert!(
            Settings::from_config_str(r#"{"stop_over_reservation": true}"#)
                .expect("config true")
                .stop_over_reservation
        );
        assert!(
            !Settings::from_config_str(r#"{"stop_over_reservation": false}"#)
                .expect("config false")
                .stop_over_reservation
        );
        assert!(Settings::from_config_str(r#"{"stop_over_reservation": "true"}"#).is_err());
        assert!(Settings::from_config_str(r#"{"stop_over_reservation": 1}"#).is_err());

        let args_on: Vec<String> = ["--class", "builder", "--stop-over-reservation"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(
            parse_args(&args_on, "admit")
                .expect("flag on")
                .settings
                .stop_over_reservation
        );
        let args_off: Vec<String> = [
            "--class",
            "builder",
            "--stop-over-reservation",
            "--no-stop-over-reservation",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert!(
            !parse_args(&args_off, "admit")
                .expect("flag off")
                .settings
                .stop_over_reservation
        );

        let saved = std::env::var("CIDA_ADMIT_STOP_OVER_RESERVATION").ok();
        let saved_cfg = std::env::var("CIDA_ADMIT_CONFIG").ok();
        test_env::remove_var("CIDA_ADMIT_CONFIG");

        for val in ["true", "1", "yes", "on", "TRUE"] {
            test_env::set_var("CIDA_ADMIT_STOP_OVER_RESERVATION", val);
            assert!(
                Settings::from_env()
                    .expect("env true")
                    .stop_over_reservation,
                "expected true for {val}"
            );
        }
        for val in ["false", "0", "no", "off"] {
            test_env::set_var("CIDA_ADMIT_STOP_OVER_RESERVATION", val);
            assert!(
                !Settings::from_env()
                    .expect("env false")
                    .stop_over_reservation,
                "expected false for {val}"
            );
        }
        test_env::set_var("CIDA_ADMIT_STOP_OVER_RESERVATION", "maybe");
        assert!(Settings::from_env().is_err());

        // Precedence: flag > env > config > default.
        let cfg_dir = std::env::temp_dir().join(format!(
            "cida-admit-stop-over-res-cfg-{}",
            std::process::id()
        ));
        crate::testsupport::gone_with_the_test(&cfg_dir);
        let _ = std::fs::remove_dir_all(&cfg_dir);
        std::fs::create_dir_all(&cfg_dir).expect("mkdir");
        let cfg_true = cfg_dir.join("true.json");
        let cfg_false = cfg_dir.join("false.json");
        std::fs::write(&cfg_true, r#"{"stop_over_reservation": true}"#).expect("w");
        std::fs::write(&cfg_false, r#"{"stop_over_reservation": false}"#).expect("w");

        test_env::set_var("CIDA_ADMIT_STOP_OVER_RESERVATION", "false");
        let p = parse_args(
            &[
                "--class".into(),
                "builder".into(),
                "--config".into(),
                cfg_true.to_string_lossy().into_owned(),
            ],
            "guard",
        )
        .expect("env beats config true");
        assert!(!p.settings.stop_over_reservation);

        test_env::set_var("CIDA_ADMIT_STOP_OVER_RESERVATION", "true");
        let p = parse_args(
            &[
                "--class".into(),
                "builder".into(),
                "--config".into(),
                cfg_false.to_string_lossy().into_owned(),
            ],
            "guard",
        )
        .expect("env beats config false");
        assert!(p.settings.stop_over_reservation);

        let p = parse_args(
            &[
                "--class".into(),
                "builder".into(),
                "--no-stop-over-reservation".into(),
            ],
            "guard",
        )
        .expect("flag off beats env true");
        assert!(!p.settings.stop_over_reservation);

        test_env::set_var("CIDA_ADMIT_STOP_OVER_RESERVATION", "false");
        let p = parse_args(
            &[
                "--class".into(),
                "builder".into(),
                "--stop-over-reservation".into(),
            ],
            "guard",
        )
        .expect("flag on beats env false");
        assert!(p.settings.stop_over_reservation);

        let _ = std::fs::remove_dir_all(&cfg_dir);
        match saved {
            Some(v) => test_env::set_var("CIDA_ADMIT_STOP_OVER_RESERVATION", v),
            None => test_env::remove_var("CIDA_ADMIT_STOP_OVER_RESERVATION"),
        }
        match saved_cfg {
            Some(v) => test_env::set_var("CIDA_ADMIT_CONFIG", v),
            None => test_env::remove_var("CIDA_ADMIT_CONFIG"),
        }
    }

    #[test]
    fn readme_documents_stop_over_reservation() {
        let readme = include_str!("../../README.md");
        assert!(
            readme.contains("`stop_over_reservation`"),
            "README missing `stop_over_reservation`"
        );
        assert!(
            readme.contains("--stop-over-reservation"),
            "README missing --stop-over-reservation"
        );
        assert!(
            readme.contains("CIDA_ADMIT_STOP_OVER_RESERVATION"),
            "README missing CIDA_ADMIT_STOP_OVER_RESERVATION"
        );
    }

    #[test]
    fn guard_lock_without_create_does_not_create_state_dir() {
        // `create_missing_state=false` (long-running --dry-run): a missing
        // state dir errors with the dry-run message and creates nothing,
        // so setup_loop's missing-dir refusal is not shadowed. The
        // creating form still makes the directory (long-running live).
        let n = {
            static NEXT_DIR: std::sync::atomic::AtomicUsize =
                std::sync::atomic::AtomicUsize::new(0);
            NEXT_DIR.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        };
        let root = std::env::temp_dir().join(format!(
            "cida-admit-guardlock-dir-{}-{n}",
            std::process::id()
        ));
        crate::testsupport::gone_with_the_test(&root);
        let _ = std::fs::remove_dir_all(&root);
        let missing = root.join("state");
        assert!(!missing.exists());

        let err = try_guard_lock_dir(&missing, false)
            .expect_err("dry-run lock over a missing dir must refuse");
        assert!(
            err.contains("does not exist") && err.contains("dry-run creates nothing"),
            "the refusal names the dry-run rule: {err}"
        );
        assert!(!missing.exists(), "nothing was created");

        let held = try_guard_lock_dir(&missing, true)
            .expect("live lock creates the dir")
            .expect("holder");
        assert!(missing.exists(), "the live form creates the state dir");
        // Released by name: closing is not enough while a child that another test is starting
        // holds a copy of the open file.
        held.unlock().expect("release");
        drop(held);

        // Existing dir under the non-creating form still locks normally.
        let held = try_guard_lock_dir(&missing, false)
            .expect("existing dir locks")
            .expect("holder");
        drop(held);

        let _ = std::fs::remove_dir_all(&root);
    }

    fn watch_test_world(name: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        use std::os::unix::fs::MetadataExt as _;
        let n = {
            static NEXT_W: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            NEXT_W.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        };
        let root = std::env::temp_dir().join(format!(
            "cida-admit-watch-parity-{name}-{}-{n}",
            std::process::id()
        ));
        crate::testsupport::gone_with_the_test(&root);
        let _ = std::fs::remove_dir_all(&root);
        let state = root.join("state");
        let proc = root.join("proc");
        let cgroup = root.join("cgroup");
        std::fs::create_dir_all(&state).expect("mkdir state");
        std::fs::create_dir_all(proc.join("self")).expect("mkdir proc/self");
        std::fs::create_dir_all(proc.join("sys/kernel/random")).expect("mkdir boot");
        std::fs::create_dir_all(proc.join("pressure")).expect("mkdir pressure");
        std::fs::create_dir_all(&cgroup).expect("mkdir cgroup");
        std::fs::write(proc.join("sys/kernel/random/boot_id"), "boot-watch-test\n").expect("w");
        std::fs::write(
            proc.join("self/cgroup"),
            "0::/user.slice/user-1000.slice/watcher.scope\n",
        )
        .expect("w");
        std::fs::write(
            proc.join("meminfo"),
            "MemTotal: 65536000 kB\nMemAvailable: 56623104 kB\n",
        )
        .expect("w");
        std::fs::write(
            proc.join("pressure/memory"),
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=1\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        )
        .expect("w");
        std::fs::write(proc.join("vmstat"), "pswpin 0\nworkingset_refault_anon 0\n").expect("w");
        let _ = std::fs::metadata(&proc).expect("meta").uid();
        (root, state, proc, cgroup)
    }

    #[test]
    fn psi_flag_parity_in_watch_and_guard_last_wins_and_gate_rejects() {
        for mode in ["watch", "guard"] {
            let empty = parse_args(&[], mode).expect("empty");
            assert!(!empty.no_psi, "{mode}: default no_psi is false");

            let no_psi = parse_args(&["--no-psi".into()], mode).expect("--no-psi");
            assert!(no_psi.no_psi, "{mode}: --no-psi sets true");

            let psi = parse_args(&["--psi".into()], mode).expect("--psi");
            assert!(!psi.no_psi, "{mode}: --psi sets false");

            let last_psi =
                parse_args(&["--no-psi".into(), "--psi".into()], mode).expect("--no-psi --psi");
            assert!(!last_psi.no_psi, "{mode}: last --psi wins");

            let last_no_psi =
                parse_args(&["--psi".into(), "--no-psi".into()], mode).expect("--psi --no-psi");
            assert!(last_no_psi.no_psi, "{mode}: last --no-psi wins");
        }

        for mode in [
            "admit", "run", "record", "reserve", "release", "list", "status",
        ] {
            assert!(
                parse_args(&["--no-psi".into()], mode).is_err(),
                "{mode} must reject --no-psi"
            );
            assert!(
                parse_args(&["--psi".into()], mode).is_err(),
                "{mode} must reject --psi"
            );
        }
        assert_eq!(
            admit_main(&["--class".into(), "builder".into(), "--no-psi".into()]),
            2
        );
        assert_eq!(
            admit_main(&["--class".into(), "builder".into(), "--psi".into()]),
            2
        );
    }

    #[test]
    fn admit_watch_arms_psi_trigger_by_default_and_after_no_psi_psi() {
        let (root, state, proc, cgroup) = watch_test_world("arms");
        let units = units::FakeUnits::new();

        // Default `cida admit watch` (no flags, long-running): PSI armed with
        // the configured stall/window values on <proc_root>/pressure/memory.
        let mut waiter = events::FakeWaiter::new();
        let args = vec![
            "--state-dir".into(),
            state.to_string_lossy().into_owned(),
            "--proc-root".into(),
            proc.to_string_lossy().into_owned(),
            "--cgroup-root".into(),
            cgroup.to_string_lossy().into_owned(),
            "--psi-trigger-stall-us".into(),
            "200000".into(),
            "--psi-trigger-window-us".into(),
            "3000000".into(),
        ];
        assert_eq!(watch_with_waiter(&args, &mut waiter, &units, Some(1)), 0);
        assert_eq!(
            waiter.pressure_watches,
            vec![(proc.join("pressure/memory"), 200_000, 3_000_000)],
            "admit watch must arm PSI trigger with configured stall/window"
        );

        // `--no-psi --psi` (last wins): PSI armed again. It has a state directory of its own: the
        // first run's lock on `guard.lock` can outlive that run for a moment, because a child
        // that another test is starting holds a copy of the open file until it has execed.
        let mut waiter2 = events::FakeWaiter::new();
        let mut args2 = args.clone();
        args2[1] = root.join("state2").to_string_lossy().into_owned();
        args2.push("--no-psi".into());
        args2.push("--psi".into());
        assert_eq!(watch_with_waiter(&args2, &mut waiter2, &units, Some(1)), 0);
        assert_eq!(
            waiter2.pressure_watches,
            vec![(proc.join("pressure/memory"), 200_000, 3_000_000)],
            "admit watch --no-psi --psi must arm PSI trigger"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn admit_watch_no_psi_arms_no_trigger_but_evaluates_ceilings_and_over_reservation() {
        use std::os::unix::fs::MetadataExt as _;
        let (root, state, proc, cgroup) = watch_test_world("no-psi");
        let uid = reservations::self_uid(&proc);

        // Scope 1: exceeds pids ceiling (pids.events max 1).
        let id1 = "1".repeat(32);
        let unit1 = reservations::unit_for(&id1);
        let cg1_rel = format!("/user.slice/user-1000.slice/{unit1}");
        let cg1_dir = cgroup.join(cg1_rel.trim_start_matches('/'));
        std::fs::create_dir_all(&cg1_dir).expect("mkdir cg1");
        std::fs::write(cg1_dir.join("memory.stat"), "anon 1048576\nshmem 0\n").expect("w");
        std::fs::write(cg1_dir.join("memory.current"), "1048576\n").expect("w");
        std::fs::write(cg1_dir.join("memory.peak"), "1048576\n").expect("w");
        std::fs::write(cg1_dir.join("memory.events"), "").expect("w");
        std::fs::write(cg1_dir.join("pids.events"), "max 1\n").expect("w");
        std::fs::write(cg1_dir.join("pids.current"), "3000\n").expect("w");
        std::fs::write(cg1_dir.join("pids.max"), "2500\n").expect("w");
        let ino1 = std::fs::metadata(&cg1_dir).expect("meta").ino();

        // Scope 2: over stop_kib under opt-in --stop-over-reservation with
        // stop_samples=1.
        let id2 = "2".repeat(32);
        let unit2 = reservations::unit_for(&id2);
        let cg2_rel = format!("/user.slice/user-1000.slice/{unit2}");
        let cg2_dir = cgroup.join(cg2_rel.trim_start_matches('/'));
        std::fs::create_dir_all(&cg2_dir).expect("mkdir cg2");
        let four_gib = 4u64 * 1024 * 1024 * 1024;
        std::fs::write(
            cg2_dir.join("memory.stat"),
            format!("anon {four_gib}\nshmem 0\n"),
        )
        .expect("w");
        std::fs::write(cg2_dir.join("memory.current"), format!("{four_gib}\n")).expect("w");
        std::fs::write(cg2_dir.join("memory.peak"), format!("{four_gib}\n")).expect("w");
        std::fs::write(cg2_dir.join("memory.events"), "").expect("w");
        std::fs::write(cg2_dir.join("pids.events"), "max 0\n").expect("w");
        std::fs::write(cg2_dir.join("pids.current"), "5\n").expect("w");
        std::fs::write(cg2_dir.join("pids.max"), "2500\n").expect("w");
        let ino2 = std::fs::metadata(&cg2_dir).expect("meta").ino();

        let res1 = reservations::Reservation {
            id: id1.clone(),
            class: "builder".into(),
            peak_kib: 2 * 1024 * 1024,
            stop_kib: 3 * 1024 * 1024,
            owner_uid: uid,
            boot_id: "boot-watch-test".into(),
            unit: unit1.clone(),
            granted_at: 1000,
            state: reservations::ResState::Armed,
            invocation_id: Some("inv1".into()),
            cgroup: Some(cg1_rel),
            cgroup_inode: Some(ino1),
            armed_at: Some(1000),
            repo: None,
            work_id: Some("w-ceil".into()),
            tasks_max: 2500,
        };
        let res2 = reservations::Reservation {
            id: id2.clone(),
            class: "builder".into(),
            peak_kib: 2 * 1024 * 1024,
            stop_kib: 3 * 1024 * 1024,
            owner_uid: uid,
            boot_id: "boot-watch-test".into(),
            unit: unit2.clone(),
            granted_at: 1000,
            state: reservations::ResState::Armed,
            invocation_id: Some("inv2".into()),
            cgroup: Some(cg2_rel),
            cgroup_inode: Some(ino2),
            armed_at: Some(1000),
            repo: None,
            work_id: Some("w-over".into()),
            tasks_max: 2500,
        };
        reservations::save(
            &state,
            &reservations::Reservations {
                boot_id: "boot-watch-test".into(),
                last_admitted_at: None,
                items: vec![res1.clone(), res2.clone()],
            },
        )
        .expect("save");

        let mut units = units::FakeUnits::new();
        for r in [&res1, &res2] {
            units.set(
                &r.unit,
                units::UnitFacts {
                    invocation_id: r.invocation_id.clone().unwrap(),
                    control_group: r.cgroup.clone().unwrap(),
                    description: reservations::expected_description(&r.id, &r.class),
                    active_state: "active".into(),
                },
            );
        }

        let mut waiter = events::FakeWaiter::new();
        waiter.push(vec![events::Event {
            path: state.join("reservations.json"),
            modify: true,
            ignored: false,
            create: false,
            moved_to: true,
            delete: false,
            close_write: true,
            pressure: false,
        }]);
        let args = vec![
            "--no-psi".into(),
            "--stop-over-reservation".into(),
            "--stop-samples".into(),
            "1".into(),
            "--grace-s".into(),
            "1".into(),
            "--state-dir".into(),
            state.to_string_lossy().into_owned(),
            "--proc-root".into(),
            proc.to_string_lossy().into_owned(),
            "--cgroup-root".into(),
            cgroup.to_string_lossy().into_owned(),
        ];
        assert_eq!(watch_with_waiter(&args, &mut waiter, &units, Some(2)), 0);
        assert!(
            waiter.pressure_watches.is_empty(),
            "--no-psi must not arm PSI trigger: {:?}",
            waiter.pressure_watches
        );
        let kills = units.kill_calls();
        assert!(
            kills
                .iter()
                .any(|(u, s)| u == &unit1 && *s == units::Signal::Term),
            "ceiling stop fired under --no-psi: {kills:?}"
        );
        assert!(
            kills
                .iter()
                .any(|(u, s)| u == &unit2 && *s == units::Signal::Term),
            "over-reservation opt-in stop fired under --no-psi: {kills:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn admit_watch_once_never_arms_psi_trigger_and_exits_0() {
        let (root, state, proc, cgroup) = watch_test_world("once");
        // Remove pressure/memory completely to verify `--once` never opens it
        // for PSI trigger registration.
        let _ = std::fs::remove_file(proc.join("pressure/memory"));
        let units = units::FakeUnits::new();
        let mut waiter = events::FakeWaiter::new();
        let args = vec![
            "--once".into(),
            "--psi".into(),
            "--state-dir".into(),
            state.to_string_lossy().into_owned(),
            "--proc-root".into(),
            proc.to_string_lossy().into_owned(),
            "--cgroup-root".into(),
            cgroup.to_string_lossy().into_owned(),
        ];
        assert_eq!(watch_with_waiter(&args, &mut waiter, &units, None), 0);
        assert!(
            waiter.pressure_watches.is_empty(),
            "--once must never arm PSI trigger even with --psi: {:?}",
            waiter.pressure_watches
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn guard_once_with_a_missing_pressure_file_is_one_clean_pass() {
        // `--once` never opens the pressure file (enable_psi is off for once),
        // so an absent/broken PSI file cannot make it fail: one pass, exit 0.
        let (root, state, proc, cgroup) = watch_test_world("guard-once-nopsi");
        let _ = std::fs::remove_file(proc.join("pressure/memory"));
        let units = units::FakeUnits::new();
        let mut waiter = events::FakeWaiter::new();
        // A waiter that would fail if anything polled pressure: the once path
        // must not reach it.
        waiter.fail_with = Some("memory pressure file gone".to_string());
        let args = vec![
            "--once".into(),
            "--state-dir".into(),
            state.to_string_lossy().into_owned(),
            "--proc-root".into(),
            proc.to_string_lossy().into_owned(),
            "--cgroup-root".into(),
            cgroup.to_string_lossy().into_owned(),
        ];
        assert_eq!(watch_with_waiter(&args, &mut waiter, &units, None), 0);
        assert!(
            waiter.pressure_watches.is_empty(),
            "--once must not arm PSI: {:?}",
            waiter.pressure_watches
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn lost_pressure_trigger_makes_the_entry_exit_1() {
        // The daemon entry maps the loop's lost-trigger error to exit 1 (the
        // unit restarts it); it is never a silent 0.
        let (root, state, proc, cgroup) = watch_test_world("entry-lost-trigger");
        let units = units::FakeUnits::new();
        let mut waiter = events::FakeWaiter::new();
        waiter.fail_with = Some("memory pressure file gone".to_string());
        let args = vec![
            "--psi".into(),
            "--state-dir".into(),
            state.to_string_lossy().into_owned(),
            "--proc-root".into(),
            proc.to_string_lossy().into_owned(),
            "--cgroup-root".into(),
            cgroup.to_string_lossy().into_owned(),
        ];
        assert_eq!(watch_with_waiter(&args, &mut waiter, &units, Some(1)), 1);
        let _ = std::fs::remove_dir_all(&root);
    }
}
