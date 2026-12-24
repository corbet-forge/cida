//! TOML executor configuration, command template expansion, and result-file outcome mapping.
//!
//! Commands that build, review, check, and land live outside `cida`: they are declared in a small
//! TOML file (`kind -> command template, timeout, outcome/exit-code mapping`). `cida` only starts
//! them, renews their lease, reads their exit status and a small JSON result file, and records the
//! resulting ledger outcome.

use crate::admit::probe::SensorSamplerConfig;
use crate::admit::DispatchAdmissionRule;
use crate::ledger::model::{
    FailureClass, ItemDetails, ItemKind, Outcome, RefusalReason, WorkItem, WorkKind, Zone,
};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

/// Global defaults for the dispatcher loop and admission sensor windowing.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct DefaultsConfig {
    /// Renewable lease TTL in seconds (default: 60).
    pub lease_ttl_secs: i64,
    /// Lease renewal cadence in seconds (default: 15).
    pub lease_renew_secs: i64,
    /// Default systemd `TasksMax` per job scope (default: 2500).
    pub tasks_max: u64,
    /// Minimum free memory headroom kept after reservations and job allowance, in MiB (default: 4096 = 4 GiB).
    pub headroom_floor_mib: u64,
    /// Memory PSI `full` percent threshold for sustained pressure veto (default: 1.0%).
    pub pressure_full_pct: f64,
    /// Swap-out rate threshold in MiB/s for sustained pressure veto (default: 10.0 MiB/s).
    pub swapout_veto_mib_per_s: f64,
    /// Consecutive windows required to sustain pressure veto (default: 2).
    pub pressure_windows: usize,
    /// Window length in seconds for pressure and paging deltas (default: 5).
    pub pressure_window_secs: u64,
    /// Seconds a fitting ready item may stay unstarted before raising an engine fault (default: 5).
    pub stall_fault_secs: i64,
    /// Fallback startup allowance in MiB when a kind has neither a measured peak nor `allowance_mib` (default: 3072).
    pub default_allowance_mib: u64,
    /// Margin applied to measured peaks, in percent (default: 120).
    pub peak_margin_percent: u64,
    /// Number of recent measured peaks kept per kind/repo (default: 10).
    pub peak_window: usize,
    /// Periodic dispatch tick interval in milliseconds (default: 1000 = once a second).
    pub tick_ms: u64,
    /// Minimum count in `reason_class_window_secs` before a growing failure reason class raises
    /// an `engine_fault` event (default: 3).
    pub reason_class_fault_threshold: usize,
    /// Rolling window in seconds for detecting a growing failure reason class (default: 300).
    pub reason_class_window_secs: i64,
    /// Wait before a transport, invalid or queued retry; it doubles each time (default: 60).
    pub retry_wait_secs: i64,
    /// Longest such wait (default: 3600).
    pub retry_wait_max_secs: i64,
    /// Repair rounds of one slice, over all paths, before it is held (default: 6).
    pub repair_rounds_max: u32,
    /// Failures to run a check at all before the item is held (default: 6).
    pub check_transport_limit: u32,
    /// How long a dispatcher stopped on purpose waits for running jobs before it leaves them to
    /// be adopted (default: 30).
    pub stop_wait_secs: u64,
    /// Time limit of a `landed` or `kept` question (default: 30).
    pub probe_timeout_secs: u64,
}

impl Default for DefaultsConfig {
    fn default() -> Self {
        DefaultsConfig {
            lease_ttl_secs: 60,
            lease_renew_secs: 15,
            tasks_max: 2500,
            headroom_floor_mib: 4096,
            pressure_full_pct: 1.0,
            swapout_veto_mib_per_s: 10.0,
            pressure_windows: 2,
            pressure_window_secs: 5,
            stall_fault_secs: 5,
            default_allowance_mib: 3072,
            peak_margin_percent: 120,
            peak_window: 10,
            tick_ms: 1000,
            reason_class_fault_threshold: 3,
            reason_class_window_secs: 300,
            retry_wait_secs: 60,
            retry_wait_max_secs: 3600,
            repair_rounds_max: 6,
            check_transport_limit: 6,
            stop_wait_secs: 30,
            probe_timeout_secs: 30,
        }
    }
}

impl DefaultsConfig {
    pub fn admission_rule(&self) -> DispatchAdmissionRule {
        DispatchAdmissionRule {
            headroom_floor_kib: self.headroom_floor_mib.saturating_mul(1024),
            ..Default::default()
        }
    }

    pub fn sampler_config(&self) -> SensorSamplerConfig {
        SensorSamplerConfig {
            window: Duration::from_secs(self.pressure_window_secs.max(1)),
            history: Duration::from_secs(60),
            pressure_windows: self.pressure_windows.max(1),
            pressure_full_pct: self.pressure_full_pct,
            swapout_veto_mib_per_s: self.swapout_veto_mib_per_s,
        }
    }
}

fn default_timeout_secs() -> u64 {
    1800
}

/// Executor declaration for one [`ItemKind`].
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct KindExecutor {
    /// Argv template executed directly without a shell; placeholders like `{repo}`, `{id}`,
    /// `{result_file}` are expanded per item.
    pub command: Vec<String>,
    /// The zones of the work this executor may take (`public`, `private`, `confidential`), taken
    /// from the slice an item belongs to. `unzoned` stands for items without one (a planner's
    /// order). None declared: it takes nothing.
    #[serde(default)]
    pub zones: Vec<String>,
    /// Execution timeout in seconds (`0` disables the timeout; default: 1800).
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    /// Initial startup memory allowance in MiB before measured peaks exist.
    #[serde(default)]
    pub allowance_mib: Option<u64>,
    /// For `order` only, and required there: the most slices its planner may add to one order.
    #[serde(default)]
    pub max_slices: Option<u32>,
    /// Optional per-kind `TasksMax` override for systemd scopes.
    #[serde(default)]
    pub tasks_max: Option<u64>,
    /// Map from exit code string (e.g. `"0"`, `"75"`, `"default"`) to a canonical outcome/reason spec.
    #[serde(default)]
    pub exit_codes: BTreeMap<String, String>,
    /// Map from executor JSON outcome names (e.g. `"clone_error"`, `"merge_conflict"`) to a
    /// canonical outcome/reason spec (e.g. `"failed:transport"`, `"refused:conflict"`).
    #[serde(default)]
    pub outcomes: BTreeMap<String, String>,
    /// Optional canonical outcome/reason spec used when the job times out.
    #[serde(default)]
    pub on_timeout: Option<String>,
    /// Landing only: asks "is `CIDA_ITEM_COMMIT_ID` contained in the target branch?"
    /// (exit 0 yes, 1 no, else unknown). The answer outranks the landing's own report.
    #[serde(default)]
    pub landed: Option<Vec<String>>,
    /// Attempt only: verifies (or creates) the ref that keeps `CIDA_ITEM_COMMIT_ID` before the
    /// attempt is recorded as passed (exit 0 kept).
    #[serde(default)]
    pub kept: Option<Vec<String>>,
    /// Check only: asks, before the check starts, for the commit of main that may be built on
    /// now (exit 0 and the full id on stdout). The check gets the answer as `CIDA_GREEN_MAIN`;
    /// it gets none where this is not set or gives no answer. Gets the forge token on stdin,
    /// as a landing does.
    #[serde(default)]
    pub green_main: Option<Vec<String>>,
}

/// The word in `zones` for an item no slice gives a zone to.
pub const UNZONED: &str = "unzoned";

impl KindExecutor {
    pub fn takes(&self, zone: Option<Zone>) -> bool {
        let word = zone.map_or(UNZONED, Zone::as_str);
        self.zones.iter().any(|z| z == word)
    }
}

/// The zone of the slice `item` is or belongs to.
pub fn item_zone(item: &WorkItem, owning_slice: Option<&WorkItem>) -> Option<Zone> {
    match &owning_slice.unwrap_or(item).details {
        ItemDetails::Slice(sd) => sd.zone,
        _ => None,
    }
}

/// Top-level TOML executor configuration file.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ExecutorConfig {
    pub defaults: DefaultsConfig,
    pub executors: BTreeMap<String, KindExecutor>,
}

/// Canonical ledger outcome/reason class target parsed from TOML mappings or result JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MappedOutcome {
    Done,
    Passed,
    Failed(FailureClass),
    TimedOut,
    Land,
    Fix,
    Invalid,
    Green,
    Red,
    Landed,
    Queued,
    Refused(RefusalReason),
    Replayed,
    Abandoned,
}

impl MappedOutcome {
    fn is_success(self) -> bool {
        use MappedOutcome as M;
        matches!(
            self,
            M::Done | M::Passed | M::Land | M::Green | M::Landed | M::Queued
        )
    }

    fn fits(self, kind: ItemKind) -> bool {
        use MappedOutcome as M;
        match kind {
            ItemKind::Order => matches!(self, M::Done | M::Abandoned),
            ItemKind::Slice => matches!(self, M::Abandoned),
            ItemKind::Attempt => {
                matches!(self, M::Passed | M::Failed(_) | M::TimedOut | M::Abandoned)
            }
            ItemKind::Review => matches!(self, M::Land | M::Fix | M::Invalid | M::Abandoned),
            ItemKind::Check => {
                matches!(self, M::Green | M::Red | M::Replayed | M::Abandoned)
            }
            ItemKind::Landing => {
                matches!(
                    self,
                    M::Landed | M::Queued | M::Refused(_) | M::Replayed | M::Abandoned
                )
            }
        }
    }

    pub fn parse(spec: &str) -> Result<MappedOutcome, String> {
        let norm = spec.trim().to_ascii_lowercase();
        match norm.as_str() {
            "done" => Ok(MappedOutcome::Done),
            "passed" => Ok(MappedOutcome::Passed),
            "failed" | "failed:build" | "build" => Ok(MappedOutcome::Failed(FailureClass::Build)),
            "failed:transport" | "transport" => Ok(MappedOutcome::Failed(FailureClass::Transport)),
            "timed_out" | "timed-out" | "timeout" => Ok(MappedOutcome::TimedOut),
            "land" => Ok(MappedOutcome::Land),
            "fix" => Ok(MappedOutcome::Fix),
            "invalid" => Ok(MappedOutcome::Invalid),
            "green" => Ok(MappedOutcome::Green),
            "red" => Ok(MappedOutcome::Red),
            "landed" => Ok(MappedOutcome::Landed),
            "queued" => Ok(MappedOutcome::Queued),
            "refused:transport" => Ok(MappedOutcome::Refused(RefusalReason::Transport)),
            "refused:conflict" => Ok(MappedOutcome::Refused(RefusalReason::Conflict)),
            "refused" | "refused:check_failed" | "refused:check-failed" => {
                Ok(MappedOutcome::Refused(RefusalReason::CheckFailed))
            }
            "refused:policy" => Ok(MappedOutcome::Refused(RefusalReason::Policy)),
            "refused:lost" => Ok(MappedOutcome::Refused(RefusalReason::Lost)),
            "refused:empty_repo" | "refused:empty-repo" => {
                Ok(MappedOutcome::Refused(RefusalReason::EmptyRepo))
            }
            "replayed" => Ok(MappedOutcome::Replayed),
            "abandoned" => Ok(MappedOutcome::Abandoned),
            other => Err(format!("unknown outcome mapping '{other}'")),
        }
    }
}

impl ExecutorConfig {
    pub fn from_toml_str(content: &str) -> Result<ExecutorConfig, String> {
        let cfg: ExecutorConfig =
            toml::from_str(content).map_err(|e| format!("invalid executors TOML: {e}"))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Load an executors file. `{config_dir}` in a command argument stands for the directory
    /// holding that file, so the file can name scripts shipped beside it without machine paths.
    pub fn load(path: &Path) -> Result<ExecutorConfig, String> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read executors file {}: {e}", path.display()))?;
        let mut cfg = Self::from_toml_str(&content)?;
        let absolute = std::path::absolute(path)
            .map_err(|e| format!("cannot resolve executors file {}: {e}", path.display()))?;
        let dir = absolute
            .parent()
            .unwrap_or(Path::new("/"))
            .to_string_lossy()
            .into_owned();
        for exec in cfg.executors.values_mut() {
            let probes = exec
                .landed
                .iter_mut()
                .chain(exec.kept.iter_mut())
                .chain(exec.green_main.iter_mut())
                .flatten();
            for arg in exec.command.iter_mut().chain(probes) {
                if arg.contains("{config_dir}") {
                    *arg = arg.replace("{config_dir}", &dir);
                }
            }
        }
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), String> {
        let d = &self.defaults;
        if d.lease_ttl_secs <= 0 {
            return Err("defaults.lease_ttl_secs must be positive".to_string());
        }
        if d.lease_renew_secs <= 0 {
            return Err("defaults.lease_renew_secs must be positive".to_string());
        }
        if !d.pressure_full_pct.is_finite() || d.pressure_full_pct < 0.0 {
            return Err("defaults.pressure_full_pct must be non-negative and finite".to_string());
        }
        if !d.swapout_veto_mib_per_s.is_finite() || d.swapout_veto_mib_per_s < 0.0 {
            return Err(
                "defaults.swapout_veto_mib_per_s must be non-negative and finite".to_string(),
            );
        }
        if d.pressure_windows == 0 {
            return Err("defaults.pressure_windows must be at least 1".to_string());
        }
        if d.pressure_window_secs == 0 {
            return Err("defaults.pressure_window_secs must be at least 1".to_string());
        }
        if d.stall_fault_secs <= 0 {
            return Err("defaults.stall_fault_secs must be positive".to_string());
        }
        if d.default_allowance_mib == 0 {
            return Err("defaults.default_allowance_mib must be positive".to_string());
        }
        if d.peak_margin_percent < 100 {
            return Err("defaults.peak_margin_percent must be at least 100".to_string());
        }
        if d.peak_window == 0 {
            return Err("defaults.peak_window must be at least 1".to_string());
        }
        if d.tick_ms < 10 {
            return Err("defaults.tick_ms must be at least 10".to_string());
        }
        if d.reason_class_fault_threshold < 2 {
            return Err("defaults.reason_class_fault_threshold must be at least 2".to_string());
        }
        if d.reason_class_window_secs <= 0 {
            return Err("defaults.reason_class_window_secs must be positive".to_string());
        }

        for (kind_name, exec) in &self.executors {
            if ItemKind::parse(kind_name).is_none() {
                return Err(format!(
                    "executors.{kind_name}: unknown work item kind (expected order, slice, attempt, review, check, landing)"
                ));
            }
            if exec.command.is_empty() || exec.command[0].trim().is_empty() {
                return Err(format!(
                    "executors.{kind_name}.command must have a non-empty program"
                ));
            }
            match (kind_name.as_str(), exec.max_slices) {
                ("order", None | Some(0)) => {
                    return Err(
                        "executors.order needs max_slices: a planner without a bound on the \
                         slices it adds can run without end"
                            .to_string(),
                    );
                }
                ("order", Some(_)) | (_, None) => {}
                (_, Some(_)) => {
                    return Err(format!(
                        "executors.{kind_name}.max_slices is for executors.order only"
                    ));
                }
            }
            if kind_name == "slice" {
                return Err(
                    "executors.slice: no result of a slice run can be recorded, so it would be \
                     started again for ever; a slice is worked by its attempt, review, check and \
                     landing"
                        .to_string(),
                );
            }
            if exec.allowance_mib == Some(0) {
                return Err(format!(
                    "executors.{kind_name}.allowance_mib must be positive when set"
                ));
            }
            for zone in &exec.zones {
                if zone != UNZONED && Zone::parse(zone).is_none() {
                    return Err(format!(
                        "executors.{kind_name}.zones: unknown zone '{zone}' (public, private, confidential, {UNZONED})"
                    ));
                }
            }
            for (code, target) in &exec.exit_codes {
                if code != "default" && code.parse::<i32>().is_err() {
                    return Err(format!(
                        "executors.{kind_name}.exit_codes.{code}: key must be an integer exit code or 'default'"
                    ));
                }
                MappedOutcome::parse(target)
                    .map_err(|e| format!("executors.{kind_name}.exit_codes.{code}: {e}"))?;
            }
            for (name, target) in &exec.outcomes {
                MappedOutcome::parse(target)
                    .map_err(|e| format!("executors.{kind_name}.outcomes.{name}: {e}"))?;
            }
            if let Some(t) = &exec.on_timeout {
                MappedOutcome::parse(t)
                    .map_err(|e| format!("executors.{kind_name}.on_timeout: {e}"))?;
            }
        }
        Ok(())
    }

    pub fn executor_for(&self, kind: ItemKind) -> Option<&KindExecutor> {
        self.executors.get(kind.as_str())
    }
}

/// Optional structured JSON written by an executor to `{result_file}`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ResultPayload {
    /// Check only: what was run, recorded as the check's suite.
    #[serde(default)]
    pub suite: Option<String>,
    pub outcome: Option<String>,
    pub class: Option<String>,
    pub refusal: Option<String>,
    pub commit_id: Option<String>,
    pub commit_ref: Option<String>,
    pub base_commit: Option<String>,
    pub builder: Option<String>,
    pub builder_maker: Option<String>,
    pub reviewer: Option<String>,
    pub reviewer_maker: Option<String>,
    pub reviewed_base: Option<String>,
    pub reviewed_tip: Option<String>,
    pub feedback: Option<String>,
    pub builder_session: Option<String>,
    pub reviewer_session: Option<String>,
    pub reason: Option<String>,
    /// With `held`: `slice` holds the whole slice, not only the item that reported it.
    pub scope: Option<String>,
    pub log: Option<String>,
    /// Landing only, with `replayed`: "yes" when every commit's change stayed what it was.
    pub identical: Option<String>,
    pub queue_ref: Option<String>,
    pub by: Option<String>,
    pub peak_kib: Option<u64>,
}

/// Build template substitution pairs for one [`WorkItem`] (and its owning slice when present).
pub fn template_vars(
    item: &WorkItem,
    owning_slice: Option<&WorkItem>,
    result_file: &Path,
) -> Vec<(&'static str, String)> {
    let mut tier = String::new();
    let mut attempt_number = String::new();
    let mut failure_streak = String::new();
    let mut base_commit = String::new();
    let mut tip_commit = String::new();
    let mut start_commit = String::new();
    let mut commit_id = String::new();
    let mut commit_ref = String::new();
    let mut builder_maker = String::new();
    let mut suite = String::new();
    let mut target_branch = String::new();
    let mut queue_ref = String::new();
    let mut attached_review = String::new();
    let mut attached_log = String::new();
    let mut title = String::new();
    let mut brief = String::new();
    let mut required_commits = String::new();
    let mut seed_empty_repo = String::from("false");
    let mut first_push = String::from("false");
    // Whether the commits are our own builders', which a moved main may have rewritten.
    let may_rewrite = match owning_slice.map(|s| &s.details) {
        Some(ItemDetails::Slice(sd)) if sd.may_rewrite => "1",
        _ => "0",
    };
    let repairs = match owning_slice.map(|s| &s.details) {
        Some(ItemDetails::Slice(sd)) => sd.repairs.clone().unwrap_or_default(),
        _ => String::new(),
    };

    if let Some(s) = owning_slice {
        if let ItemDetails::Slice(sd) = &s.details {
            title = sd.title.clone();
            brief = sd.brief.clone().unwrap_or_default();
            if let Some(bc) = &sd.base_commit {
                base_commit = bc.clone();
            }
        }
    }

    match &item.details {
        ItemDetails::Order(od) => {
            title = od.title.clone();
        }
        ItemDetails::Slice(sd) => {
            title = sd.title.clone();
            brief = sd.brief.clone().unwrap_or_default();
            base_commit = sd.base_commit.clone().unwrap_or_default();
            commit_id = sd.latest_commit.clone().unwrap_or_default();
            commit_ref = sd.latest_ref.clone().unwrap_or_default();
            tier = sd.current_tier.as_str().to_string();
            failure_streak = sd.failure_streak.to_string();
        }
        ItemDetails::Attempt(ad) => {
            // Never the slice's old base: the builder starts from the target as it is now.
            base_commit.clear();
            required_commits = ad.required_commits.join(" ");
            tier = ad.source_tier.as_str().to_string();
            attempt_number = ad.attempt_number.to_string();
            failure_streak = ad.failure_streak.to_string();
            if let Some(bc) = &ad.base_commit {
                base_commit = bc.clone();
            }
            start_commit = ad.start_commit.clone().unwrap_or_default();
            commit_id = ad.commit_id.clone().unwrap_or_default();
            commit_ref = ad.commit_ref.clone().unwrap_or_default();
            builder_maker = ad.builder_maker.clone().unwrap_or_default();
            attached_review = ad.attached_review.clone().unwrap_or_default();
            attached_log = ad.attached_log.clone().unwrap_or_default();
            seed_empty_repo = ad.seed_empty_repo.to_string();
            first_push = ad.seed_empty_repo.to_string();
        }
        ItemDetails::Review(rd) => {
            base_commit = rd.base_commit.clone();
            tip_commit = rd.tip_commit.clone();
            commit_id = rd.tip_commit.clone();
            commit_ref = rd.commit_ref.clone().unwrap_or_default();
            builder_maker = rd.builder_maker.clone().unwrap_or_default();
            first_push = rd.first_push.to_string();
        }
        ItemDetails::Check(cd) => {
            commit_id = cd.commit_id.clone();
            tip_commit = cd.commit_id.clone();
            commit_ref = cd.commit_ref.clone().unwrap_or_default();
            base_commit = cd.base_commit.clone().unwrap_or_default();
            suite = cd.suite.clone();
            first_push = cd.first_push.to_string();
        }
        ItemDetails::Landing(ld) => {
            commit_id = ld.commit_id.clone();
            tip_commit = ld.commit_id.clone();
            commit_ref = ld.commit_ref.clone().unwrap_or_default();
            base_commit = ld.base_commit.clone().unwrap_or_default();
            target_branch = ld.target_branch.clone();
            queue_ref = ld.queue_ref.clone().unwrap_or_default();
            first_push = ld.first_push.to_string();
        }
    }

    // Who may compute this, and what a model is asked to do with it. A review and a plan are
    // their own kinds of work; building is the slice's.
    let class = match &owning_slice.unwrap_or(item).details {
        ItemDetails::Slice(sd) => (sd.zone, sd.work_kind),
        _ => (None, None),
    };
    let zone = class.0.map_or("", Zone::as_str).to_string();
    let work_kind = match item.kind {
        ItemKind::Review => Some(WorkKind::CodeReview),
        ItemKind::Order => Some(WorkKind::Planning),
        _ => class.1,
    };
    let work_kind = work_kind.map_or("", WorkKind::as_str).to_string();

    vec![
        ("id", item.id.clone()),
        ("kind", item.kind.as_str().to_string()),
        ("repo", item.repo.clone()),
        ("order_id", item.order_id.clone().unwrap_or_default()),
        ("slice_id", item.slice_id.clone().unwrap_or_default()),
        ("parent_id", item.parent_id.clone().unwrap_or_default()),
        ("result_file", result_file.to_string_lossy().into_owned()),
        ("tier", tier),
        ("attempt_number", attempt_number),
        ("failure_streak", failure_streak),
        ("base_commit", base_commit),
        ("tip_commit", tip_commit),
        ("start_commit", start_commit),
        ("required_commits", required_commits),
        ("zone", zone),
        ("work_kind", work_kind),
        ("commit_id", commit_id),
        ("commit_ref", commit_ref),
        ("builder_maker", builder_maker),
        ("suite", suite),
        ("target_branch", target_branch),
        ("queue_ref", queue_ref),
        ("attached_review", attached_review),
        ("attached_log", attached_log),
        ("title", title),
        ("brief", brief),
        ("seed_empty_repo", seed_empty_repo),
        ("first_push", first_push),
        ("may_rewrite", may_rewrite.to_string()),
        ("repairs", repairs),
    ]
}

/// Expand `{placeholder}` tokens in each argument of `template` without invoking a shell.
pub fn expand_command(
    template: &[String],
    item: &WorkItem,
    owning_slice: Option<&WorkItem>,
    result_file: &Path,
) -> Vec<String> {
    let vars = template_vars(item, owning_slice, result_file);
    template
        .iter()
        .map(|arg| {
            let mut out = arg.clone();
            for (k, v) in &vars {
                let pat = format!("{{{k}}}");
                if out.contains(&pat) {
                    out = out.replace(&pat, v);
                }
            }
            out
        })
        .collect()
}

/// Environment variables exported to every executed command (`CIDA_ITEM_*` and `CIDA_RESULT_FILE`).
pub fn item_env_vars(
    item: &WorkItem,
    owning_slice: Option<&WorkItem>,
    result_file: &Path,
    ledger_dir: &Path,
) -> Vec<(String, String)> {
    let mut env = Vec::new();
    for (k, v) in template_vars(item, owning_slice, result_file) {
        if k == "result_file" {
            env.push(("CIDA_RESULT_FILE".to_string(), v));
        } else {
            env.push((format!("CIDA_ITEM_{}", k.to_ascii_uppercase()), v));
        }
    }
    env.push((
        "CIDA_LEDGER_DIR".to_string(),
        ledger_dir.to_string_lossy().into_owned(),
    ));
    env
}

/// Read an optional JSON result file written by an executor. Missing file returns `Ok(None)`;
/// malformed JSON returns `Err`.
pub fn read_result_file(path: &Path) -> Result<Option<ResultPayload>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read result file {}: {e}", path.display()))?;
    if raw.trim().is_empty() {
        return Ok(None);
    }
    serde_json::from_str::<ResultPayload>(&raw)
        .map(Some)
        .map_err(|e| format!("invalid JSON in result file {}: {e}", path.display()))
}

/// The outcome a result file's word names, after the executor's own `outcomes` table.
fn word_outcome(
    exec: &KindExecutor,
    raw: &str,
    payload: Option<&ResultPayload>,
) -> Option<MappedOutcome> {
    let target = exec.outcomes.get(raw).map(String::as_str).unwrap_or(raw);
    // Also `outcome = "failed"` + `class` and `outcome = "refused"` + `refusal`.
    match target.trim().to_ascii_lowercase().as_str() {
        "failed" => Some(MappedOutcome::Failed(
            payload
                .and_then(|p| p.class.as_deref())
                .and_then(FailureClass::parse)
                .unwrap_or(FailureClass::Build),
        )),
        "refused" => Some(MappedOutcome::Refused(
            payload
                .and_then(|p| p.refusal.as_deref())
                .and_then(RefusalReason::parse)
                .unwrap_or(RefusalReason::CheckFailed),
        )),
        _ => MappedOutcome::parse(target).ok(),
    }
}

fn default_exit_mapping(kind: ItemKind, exit_code: i32) -> MappedOutcome {
    match kind {
        ItemKind::Order => {
            if exit_code == 0 {
                MappedOutcome::Done
            } else {
                MappedOutcome::Failed(FailureClass::Build)
            }
        }
        ItemKind::Slice => {
            if exit_code == 0 {
                MappedOutcome::Landed
            } else {
                MappedOutcome::Failed(FailureClass::Build)
            }
        }
        ItemKind::Attempt => match exit_code {
            0 => MappedOutcome::Passed,
            75 => MappedOutcome::Failed(FailureClass::Transport),
            124 => MappedOutcome::TimedOut,
            _ => MappedOutcome::Failed(FailureClass::Build),
        },
        ItemKind::Review => match exit_code {
            0 => MappedOutcome::Land,
            2 => MappedOutcome::Fix,
            _ => MappedOutcome::Invalid,
        },
        ItemKind::Check => {
            if exit_code == 0 {
                MappedOutcome::Green
            } else {
                MappedOutcome::Red
            }
        }
        ItemKind::Landing => match exit_code {
            0 => MappedOutcome::Landed,
            10 => MappedOutcome::Queued,
            75 => MappedOutcome::Refused(RefusalReason::Transport),
            20 => MappedOutcome::Refused(RefusalReason::Conflict),
            21 => MappedOutcome::Refused(RefusalReason::CheckFailed),
            22 => MappedOutcome::Refused(RefusalReason::Policy),
            23 => MappedOutcome::Refused(RefusalReason::EmptyRepo),
            _ => MappedOutcome::Refused(RefusalReason::CheckFailed),
        },
    }
}

fn default_timeout_mapping(kind: ItemKind) -> MappedOutcome {
    match kind {
        ItemKind::Attempt => MappedOutcome::TimedOut,
        ItemKind::Review => MappedOutcome::Invalid,
        ItemKind::Check => MappedOutcome::Red,
        ItemKind::Landing => MappedOutcome::Refused(RefusalReason::Transport),
        ItemKind::Order | ItemKind::Slice => MappedOutcome::TimedOut,
    }
}

/// Resolve an executor run (timeout flag, exit code, optional JSON result file) into a concrete
/// ledger [`Outcome`].
pub fn resolve_execution_outcome(
    item: &WorkItem,
    exec: &KindExecutor,
    exit_code: i32,
    timed_out: bool,
    payload: Option<&ResultPayload>,
    measured_peak_kib: Option<u64>,
) -> Result<Outcome, String> {
    let mut unknown_word = None;
    // A complete, valid result counts first, then the exit status, and only then the limit: a job
    // that said what it found and was then stopped over its clean-up has still found it.
    let said = payload
        .and_then(|p| p.outcome.as_deref())
        .and_then(|raw| word_outcome(exec, raw, payload))
        .filter(|m| m.fits(item.kind));
    let over_limit = timed_out && said.is_none() && exit_code != 0;
    let mapped = if let (true, Some(word)) = (timed_out, said) {
        word
    } else if over_limit {
        match &exec.on_timeout {
            Some(spec) => MappedOutcome::parse(spec)?,
            None => default_timeout_mapping(item.kind),
        }
    } else {
        let code_key = exit_code.to_string();
        let by_code = match exec
            .exit_codes
            .get(&code_key)
            .or_else(|| exec.exit_codes.get("default"))
        {
            Some(spec) => MappedOutcome::parse(spec)?,
            None => default_exit_mapping(item.kind, exit_code),
        };
        match payload.and_then(|p| p.outcome.as_deref()) {
            None => by_code,
            Some(raw) => {
                let word = word_outcome(exec, raw, payload)
                    .filter(|m| m.fits(item.kind))
                    .unwrap_or_else(|| {
                        unknown_word = Some(format!("unknown outcome word '{raw}'"));
                        match item.kind {
                            ItemKind::Review => MappedOutcome::Invalid,
                            ItemKind::Check => MappedOutcome::Red,
                            ItemKind::Landing => MappedOutcome::Refused(RefusalReason::Transport),
                            _ => MappedOutcome::Failed(FailureClass::Build),
                        }
                    });
                // A success needs the word and exit status 0: a process that died is not
                // believed. A failing status that names a success counts as a plain failure.
                if exit_code != 0 && word.is_success() {
                    if by_code.is_success() {
                        default_exit_mapping(item.kind, 1)
                    } else {
                        by_code
                    }
                } else {
                    word
                }
            }
        }
    };

    let reason_text = || -> String {
        if let Some(word) = &unknown_word {
            word.clone()
        } else if over_limit {
            format!("timed out after {}s", exec.timeout_secs)
        } else {
            payload
                .and_then(|p| p.reason.clone().or_else(|| p.log.clone()))
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("executor exited with status {exit_code}"))
        }
    };

    match (item.kind, mapped) {
        (ItemKind::Order, MappedOutcome::Done) => Ok(Outcome::Done),
        (_, MappedOutcome::Abandoned) => Ok(Outcome::Abandoned {
            reason: reason_text(),
            by: payload
                .and_then(|p| p.by.clone())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "executor".to_string()),
        }),
        (ItemKind::Attempt, MappedOutcome::Passed) => {
            let commit_id = payload
                .and_then(|p| p.commit_id.clone())
                .filter(|s| !s.trim().is_empty());
            match commit_id {
                Some(cid) => Ok(Outcome::Passed {
                    commit_id: cid,
                    commit_ref: payload
                        .and_then(|p| p.commit_ref.clone())
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| format!("refs/cida/attempts/{}", item.id)),
                    base_commit: payload
                        .and_then(|p| p.base_commit.clone())
                        .filter(|s| !s.trim().is_empty()),
                    builder: payload.and_then(|p| p.builder.clone()),
                    builder_maker: payload.and_then(|p| p.builder_maker.clone()),
                    builder_session: payload
                        .and_then(|p| p.builder_session.clone())
                        .filter(|s| !s.trim().is_empty()),
                    peak_kib: measured_peak_kib.or_else(|| payload.and_then(|p| p.peak_kib)),
                }),
                None => Ok(Outcome::Failed {
                    class: FailureClass::Build,
                    reason: "executor reported passed without commit_id in result file".to_string(),
                }),
            }
        }
        (ItemKind::Attempt, MappedOutcome::Failed(class)) => Ok(Outcome::Failed {
            class,
            reason: reason_text(),
        }),
        (ItemKind::Attempt, MappedOutcome::TimedOut) => Ok(Outcome::TimedOut {
            reason: reason_text(),
        }),
        (ItemKind::Review, MappedOutcome::Land) => {
            let reviewer = payload
                .and_then(|p| p.reviewer.clone())
                .filter(|s| !s.trim().is_empty());
            let reviewer_maker = payload
                .and_then(|p| p.reviewer_maker.clone())
                .filter(|s| !s.trim().is_empty());
            let reviewed_base = payload
                .and_then(|p| p.reviewed_base.clone())
                .filter(|s| !s.trim().is_empty());
            let reviewed_tip = payload
                .and_then(|p| p.reviewed_tip.clone())
                .filter(|s| !s.trim().is_empty());
            match (reviewer, reviewer_maker, reviewed_base, reviewed_tip) {
                (Some(r), Some(rm), Some(rb), Some(rt)) => Ok(Outcome::Land {
                    reviewer: r,
                    reviewer_kind: Default::default(),
                    reviewer_maker: rm,
                    reviewed_base: rb,
                    reviewed_tip: rt,
                    reviewer_session: payload.and_then(|p| p.reviewer_session.clone()),
                }),
                _ => Ok(Outcome::Invalid {
                    reason: "review land missing reviewer, reviewer_maker, reviewed_base, or reviewed_tip"
                        .to_string(),
                }),
            }
        }
        (ItemKind::Review, MappedOutcome::Fix) => {
            let reviewer = payload
                .and_then(|p| p.reviewer.clone())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "reviewer".to_string());
            let reviewer_maker = payload
                .and_then(|p| p.reviewer_maker.clone())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "unknown".to_string());
            let feedback = payload
                .and_then(|p| p.feedback.clone().or_else(|| p.reason.clone()))
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(reason_text);
            // The ledger refuses a verdict that names another range, or none.
            Ok(Outcome::Fix {
                reviewer,
                reviewer_kind: Default::default(),
                reviewer_maker,
                feedback,
                reviewed_base: payload
                    .and_then(|p| p.reviewed_base.clone())
                    .unwrap_or_default(),
                reviewed_tip: payload
                    .and_then(|p| p.reviewed_tip.clone())
                    .unwrap_or_default(),
                reviewer_session: payload.and_then(|p| p.reviewer_session.clone()),
            })
        }
        (ItemKind::Review, _) => Ok(Outcome::Invalid {
            reason: reason_text(),
        }),
        (ItemKind::Check, MappedOutcome::Green) => Ok(Outcome::Green),
        (ItemKind::Check | ItemKind::Landing, MappedOutcome::Replayed) => {
            let given = |v: Option<&String>| v.filter(|s| !s.trim().is_empty()).cloned();
            match (
                given(payload.and_then(|p| p.base_commit.as_ref())),
                given(payload.and_then(|p| p.commit_id.as_ref())),
            ) {
                (Some(base_commit), Some(commit_id)) => Ok(Outcome::Replayed {
                    base_commit,
                    commit_id,
                    identical: payload.and_then(|p| p.identical.as_deref()) == Some("yes"),
                }),
                _ => {
                    let why = "replayed without base_commit or commit_id".to_string();
                    Ok(if item.kind == ItemKind::Check {
                        Outcome::Red { log: why }
                    } else {
                        Outcome::Refused {
                            reason: RefusalReason::Conflict,
                            log: why,
                        }
                    })
                }
            }
        }
        (ItemKind::Check, _) => Ok(Outcome::Red { log: reason_text() }),
        (ItemKind::Landing, MappedOutcome::Landed) => {
            let fallback_cid = match &item.details {
                ItemDetails::Landing(ld) => Some(ld.commit_id.clone()),
                _ => None,
            };
            let commit_id = payload
                .and_then(|p| p.commit_id.clone())
                .filter(|s| !s.trim().is_empty())
                .or(fallback_cid)
                .ok_or_else(|| "landing landed missing commit_id".to_string())?;
            Ok(Outcome::Landed { commit_id })
        }
        (ItemKind::Landing, MappedOutcome::Queued) => {
            let queue_ref = payload
                .and_then(|p| p.queue_ref.clone())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("queue/{}", item.id));
            Ok(Outcome::Queued { queue_ref })
        }
        (ItemKind::Landing, MappedOutcome::Refused(reason)) => Ok(Outcome::Refused {
            reason,
            log: reason_text(),
        }),
        (ItemKind::Landing, _) => Ok(Outcome::Refused {
            reason: RefusalReason::CheckFailed,
            log: reason_text(),
        }),
        (kind, other) => Err(format!(
            "mapped outcome {other:?} is not valid for item kind '{kind}'"
        )),
    }
}
