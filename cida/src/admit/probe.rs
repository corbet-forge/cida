//! Reading the memory facts the gate decides on: `/proc` snapshots and the caller's cgroup.
//!
//! The gate fails closed on the two inputs it cannot do without (`MemAvailable` and the memory
//! pressure file): [`Probe::snapshot`] then returns `unreadable: <what>`. A missing ARC file or a
//! missing refault counter is not an error; that input simply counts as absent. Nothing here
//! spawns a process: files are read, the refault rate waits between two reads of one counter.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// One reading of everything the decision needs. All memory values are in KiB.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    /// `MemAvailable` from `/proc/meminfo`, in KiB.
    pub mem_available: u64,
    /// ZFS ARC size in KiB; `None` when the ARC stats file is absent.
    pub arc_size: Option<u64>,
    /// ZFS ARC floor (`c_min`) in KiB; `None` when the ARC stats file is absent.
    pub arc_c_min: Option<u64>,
    /// Memory pressure, `some` line of `/proc/pressure/memory`, `avg10` in percent.
    pub psi_some_avg10: f64,
    /// Memory pressure, `some` line of `/proc/pressure/memory`, `avg60` in percent.
    pub psi_some_avg60: f64,
    /// Memory pressure, `full` line of `/proc/pressure/memory`, `avg10` in percent.
    /// `0.0` when the kernel has no `full` line.
    pub psi_full_avg10: f64,
    /// Memory pressure, `full` line of `/proc/pressure/memory`, `avg60` in percent.
    /// `0.0` when the kernel has no `full` line.
    pub psi_full_avg60: f64,
    /// Working-set refaults of file pages per second; `None` when the counter is absent.
    pub refaults_per_s: Option<f64>,
    /// Anonymous working-set refaults per second, from `workingset_refault_anon`;
    /// `None` when that counter is absent (never the file counter).
    pub refault_anon_per_s: Option<f64>,
    /// Swap-outs (`pswpout`) per second; `None` when there is no rate: on the first
    /// call of a rolling probe, when the counter is absent, or on a reset. Swap
    /// usage itself is never read.
    pub swapout_per_s: Option<f64>,
    /// Swap-ins (`pswpin`, pages read back from swap) per second; `None` exactly
    /// like `swapout_per_s`. Swap usage itself is never read.
    pub swapin_per_s: Option<f64>,
    /// `memory.current` in KiB of the tightest cgroup level on the way from the caller to the
    /// root (see [`Snapshot::caller_limit`]); the caller's own when no level has a limit.
    /// `None` when it cannot be read.
    pub caller_current: Option<u64>,
    /// The limit in KiB of that tightest level: the smaller of its `memory.max` and
    /// `memory.high` when numeric. `None` means no level on the way to the root has a numeric
    /// limit (`max`, or the files are absent).
    pub caller_limit: Option<u64>,
    /// The caller's cgroup path as written in `/proc/self/cgroup` (or given by `--cgroup`).
    pub caller_cgroup_path: Option<String>,
}

impl Snapshot {
    /// The reclaimable ARC: `arc_size - arc_c_min`, saturating; 0 when the ARC is absent.
    pub fn arc_reclaimable(&self) -> u64 {
        match (self.arc_size, self.arc_c_min) {
            (Some(size), Some(floor)) => size.saturating_sub(floor),
            _ => 0,
        }
    }

    /// Whether the ARC stats were available at all.
    pub fn arc_available(&self) -> bool {
        self.arc_size.is_some() && self.arc_c_min.is_some()
    }
}

/// Where a snapshot comes from. The real probe reads `/proc` and sleeps between the two refault
/// reads; a fake (tests) hands back a stored snapshot and never sleeps.
pub trait Probe {
    fn snapshot(&self, window: Duration) -> Result<Snapshot, String>;
}

/// The real probe: files under `proc_root` and `cgroup_root`, so tests can point it at a temp
/// directory with fake files instead of the machine's `/proc`.
#[derive(Debug, Clone)]
pub struct ProcProbe {
    pub proc_root: PathBuf,
    pub cgroup_root: PathBuf,
    /// The caller's cgroup as given by `--cgroup`: a cgroup directory, or a cgroupfs path
    /// (relative, or absolute such as `/user.slice/...`) resolved under `cgroup_root`.
    pub cgroup_path: Option<PathBuf>,
}

impl ProcProbe {
    pub fn new(proc_root: impl Into<PathBuf>, cgroup_root: impl Into<PathBuf>) -> Self {
        ProcProbe {
            proc_root: proc_root.into(),
            cgroup_root: cgroup_root.into(),
            cgroup_path: None,
        }
    }
}

/// A fake probe: always the same snapshot, never sleeps between refault reads.
#[derive(Debug, Clone)]
pub struct FixedProbe {
    pub snapshot: Snapshot,
}

impl Probe for FixedProbe {
    fn snapshot(&self, _window: Duration) -> Result<Snapshot, String> {
        Ok(self.snapshot.clone())
    }
}

/// `MemAvailable` (KiB) from `meminfo` content; `None` when the line is missing or unparsable.
pub fn parse_meminfo(content: &str) -> Option<u64> {
    for line in content.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() == Some("MemAvailable:") {
            return fields.next().and_then(|v| v.parse::<u64>().ok());
        }
    }
    None
}

/// `MemTotal` (KiB) from `meminfo` content; `None` when the line is missing or unparsable.
pub fn parse_mem_total(content: &str) -> Option<u64> {
    content.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        (fields.next() == Some("MemTotal:")).then(|| fields.next()?.parse().ok())?
    })
}

/// `(size, c_min)` in KiB from ARC stats content; each is `None` when its line is missing or
/// has fewer than three fields. The real file starts with two header lines and then has three
/// columns `name type data`, the value being the third field in bytes.
pub fn parse_arcstats(content: &str) -> (Option<u64>, Option<u64>) {
    let (mut size, mut c_min) = (None, None);
    for line in content.lines() {
        let mut fields = line.split_whitespace();
        match fields.next() {
            Some("size") => {
                fields.next();
                size = fields
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .map(bytes_to_kib);
            }
            Some("c_min") => {
                fields.next();
                c_min = fields
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .map(bytes_to_kib);
            }
            _ => {}
        }
    }
    (size, c_min)
}

/// `(avg10, avg60)` of the `some` line from pressure content, in percent.
pub fn parse_psi(content: &str) -> Option<(f64, f64)> {
    for line in content.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() != Some("some") {
            continue;
        }
        let (mut avg10, mut avg60) = (None, None);
        for field in fields {
            if let Some(v) = field.strip_prefix("avg10=") {
                avg10 = v.parse::<f64>().ok();
            } else if let Some(v) = field.strip_prefix("avg60=") {
                avg60 = v.parse::<f64>().ok();
            }
        }
        return match (avg10, avg60) {
            (Some(a10), Some(a60)) if a10.is_finite() && a60.is_finite() => Some((a10, a60)),
            _ => None,
        };
    }
    None
}

/// `(avg10, avg60)` of the `full` line from pressure content, in percent; same
/// strictness as [`parse_psi`]. `None` when the line is absent or unparsable.
pub fn parse_psi_full(content: &str) -> Option<(f64, f64)> {
    for line in content.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() != Some("full") {
            continue;
        }
        let (mut avg10, mut avg60) = (None, None);
        for field in fields {
            if let Some(v) = field.strip_prefix("avg10=") {
                avg10 = v.parse::<f64>().ok();
            } else if let Some(v) = field.strip_prefix("avg60=") {
                avg60 = v.parse::<f64>().ok();
            }
        }
        return match (avg10, avg60) {
            (Some(a10), Some(a60)) if a10.is_finite() && a60.is_finite() => Some((a10, a60)),
            _ => None,
        };
    }
    None
}

/// The swap-out counter (`pswpout`) from `vmstat` content; `None` when absent or unparsable.
pub fn parse_vmstat_pswpout(content: &str) -> Option<u64> {
    for line in content.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() == Some("pswpout") {
            return fields.next().and_then(|v| v.parse::<u64>().ok());
        }
    }
    None
}

/// The swap-in counter (`pswpin`) from `vmstat` content; `None` when absent or unparsable.
pub fn parse_vmstat_pswpin(content: &str) -> Option<u64> {
    for line in content.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() == Some("pswpin") {
            return fields.next().and_then(|v| v.parse::<u64>().ok());
        }
    }
    None
}

/// The anonymous working-set refault counter from `vmstat` content; `None` when
/// absent or unparsable. Never falls back to the file counter.
pub fn parse_vmstat_refault_anon(content: &str) -> Option<u64> {
    for line in content.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() == Some("workingset_refault_anon") {
            return fields.next().and_then(|v| v.parse::<u64>().ok());
        }
    }
    None
}

/// A rate from two counter readings `elapsed` apart: `None` when either reading is absent,
/// the second is smaller than the first (a counter reset), or no time passed.
fn counter_rate(previous: Option<u64>, current: Option<u64>, elapsed: Duration) -> Option<f64> {
    match (previous, current) {
        (Some(a), Some(b)) if b >= a => {
            let secs = elapsed.as_secs_f64();
            if secs > 0.0 {
                Some((b - a) as f64 / secs)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// The working-set refault counter from `vmstat` content: `workingset_refault_file` when the
/// kernel has it, else the older `workingset_refault`.
pub fn parse_vmstat_refaults(content: &str) -> Option<u64> {
    let (mut file, mut plain) = (None, None);
    for line in content.lines() {
        let mut fields = line.split_whitespace();
        match fields.next() {
            Some("workingset_refault_file") => {
                file = fields.next().and_then(|v| v.parse::<u64>().ok())
            }
            Some("workingset_refault") => plain = fields.next().and_then(|v| v.parse::<u64>().ok()),
            _ => {}
        }
    }
    file.or(plain)
}

/// The cgroup path of the caller from `/proc/self/cgroup` content: the path of the `0::<path>`
/// line (cgroup v2). `None` when there is no such line.
pub fn parse_proc_self_cgroup(content: &str) -> Option<String> {
    for line in content.lines() {
        let mut parts = line.splitn(3, ':');
        if parts.next() == Some("0") && parts.next() == Some("") {
            let path = parts.next().unwrap_or("").trim();
            if !path.is_empty() {
                return Some(path.to_string());
            }
        }
    }
    None
}

/// A cgroup memory value: `max` (or anything unparsable, or a missing file) is no limit.
fn parse_limit_value(content: &str) -> Option<u64> {
    let text = content.trim();
    if text == "max" || text.is_empty() {
        return None;
    }
    text.parse::<u64>().ok().map(bytes_to_kib)
}

/// cgroup v2 files count bytes; the rest of the gate counts KiB.
fn bytes_to_kib(bytes: u64) -> u64 {
    bytes / 1024
}

fn read_string(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

/// The cgroup directory to read the caller's usage from: the `--cgroup` override when given
/// (an existing directory is used as it is; a cgroupfs path is resolved under `cgroup_root`),
/// else the path in `/proc/self/cgroup` under `cgroup_root`.
fn caller_cgroup_dir(
    proc_root: &Path,
    cgroup_root: &Path,
    override_path: Option<&Path>,
) -> Option<(PathBuf, String)> {
    if let Some(path) = override_path {
        let shown = path.to_string_lossy().into_owned();
        if path.exists() {
            return Some((path.to_path_buf(), shown));
        }
        // A cgroupfs absolute path such as /sys/fs/cgroup/user.slice/x, named under a fake root.
        if let Ok(rest) = path.strip_prefix("/sys/fs/cgroup") {
            let dir = cgroup_root.join(rest);
            if dir.exists() {
                return Some((dir, shown));
            }
        }
        let rel = path.strip_prefix("/").unwrap_or(path);
        let dir = cgroup_root.join(rel);
        if dir.exists() {
            return Some((dir, shown));
        }
        // Nothing exists: read from the resolved path anyway, every value will be absent.
        let dir = path
            .strip_prefix("/sys/fs/cgroup")
            .map(|rest| cgroup_root.join(rest))
            .unwrap_or(dir);
        return Some((dir, shown));
    }
    let content = read_string(&proc_root.join("self").join("cgroup"))?;
    let rel = parse_proc_self_cgroup(&content)?;
    let stripped = rel.strip_prefix('/').unwrap_or(rel.as_str());
    Some((cgroup_root.join(stripped), rel))
}

/// `(current, limit)` for one cgroup directory: `current` from `memory.current` in KiB, and
/// `limit` the smaller numeric of `memory.max` / `memory.high` in KiB (`None` when neither is
/// numeric).
fn cgroup_level(dir: &Path) -> (Option<u64>, Option<u64>) {
    let current = read_string(&dir.join("memory.current"))
        .and_then(|c| c.trim().parse::<u64>().ok())
        .map(bytes_to_kib);
    let max = read_string(&dir.join("memory.max")).and_then(|c| parse_limit_value(&c));
    let high = read_string(&dir.join("memory.high")).and_then(|c| parse_limit_value(&c));
    let limit = match (max, high) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    (current, limit)
}

/// The caller's `(current, limit)` room: bounded by every cgroup on the way to the root, not
/// only its own. For the caller's directory and each ancestor up to (excluding) the cgroup
/// root, take the level with the smallest room (`limit - current`, with a missing current
/// counting as a room below any measured one so a limit we cannot measure fails closed);
/// a level with no numeric limit is ignored. When no level has a limit, the caller's own
/// `(current, None)` is returned.
type LevelPair = (Option<u64>, Option<u64>);

fn caller_room(dir: &Path, cgroup_root: &Path) -> LevelPair {
    let own = cgroup_level(dir);
    // (current, limit-with-room-as-i128-for-comparison): a missing current with a limit ranks
    // below every measured room, so it wins and `decide` fails closed on it.
    let mut best: Option<(LevelPair, i128)> = None;
    let mut level_dir: Option<PathBuf> = Some(dir.to_path_buf());
    while let Some(level) = level_dir {
        if level != *cgroup_root {
            let (current, limit) = cgroup_level(&level);
            if let Some(limit) = limit {
                let room: i128 = match current {
                    Some(c) => limit as i128 - c as i128,
                    None => i128::MIN,
                };
                let better = match &best {
                    None => true,
                    Some((_, best_room)) => room < *best_room,
                };
                if better {
                    best = Some(((current, Some(limit)), room));
                }
            }
        }
        // Walk up only inside the cgroup tree: stop at the cgroup root (never above it, so a
        // `--cgroup` directory outside the root counts only its own level).
        let parent = level.parent().map(Path::to_path_buf);
        level_dir = match parent {
            Some(p) if p != *cgroup_root && level.starts_with(cgroup_root) => Some(p),
            _ => None,
        };
    }
    match best {
        Some((pair, _)) => pair,
        None => own,
    }
}

/// Everything except the two counter rates, read in one pass. Fails closed (`Err`) on
/// unreadable `MemAvailable` or memory pressure, exactly as [`ProcProbe`] always did.
struct BaseReading {
    mem_available: u64,
    arc_size: Option<u64>,
    arc_c_min: Option<u64>,
    psi_some_avg10: f64,
    psi_some_avg60: f64,
    psi_full_avg10: f64,
    psi_full_avg60: f64,
    refaults: Option<u64>,
    refault_anon: Option<u64>,
    pswpout: Option<u64>,
    pswpin: Option<u64>,
    caller_current: Option<u64>,
    caller_limit: Option<u64>,
    caller_cgroup_path: Option<String>,
}

fn read_base(
    proc_root: &Path,
    cgroup_root: &Path,
    cgroup_path: Option<&Path>,
) -> Result<BaseReading, String> {
    let mem_available = read_string(&proc_root.join("meminfo")).and_then(|c| parse_meminfo(&c));
    let Some(mem_available) = mem_available else {
        return Err("unreadable: MemAvailable".to_string());
    };
    let pressure_content = read_string(&proc_root.join("pressure").join("memory"));
    let pressure = pressure_content.as_deref().and_then(parse_psi);
    let Some((psi_some_avg10, psi_some_avg60)) = pressure else {
        return Err("unreadable: memory pressure".to_string());
    };
    // A missing or garbled `full` line while `some` parsed reports 0.0, 0.0:
    // a kernel without a `full` line stalls nobody.
    let (psi_full_avg10, psi_full_avg60) = pressure_content
        .as_deref()
        .and_then(parse_psi_full)
        .unwrap_or((0.0, 0.0));
    let (arc_size, arc_c_min) = match read_string(&proc_root.join("spl/kstat/zfs/arcstats")) {
        Some(c) => parse_arcstats(&c),
        None => (None, None),
    };
    let vmstat = read_string(&proc_root.join("vmstat"));
    let (caller_current, caller_limit, caller_path) =
        match caller_cgroup_dir(proc_root, cgroup_root, cgroup_path) {
            Some((dir, shown)) => {
                let (current, limit) = caller_room(&dir, cgroup_root);
                (current, limit, Some(shown))
            }
            None => (None, None, None),
        };
    Ok(BaseReading {
        mem_available,
        arc_size,
        arc_c_min,
        psi_some_avg10,
        psi_some_avg60,
        psi_full_avg10,
        psi_full_avg60,
        refaults: vmstat.as_deref().and_then(parse_vmstat_refaults),
        refault_anon: vmstat.as_deref().and_then(parse_vmstat_refault_anon),
        pswpout: vmstat.as_deref().and_then(parse_vmstat_pswpout),
        pswpin: vmstat.as_deref().and_then(parse_vmstat_pswpin),
        caller_current,
        caller_limit,
        caller_cgroup_path: caller_path,
    })
}

fn base_snapshot(
    base: &BaseReading,
    refaults_per_s: Option<f64>,
    refault_anon_per_s: Option<f64>,
    swapout_per_s: Option<f64>,
    swapin_per_s: Option<f64>,
) -> Snapshot {
    Snapshot {
        mem_available: base.mem_available,
        arc_size: base.arc_size,
        arc_c_min: base.arc_c_min,
        psi_some_avg10: base.psi_some_avg10,
        psi_some_avg60: base.psi_some_avg60,
        psi_full_avg10: base.psi_full_avg10,
        psi_full_avg60: base.psi_full_avg60,
        refaults_per_s,
        refault_anon_per_s,
        swapout_per_s,
        swapin_per_s,
        caller_current: base.caller_current,
        caller_limit: base.caller_limit,
        caller_cgroup_path: base.caller_cgroup_path.clone(),
    }
}

impl Probe for ProcProbe {
    fn snapshot(&self, window: Duration) -> Result<Snapshot, String> {
        let first = read_base(
            &self.proc_root,
            &self.cgroup_root,
            self.cgroup_path.as_deref(),
        )?;
        // Two reads of the counters, `window` apart; the rates are deltas over that
        // time, exactly as before. A zero window reads the same values twice, a refault
        // rate of 0 and no swap-out or swap-in rate. With a real window a counter
        // reset gives `None` (via `counter_rate`), never a fabricated 0.0.
        let vmstat_path = self.proc_root.join("vmstat");
        let (second_refaults, second_refault_anon, second_pswpout, second_pswpin) =
            if window.is_zero() {
                (
                    first.refaults,
                    first.refault_anon,
                    first.pswpout,
                    first.pswpin,
                )
            } else {
                std::thread::sleep(window);
                let vmstat = read_string(&vmstat_path);
                (
                    vmstat.as_deref().and_then(parse_vmstat_refaults),
                    vmstat.as_deref().and_then(parse_vmstat_refault_anon),
                    vmstat.as_deref().and_then(parse_vmstat_pswpout),
                    vmstat.as_deref().and_then(parse_vmstat_pswpin),
                )
            };
        let refaults_per_s = match (first.refaults, second_refaults) {
            (Some(a), Some(b)) => {
                let secs = window.as_secs_f64();
                if secs > 0.0 {
                    Some(b.saturating_sub(a) as f64 / secs)
                } else {
                    Some(0.0)
                }
            }
            _ => None,
        };
        let refault_anon_per_s = if window.is_zero() {
            first.refault_anon.map(|_| 0.0)
        } else {
            counter_rate(first.refault_anon, second_refault_anon, window)
        };
        let swapout_per_s = if window.is_zero() {
            None
        } else {
            counter_rate(first.pswpout, second_pswpout, window)
        };
        let swapin_per_s = if window.is_zero() {
            None
        } else {
            counter_rate(first.pswpin, second_pswpin, window)
        };
        Ok(base_snapshot(
            &first,
            refaults_per_s,
            refault_anon_per_s,
            swapout_per_s,
            swapin_per_s,
        ))
    }
}

/// A probe for a long-lived caller: it keeps the previous counters and the time of the
/// previous call, and each [`Probe::snapshot`] returns the refault rate since the last
/// call WITHOUT sleeping. The first call has no rate (`refaults_per_s`,
/// `refault_anon_per_s`, `swapout_per_s` and `swapin_per_s` are `None`, as when a
/// counter is absent); a counter reset (a smaller value) also gives no rate instead
/// of a negative one. Rates are per counter: each is `None` until both readings exist.
/// Calls closer together than [`RollingProbe::min_interval`] do not recompute a rate
/// over a few milliseconds: the previous counters are kept and the last rate is
/// returned, so the next call at or after the interval measures over the whole span
/// since the kept reading. The default interval is one second, the default refault
/// window; set `min_interval` to [`Duration::ZERO`] for the raw behaviour.
/// The `now` seam injects the clock; the production constructor uses [`Instant::now`].
struct PreviousReading {
    refaults: Option<u64>,
    refault_anon: Option<u64>,
    pswpout: Option<u64>,
    pswpin: Option<u64>,
    at: Instant,
    refaults_per_s: Option<f64>,
    refault_anon_per_s: Option<f64>,
    swapout_per_s: Option<f64>,
    swapin_per_s: Option<f64>,
}

type Clock = Box<dyn Fn() -> Instant + Send + Sync>;

pub struct RollingProbe {
    pub proc_root: PathBuf,
    pub cgroup_root: PathBuf,
    pub cgroup_path: Option<PathBuf>,
    /// The shortest span a new rate is computed over; below it the last rate is
    /// returned and the previous counters are kept (see the type docs).
    pub min_interval: Duration,
    previous: Mutex<Option<PreviousReading>>,
    now: Clock,
}

impl RollingProbe {
    pub fn new(proc_root: impl Into<PathBuf>, cgroup_root: impl Into<PathBuf>) -> Self {
        RollingProbe {
            proc_root: proc_root.into(),
            cgroup_root: cgroup_root.into(),
            cgroup_path: None,
            min_interval: Duration::from_secs(1),
            previous: Mutex::new(None),
            now: Box::new(Instant::now),
        }
    }

    /// A rolling probe whose clock is `now` (tests inject a fake clock; no real sleeps).
    pub fn with_clock(
        proc_root: impl Into<PathBuf>,
        cgroup_root: impl Into<PathBuf>,
        now: Box<dyn Fn() -> Instant + Send + Sync>,
    ) -> Self {
        RollingProbe {
            proc_root: proc_root.into(),
            cgroup_root: cgroup_root.into(),
            cgroup_path: None,
            min_interval: Duration::from_secs(1),
            previous: Mutex::new(None),
            now,
        }
    }
}

impl Probe for RollingProbe {
    fn snapshot(&self, _window: Duration) -> Result<Snapshot, String> {
        let base = read_base(
            &self.proc_root,
            &self.cgroup_root,
            self.cgroup_path.as_deref(),
        )?;
        let at = (self.now)();
        let mut guard = self.previous.lock().expect("rolling probe state");
        let too_soon = guard.is_some()
            && !matches!(
                at.checked_duration_since(guard.as_ref().expect("checked above").at),
                Some(elapsed) if elapsed >= self.min_interval
            );
        if too_soon {
            // Keep the previous counters and hand back the last rate; the next
            // call at or after the interval measures over the whole span.
            let prev = guard.as_ref().expect("checked above");
            return Ok(base_snapshot(
                &base,
                prev.refaults_per_s,
                prev.refault_anon_per_s,
                prev.swapout_per_s,
                prev.swapin_per_s,
            ));
        }
        let (refaults_per_s, refault_anon_per_s, swapout_per_s, swapin_per_s) = match guard.as_ref()
        {
            Some(prev) => {
                let elapsed = at.duration_since(prev.at);
                (
                    counter_rate(prev.refaults, base.refaults, elapsed),
                    counter_rate(prev.refault_anon, base.refault_anon, elapsed),
                    counter_rate(prev.pswpout, base.pswpout, elapsed),
                    counter_rate(prev.pswpin, base.pswpin, elapsed),
                )
            }
            None => (None, None, None, None),
        };
        *guard = Some(PreviousReading {
            refaults: base.refaults,
            refault_anon: base.refault_anon,
            pswpout: base.pswpout,
            pswpin: base.pswpin,
            at,
            refaults_per_s,
            refault_anon_per_s,
            swapout_per_s,
            swapin_per_s,
        });
        Ok(base_snapshot(
            &base,
            refaults_per_s,
            refault_anon_per_s,
            swapout_per_s,
            swapin_per_s,
        ))
    }
}

/// `(avg10, avg60, total_us)` of the `full` line from PSI pressure content.
/// `None` when the `full` line is absent or unparsable.
pub fn parse_psi_full_total(content: &str) -> Option<(f64, f64, Option<u64>)> {
    for line in content.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() != Some("full") {
            continue;
        }
        let (mut avg10, mut avg60, mut total) = (None, None, None);
        for field in fields {
            if let Some(v) = field.strip_prefix("avg10=") {
                avg10 = v.parse::<f64>().ok();
            } else if let Some(v) = field.strip_prefix("avg60=") {
                avg60 = v.parse::<f64>().ok();
            } else if let Some(v) = field.strip_prefix("total=") {
                total = v.parse::<u64>().ok();
            }
        }
        return match (avg10, avg60) {
            (Some(a10), Some(a60)) if a10.is_finite() && a60.is_finite() => Some((a10, a60, total)),
            _ => None,
        };
    }
    None
}

/// One raw reading of host `/proc/stat`: the first eight aggregate CPU jiffy counters
/// (never double-counting `guest`/`guest_nice`), plus context switches, process creations,
/// runnable and blocked process counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcStatSample {
    pub user: u64,
    pub nice: u64,
    pub system: u64,
    pub idle: u64,
    pub iowait: u64,
    pub irq: u64,
    pub softirq: u64,
    pub steal: u64,
    pub ctxt: Option<u64>,
    pub processes: Option<u64>,
    pub procs_running: Option<u64>,
    pub procs_blocked: Option<u64>,
}

impl ProcStatSample {
    /// Busy jiffies: `user + nice + system + irq + softirq`.
    pub fn busy_jiffies(&self) -> u64 {
        self.user
            .saturating_add(self.nice)
            .saturating_add(self.system)
            .saturating_add(self.irq)
            .saturating_add(self.softirq)
    }

    /// Total of the first eight fields (`user..=steal`). Guest fields are excluded so they are
    /// never double-counted.
    pub fn total_jiffies(&self) -> u64 {
        self.busy_jiffies()
            .saturating_add(self.idle)
            .saturating_add(self.iowait)
            .saturating_add(self.steal)
    }
}

/// Parse host `/proc/stat` content into a [`ProcStatSample`].
pub fn parse_proc_stat(content: &str) -> Option<ProcStatSample> {
    let mut cpu_fields: Option<[u64; 8]> = None;
    let mut ctxt = None;
    let mut processes = None;
    let mut procs_running = None;
    let mut procs_blocked = None;

    for line in content.lines() {
        let mut fields = line.split_whitespace();
        match fields.next() {
            Some("cpu") => {
                let mut vals = [0u64; 8];
                let mut count = 0usize;
                for slot in &mut vals {
                    if let Some(tok) = fields.next() {
                        *slot = tok.parse::<u64>().ok()?;
                        count += 1;
                    } else {
                        break;
                    }
                }
                // Linux kernels always expose at least 7 (and since 2.6.11, 8+) fields;
                // accept 7 with steal=0 for older/minimal fixtures.
                if count >= 7 {
                    cpu_fields = Some(vals);
                }
            }
            Some("ctxt") => ctxt = fields.next().and_then(|v| v.parse::<u64>().ok()),
            Some("processes") => processes = fields.next().and_then(|v| v.parse::<u64>().ok()),
            Some("procs_running") => {
                procs_running = fields.next().and_then(|v| v.parse::<u64>().ok())
            }
            Some("procs_blocked") => {
                procs_blocked = fields.next().and_then(|v| v.parse::<u64>().ok())
            }
            _ => {}
        }
    }

    let [user, nice, system, idle, iowait, irq, softirq, steal] = cpu_fields?;
    Some(ProcStatSample {
        user,
        nice,
        system,
        idle,
        iowait,
        irq,
        softirq,
        steal,
        ctxt,
        processes,
        procs_running,
        procs_blocked,
    })
}

/// Host CPU utilization computed strictly from deltas of `/proc/stat` fields (never load average).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CpuUtilization {
    /// `Δ(user + nice + system + irq + softirq) / Δ(first eight fields) * 100`.
    pub busy_pct: f64,
    pub idle_pct: f64,
    pub iowait_pct: f64,
    pub steal_pct: f64,
    pub ctxt_per_s: Option<f64>,
    pub processes_per_s: Option<f64>,
    pub procs_running: Option<u64>,
    pub procs_blocked: Option<u64>,
}

impl CpuUtilization {
    /// Compute utilization percentages and rates from two `/proc/stat` samples separated by
    /// `elapsed_secs`. Returns `None` if counters decreased or the total jiffy delta is zero.
    pub fn from_delta(
        prev: &ProcStatSample,
        cur: &ProcStatSample,
        elapsed_secs: f64,
    ) -> Option<CpuUtilization> {
        let d_busy = cur.busy_jiffies().checked_sub(prev.busy_jiffies())?;
        let d_idle = cur.idle.checked_sub(prev.idle)?;
        let d_iowait = cur.iowait.checked_sub(prev.iowait)?;
        let d_steal = cur.steal.checked_sub(prev.steal)?;
        let d_total = d_busy
            .saturating_add(d_idle)
            .saturating_add(d_iowait)
            .saturating_add(d_steal);
        if d_total == 0 {
            return None;
        }
        let denom = d_total as f64;
        let rate = |a: Option<u64>, b: Option<u64>| match (a, b) {
            (Some(x), Some(y)) if y >= x && elapsed_secs > 0.0 => {
                Some((y - x) as f64 / elapsed_secs)
            }
            _ => None,
        };
        Some(CpuUtilization {
            busy_pct: (d_busy as f64 / denom) * 100.0,
            idle_pct: (d_idle as f64 / denom) * 100.0,
            iowait_pct: (d_iowait as f64 / denom) * 100.0,
            steal_pct: (d_steal as f64 / denom) * 100.0,
            ctxt_per_s: rate(prev.ctxt, cur.ctxt),
            processes_per_s: rate(prev.processes, cur.processes),
            procs_running: cur.procs_running,
            procs_blocked: cur.procs_blocked,
        })
    }
}

/// Convert 4 KiB pages/s into MiB/s.
pub fn pages_per_s_to_mib_per_s(pages_per_s: f64) -> f64 {
    pages_per_s / 256.0
}

/// Effective memory headroom `H = min(host MemAvailable, caller cgroup limit - current)` in KiB.
/// Fails closed to `0` when a finite cgroup limit exists whose current usage is unreadable.
pub fn headroom_kib(snapshot: &Snapshot) -> u64 {
    match snapshot.caller_limit {
        Some(limit) => match snapshot.caller_current {
            Some(current) => snapshot.mem_available.min(limit.saturating_sub(current)),
            None => 0,
        },
        None => snapshot.mem_available,
    }
}

/// Configuration for [`SensorSampler`]. Defaults match section 3 of the dispatcher specification.
#[derive(Debug, Clone, PartialEq)]
pub struct SensorSamplerConfig {
    /// Window length over which deltas are computed (default: 5 seconds).
    pub window: Duration,
    /// Rolling history retention (default: 60 seconds).
    pub history: Duration,
    /// Consecutive windows required to sustain a pressure veto (default: 2).
    pub pressure_windows: usize,
    /// Full memory PSI threshold in percent (default: 1.0%).
    pub pressure_full_pct: f64,
    /// Swap-out rate threshold in MiB/s (default: 10.0 MiB/s).
    pub swapout_veto_mib_per_s: f64,
}

impl Default for SensorSamplerConfig {
    fn default() -> Self {
        SensorSamplerConfig {
            window: Duration::from_secs(5),
            history: Duration::from_secs(60),
            pressure_windows: 2,
            pressure_full_pct: 1.0,
            swapout_veto_mib_per_s: 10.0,
        }
    }
}

/// One shared sensor reading consumed by the dispatcher admission rule and hold logger.
#[derive(Debug, Clone, PartialEq)]
pub struct SensorReading {
    pub snapshot: Snapshot,
    /// `H = min(host MemAvailable, each applicable finite cgroup limit - current)` in KiB.
    pub headroom_kib: u64,
    /// Effective full memory pressure percent over the latest window (max of host and container).
    pub psi_full_pct: f64,
    pub swapout_pages_per_s: Option<f64>,
    pub swapout_mib_per_s: Option<f64>,
    pub swapin_pages_per_s: Option<f64>,
    pub swapin_mib_per_s: Option<f64>,
    /// Whether the most recent window alone satisfies `psi_full >= gate && swapout >= gate`.
    pub pressure_veto_now: bool,
    /// Whether `pressure_veto_now` held for `pressure_windows` consecutive windows (e.g. two 5s
    /// windows). Isolated swap-in never vetoes.
    pub sustained_pressure_veto: bool,
    /// Host CPU utilization from `/proc/stat` deltas (never load average).
    pub cpu: Option<CpuUtilization>,
}

#[derive(Debug, Clone)]
struct TimedSample {
    at: Instant,
    host_psi_full_avg10: f64,
    host_psi_full_total_us: Option<u64>,
    cgroup_psi_full_avg10: f64,
    cgroup_psi_full_total_us: Option<u64>,
    pswpout: Option<u64>,
    pswpin: Option<u64>,
    cpu: Option<ProcStatSample>,
}

/// Shared monotonic-clock sampler for the dispatcher loop: reads `/proc` and cgroup files once
/// per tick, retains a rolling minute of samples, and computes 5-second deltas and the sustained
/// `(memory full PSI >= 1% AND swap-out >= 10 MiB/s)` pressure veto.
pub struct SensorSampler {
    pub proc_root: PathBuf,
    pub cgroup_root: PathBuf,
    pub cgroup_path: Option<PathBuf>,
    pub config: SensorSamplerConfig,
    samples: Mutex<VecDeque<TimedSample>>,
    now: Clock,
}

impl SensorSampler {
    pub fn new(
        proc_root: impl Into<PathBuf>,
        cgroup_root: impl Into<PathBuf>,
        config: SensorSamplerConfig,
    ) -> Self {
        SensorSampler {
            proc_root: proc_root.into(),
            cgroup_root: cgroup_root.into(),
            cgroup_path: None,
            config,
            samples: Mutex::new(VecDeque::new()),
            now: Box::new(Instant::now),
        }
    }

    pub fn with_clock(
        proc_root: impl Into<PathBuf>,
        cgroup_root: impl Into<PathBuf>,
        config: SensorSamplerConfig,
        now: Box<dyn Fn() -> Instant + Send + Sync>,
    ) -> Self {
        SensorSampler {
            proc_root: proc_root.into(),
            cgroup_root: cgroup_root.into(),
            cgroup_path: None,
            config,
            samples: Mutex::new(VecDeque::new()),
            now,
        }
    }

    fn read_cgroup_psi(&self) -> (f64, Option<u64>) {
        let Some((dir, _)) = caller_cgroup_dir(
            &self.proc_root,
            &self.cgroup_root,
            self.cgroup_path.as_deref(),
        ) else {
            return (0.0, None);
        };
        read_string(&dir.join("memory.pressure"))
            .as_deref()
            .and_then(parse_psi_full_total)
            .map(|(a10, _a60, total)| (a10, total))
            .unwrap_or((0.0, None))
    }

    /// Take one reading at the current monotonic instant, update the rolling minute history,
    /// and evaluate the 5-second deltas and sustained pressure veto.
    pub fn sample(&self) -> Result<SensorReading, String> {
        let base = read_base(
            &self.proc_root,
            &self.cgroup_root,
            self.cgroup_path.as_deref(),
        )?;
        // A pressure counter that cannot be read is unknown, never "no pressure": no reading,
        // so nothing starts until the next good one.
        let host_psi = read_string(&self.proc_root.join("pressure").join("memory"));
        if host_psi.as_deref().and_then(parse_psi_full).is_none() {
            return Err("unreadable: memory pressure full".to_string());
        }
        if base.pswpout.is_none() {
            return Err("unreadable: swap-out counter".to_string());
        }
        let host_psi_total = host_psi
            .as_deref()
            .and_then(parse_psi_full_total)
            .and_then(|(_, _, t)| t);
        let (cg_psi_avg10, cg_psi_total) = self.read_cgroup_psi();
        let cpu_raw = read_string(&self.proc_root.join("stat"))
            .as_deref()
            .and_then(parse_proc_stat);
        let at = (self.now)();

        let current = TimedSample {
            at,
            host_psi_full_avg10: base.psi_full_avg10,
            host_psi_full_total_us: host_psi_total,
            cgroup_psi_full_avg10: cg_psi_avg10,
            cgroup_psi_full_total_us: cg_psi_total,
            pswpout: base.pswpout,
            pswpin: base.pswpin,
            cpu: cpu_raw,
        };

        let mut samples = self.samples.lock().expect("sensor sampler lock");
        samples.push_back(current.clone());
        // Retain at least history (60s) and enough samples for pressure_windows * window + margin.
        let keep = self.config.history.max(
            self.config
                .window
                .saturating_mul(self.config.pressure_windows.max(1) as u32 + 2),
        );
        while samples.len() > 2 {
            let Some(front) = samples.front() else {
                break;
            };
            if at.saturating_duration_since(front.at) > keep {
                samples.pop_front();
            } else {
                break;
            }
        }

        let window = self.config.window.max(Duration::from_millis(1));
        let prev_for_latest = find_sample_at_or_before(&samples, at, window)
            .or_else(|| (samples.len() >= 2).then(|| &samples[samples.len() - 2]));

        let (psi_full_pct, swapout_pages_per_s, swapin_pages_per_s, cpu) = match prev_for_latest {
            Some(prev) => {
                let elapsed = at.saturating_duration_since(prev.at);
                let psi = window_psi_full_pct(prev, &current, elapsed);
                let out_r = counter_rate(prev.pswpout, current.pswpout, elapsed);
                let in_r = counter_rate(prev.pswpin, current.pswpin, elapsed);
                let cpu_u = match (prev.cpu, current.cpu) {
                    (Some(p), Some(c)) => CpuUtilization::from_delta(&p, &c, elapsed.as_secs_f64()),
                    _ => None,
                };
                (psi, out_r, in_r, cpu_u)
            }
            None => (
                current
                    .host_psi_full_avg10
                    .max(current.cgroup_psi_full_avg10),
                None,
                None,
                None,
            ),
        };

        let swapout_mib_per_s = swapout_pages_per_s.map(pages_per_s_to_mib_per_s);
        let swapin_mib_per_s = swapin_pages_per_s.map(pages_per_s_to_mib_per_s);
        let pressure_veto_now = self.window_vetoes(psi_full_pct, swapout_mib_per_s);

        // Sustained veto: check `pressure_windows` consecutive non-overlapping windows walking
        // backward from `at`: [at - W, at], [at - 2W, at - W], ...
        let needed = self.config.pressure_windows.max(1);
        let mut sustained = true;
        let mut end_sample: &TimedSample = &current;
        for _ in 0..needed {
            let Some(start_sample) = find_sample_at_or_before(&samples, end_sample.at, window)
            else {
                sustained = false;
                break;
            };
            let elapsed = end_sample.at.saturating_duration_since(start_sample.at);
            if elapsed < window {
                sustained = false;
                break;
            }
            let w_psi = window_psi_full_pct(start_sample, end_sample, elapsed);
            let w_out_mib = counter_rate(start_sample.pswpout, end_sample.pswpout, elapsed)
                .map(pages_per_s_to_mib_per_s);
            if !self.window_vetoes(w_psi, w_out_mib) {
                sustained = false;
                break;
            }
            end_sample = start_sample;
        }

        let snapshot = base_snapshot(&base, None, None, swapout_pages_per_s, swapin_pages_per_s);
        let h_kib = headroom_kib(&snapshot);

        Ok(SensorReading {
            snapshot,
            headroom_kib: h_kib,
            psi_full_pct,
            swapout_pages_per_s,
            swapout_mib_per_s,
            swapin_pages_per_s,
            swapin_mib_per_s,
            pressure_veto_now,
            sustained_pressure_veto: sustained,
            cpu,
        })
    }

    fn window_vetoes(&self, psi_full_pct: f64, swapout_mib_per_s: Option<f64>) -> bool {
        psi_full_pct >= self.config.pressure_full_pct
            && swapout_mib_per_s.is_some_and(|r| r >= self.config.swapout_veto_mib_per_s)
    }
}

/// Find the latest sample in `samples` that is at least `window` older than `end`.
fn find_sample_at_or_before(
    samples: &VecDeque<TimedSample>,
    end: Instant,
    window: Duration,
) -> Option<&TimedSample> {
    let target = end.checked_sub(window)?;
    let mut best: Option<&TimedSample> = None;
    for s in samples {
        if s.at <= target {
            best = Some(s);
        } else {
            break;
        }
    }
    best
}

fn psi_delta_or_avg10(
    prev_total: Option<u64>,
    cur_total: Option<u64>,
    cur_avg10: f64,
    elapsed: Duration,
) -> f64 {
    let elapsed_us = elapsed.as_secs_f64() * 1_000_000.0;
    let delta_pct = match (prev_total, cur_total) {
        (Some(a), Some(b)) if b >= a && elapsed_us > 0.0 => ((b - a) as f64 / elapsed_us) * 100.0,
        _ => 0.0,
    };
    delta_pct.max(cur_avg10)
}

fn window_psi_full_pct(prev: &TimedSample, cur: &TimedSample, elapsed: Duration) -> f64 {
    let host = psi_delta_or_avg10(
        prev.host_psi_full_total_us,
        cur.host_psi_full_total_us,
        cur.host_psi_full_avg10,
        elapsed,
    );
    let cgroup = psi_delta_or_avg10(
        prev.cgroup_psi_full_total_us,
        cur.cgroup_psi_full_total_us,
        cur.cgroup_psi_full_avg10,
        elapsed,
    );
    host.max(cgroup)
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
                "cida-admit-probe-{}-{name}-{n}",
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
        fn write(&self, rel: &str, content: &str) -> PathBuf {
            let path = self.0.join(rel);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(&path, content).expect("write fake file");
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const MEMINFO: &str = "MemTotal:       65536000 kB\nMemFree:        1000000 kB\nMemAvailable:  56623104 kB\nBuffers:           1234 kB\n";
    const PRESSURE: &str = "some avg10=0.00 avg60=0.08 avg300=0.00 total=12345\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n";
    const ARCSTATS: &str = "24 1 0x01 148 40256 1741276184 152451429050837\nname                            type data\nhits                            4    24580676692\nmisses                          4    12345\nsize                            4    4294967296\nc_min                           4    1073741824\nc_max                           4    1023999999999\n";
    const VMSTAT: &str =
        "nr_free_pages 10\nworkingset_refault_file 777000\nworkingset_refault 999000\n";

    fn fake_tree() -> (TempDir, ProcProbe) {
        let t = TempDir::new("tree");
        t.write("proc/meminfo", MEMINFO);
        t.write("proc/pressure/memory", PRESSURE);
        t.write("proc/spl/kstat/zfs/arcstats", ARCSTATS);
        t.write("proc/vmstat", VMSTAT);
        t.write("proc/self/cgroup", "0::/worker1\n");
        t.write("cgroup/worker1/memory.current", "1288192\n");
        t.write("cgroup/worker1/memory.max", "max\n");
        t.write("cgroup/worker1/memory.high", "1073741824\n");
        let probe = ProcProbe::new(t.path().join("proc"), t.path().join("cgroup"));
        (t, probe)
    }

    #[test]
    fn parse_meminfo_cases() {
        assert_eq!(parse_meminfo(MEMINFO), Some(56623104));
        assert_eq!(parse_meminfo("MemTotal: 10 kB\n"), None);
        assert_eq!(parse_meminfo(""), None);
        assert_eq!(parse_meminfo("MemAvailable: plenty kB\n"), None);
        assert_eq!(parse_meminfo("MemAvailable:\n"), None);
        assert_eq!(parse_meminfo("garbage\nMemAvailable: 42 kB\n"), Some(42));
    }

    #[test]
    fn parse_arcstats_cases() {
        // size 4294967296 bytes = 4194304 KiB; c_min 1073741824 bytes = 1048576 KiB.
        assert_eq!(parse_arcstats(ARCSTATS), (Some(4194304), Some(1048576)));
        assert_eq!(parse_arcstats(""), (None, None));
        assert_eq!(
            parse_arcstats("size                            4    10240\n"),
            (Some(10), None)
        );
        assert_eq!(
            parse_arcstats("c_min                           4    3072\n"),
            (None, Some(3))
        );
        assert_eq!(parse_arcstats("size junk\nc_min 3\n"), (None, None));
        assert_eq!(
            parse_arcstats("size 4 junk\nc_min 4 3072\n"),
            (None, Some(3))
        );
        // fewer than three fields counts as missing
        assert_eq!(parse_arcstats("size 10\n"), (None, None));
        assert_eq!(parse_arcstats("garbage\n"), (None, None));
    }

    #[test]
    fn parse_psi_cases() {
        assert_eq!(parse_psi(PRESSURE), Some((0.0, 0.08)));
        assert_eq!(
            parse_psi("some avg10=1.25 avg60=2.50 avg300=9.99 total=5\n"),
            Some((1.25, 2.5))
        );
        assert_eq!(
            parse_psi("full avg10=1.00 avg60=1.00 avg300=1.00 total=0\n"),
            None
        );
        assert_eq!(parse_psi(""), None);
        assert_eq!(parse_psi("some avg10=1.00 total=0\n"), None);
        assert_eq!(parse_psi("some avg10=soon avg60=0.10 total=0\n"), None);
        assert_eq!(parse_psi("garbage\n"), None);
    }

    #[test]
    fn parse_vmstat_refaults_cases() {
        assert_eq!(parse_vmstat_refaults(VMSTAT), Some(777000));
        assert_eq!(parse_vmstat_refaults("workingset_refault 55\n"), Some(55));
        assert_eq!(
            parse_vmstat_refaults("workingset_refault_file junk\nworkingset_refault 55\n"),
            Some(55)
        );
        assert_eq!(parse_vmstat_refaults("nr_free_pages 1\n"), None);
        assert_eq!(parse_vmstat_refaults(""), None);
        assert_eq!(parse_vmstat_refaults("workingset_refault_file\n"), None);
    }

    #[test]
    fn parse_proc_self_cgroup_cases() {
        assert_eq!(
            parse_proc_self_cgroup("0::/user.slice/user-1000.slice/session-2.scope\n"),
            Some("/user.slice/user-1000.slice/session-2.scope".to_string())
        );
        assert_eq!(parse_proc_self_cgroup("0::/\n"), Some("/".to_string()));
        assert_eq!(
            parse_proc_self_cgroup("12:memory:/a/b\n0::/worker1\n"),
            Some("/worker1".to_string())
        );
        assert_eq!(parse_proc_self_cgroup("12:memory:/a/b\n"), None);
        assert_eq!(parse_proc_self_cgroup(""), None);
        assert_eq!(parse_proc_self_cgroup("garbage\n"), None);
        assert_eq!(parse_proc_self_cgroup("0::\n"), None);
    }

    #[test]
    fn snapshot_from_fake_tree() {
        let (_t, probe) = fake_tree();
        let s = probe.snapshot(Duration::ZERO).expect("snapshot");
        assert_eq!(s.mem_available, 56623104);
        assert_eq!(s.arc_size, Some(4194304));
        assert_eq!(s.arc_c_min, Some(1048576));
        assert_eq!(s.arc_reclaimable(), 3145728);
        assert_eq!(s.psi_some_avg10, 0.0);
        assert_eq!(s.psi_some_avg60, 0.08);
        assert_eq!(s.refaults_per_s, Some(0.0));
        assert_eq!(s.caller_current, Some(1258));
        // memory.max is "max", memory.high is numeric: the numeric one is the limit.
        assert_eq!(s.caller_limit, Some(1048576));
        assert_eq!(s.caller_cgroup_path.as_deref(), Some("/worker1"));
    }

    #[test]
    fn snapshot_without_arc_file() {
        let t = TempDir::new("noarc");
        t.write("proc/meminfo", MEMINFO);
        t.write("proc/pressure/memory", PRESSURE);
        t.write("proc/vmstat", "nr_free_pages 1\n");
        t.write("proc/self/cgroup", "0::/\n");
        t.write("cgroup/memory.current", "2048\n");
        t.write("cgroup/memory.max", "max\n");
        let probe = ProcProbe::new(t.path().join("proc"), t.path().join("cgroup"));
        let s = probe.snapshot(Duration::ZERO).expect("snapshot");
        assert_eq!(s.arc_size, None);
        assert_eq!(s.arc_c_min, None);
        assert_eq!(s.arc_reclaimable(), 0);
        assert_eq!(s.refaults_per_s, None);
        assert_eq!(s.caller_current, Some(2));
        assert_eq!(s.caller_limit, None);
    }

    #[test]
    fn snapshot_caller_limit_is_smaller_numeric() {
        let t = TempDir::new("limit");
        t.write("proc/meminfo", MEMINFO);
        t.write("proc/pressure/memory", PRESSURE);
        t.write("proc/vmstat", VMSTAT);
        t.write("proc/self/cgroup", "0::/big\n");
        t.write("cgroup/big/memory.current", "10240\n");
        t.write("cgroup/big/memory.max", "9216000\n");
        t.write("cgroup/big/memory.high", "5120000\n");
        let probe = ProcProbe::new(t.path().join("proc"), t.path().join("cgroup"));
        assert_eq!(
            probe.snapshot(Duration::ZERO).expect("s").caller_limit,
            Some(5000)
        );
        // and the other way round
        t.write("cgroup/big/memory.max", "3072000\n");
        assert_eq!(
            probe.snapshot(Duration::ZERO).expect("s").caller_limit,
            Some(3000)
        );
    }

    #[test]
    fn snapshot_cgroup_override_dir_and_relpath() {
        let (_t, mut probe) = fake_tree();
        let direct = _t.path().join("cgroup/worker1");
        probe.cgroup_path = Some(direct);
        let s = probe.snapshot(Duration::ZERO).expect("s");
        assert_eq!(s.caller_current, Some(1258));
        probe.cgroup_path = Some(PathBuf::from("worker1"));
        let s = probe.snapshot(Duration::ZERO).expect("s");
        assert_eq!(s.caller_current, Some(1258));
        probe.cgroup_path = Some(PathBuf::from("/sys/fs/cgroup/worker1"));
        let s = probe.snapshot(Duration::ZERO).expect("s");
        assert_eq!(s.caller_current, Some(1258));
    }

    #[test]
    fn snapshot_fails_closed_without_memavailable_or_pressure() {
        let t = TempDir::new("closed");
        t.write("proc/meminfo", "MemTotal: 10 kB\n");
        t.write("proc/pressure/memory", PRESSURE);
        let probe = ProcProbe::new(t.path().join("proc"), t.path().join("cgroup"));
        let err = probe.snapshot(Duration::ZERO).expect_err("closed");
        assert!(err.starts_with("unreadable:"), "{err}");
        assert!(err.contains("MemAvailable"), "{err}");

        t.write("proc/meminfo", MEMINFO);
        t.write("proc/pressure/memory", "garbage\n");
        let err = probe.snapshot(Duration::ZERO).expect_err("closed");
        assert!(err.starts_with("unreadable:"), "{err}");
        assert!(err.contains("pressure"), "{err}");
    }

    #[test]
    fn fixed_probe_does_not_sleep() {
        let (_t, probe) = fake_tree();
        let snap = probe.snapshot(Duration::ZERO).expect("s");
        let fake = FixedProbe { snapshot: snap };
        let started = std::time::Instant::now();
        let s = fake.snapshot(Duration::from_secs(30)).expect("s");
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(s.mem_available, 56623104);
    }

    #[test]
    fn snapshot_caller_room_from_ancestor_cgroups() {
        // Parent has little room: its pair wins over the child's own.
        let t = TempDir::new("ancestor");
        t.write("proc/meminfo", MEMINFO);
        t.write("proc/pressure/memory", PRESSURE);
        t.write("proc/vmstat", VMSTAT);
        t.write("proc/self/cgroup", "0::/parent/child\n");
        // child: current 1024 KiB, limit 102400 KiB -> room 101376 KiB
        t.write("cgroup/parent/child/memory.current", "1048576\n");
        t.write("cgroup/parent/child/memory.max", "104857600\n");
        t.write("cgroup/parent/child/memory.high", "max\n");
        // parent: current 102400 KiB, limit 103424 KiB -> room 1024 KiB (smallest)
        t.write("cgroup/parent/memory.current", "104857600\n");
        t.write("cgroup/parent/memory.max", "105906176\n");
        t.write("cgroup/parent/memory.high", "max\n");
        let probe = ProcProbe::new(t.path().join("proc"), t.path().join("cgroup"));
        let s = probe.snapshot(Duration::ZERO).expect("s");
        assert_eq!(s.caller_current, Some(102400));
        assert_eq!(s.caller_limit, Some(103424));

        // Other way round: the child's own room is the smallest.
        t.write("cgroup/parent/child/memory.max", "2097152\n"); // 2048 KiB limit
        let s = probe.snapshot(Duration::ZERO).expect("s");
        assert_eq!(s.caller_current, Some(1024));
        assert_eq!(s.caller_limit, Some(2048));

        // Both unlimited: no limit, caller's own current.
        t.write("cgroup/parent/child/memory.max", "max\n");
        t.write("cgroup/parent/memory.max", "max\n");
        let s = probe.snapshot(Duration::ZERO).expect("s");
        assert_eq!(s.caller_current, Some(1024));
        assert_eq!(s.caller_limit, None);
    }

    #[test]
    fn the_walk_up_stops_at_the_cgroup_root() {
        let t = TempDir::new("stop-at-root");
        t.write("proc/meminfo", MEMINFO);
        t.write("proc/pressure/memory", PRESSURE);
        t.write("proc/vmstat", VMSTAT);
        t.write("proc/self/cgroup", "0::/child\n");
        t.write("cgroup/child/memory.current", "1048576\n");
        t.write("cgroup/child/memory.max", "max\n");
        // A directory ABOVE the cgroup root with a tight limit is not a cgroup level.
        t.write("memory.current", "104857600\n");
        t.write("memory.max", "105906176\n");
        let probe = ProcProbe::new(t.path().join("proc"), t.path().join("cgroup"));
        let s = probe.snapshot(Duration::ZERO).expect("s");
        assert_eq!(s.caller_current, Some(1024));
        assert_eq!(s.caller_limit, None);
    }

    fn fake_clock(
        start: Instant,
    ) -> (
        Box<dyn Fn() -> Instant + Send + Sync>,
        std::sync::Arc<std::sync::Mutex<Instant>>,
    ) {
        let current = std::sync::Arc::new(std::sync::Mutex::new(start));
        let held = current.clone();
        (Box::new(move || *held.lock().expect("clock")), current)
    }

    #[test]
    fn rolling_probe_first_call_has_no_rate() {
        let t = TempDir::new("rolling-first");
        t.write("proc/meminfo", MEMINFO);
        t.write("proc/pressure/memory", PRESSURE);
        t.write("proc/vmstat", "workingset_refault_file 100\npswpout 1000\n");
        t.write("proc/self/cgroup", "0::/worker1\n");
        t.write("cgroup/worker1/memory.current", "1048576\n");
        t.write("cgroup/worker1/memory.max", "max\n");
        let (clock, _set) = fake_clock(Instant::now());
        let rolling =
            RollingProbe::with_clock(t.path().join("proc"), t.path().join("cgroup"), clock);
        let s = rolling.snapshot(Duration::ZERO).expect("s");
        assert_eq!(s.refaults_per_s, None);
        assert_eq!(s.swapout_per_s, None);
    }

    #[test]
    fn rolling_probe_rate_is_delta_over_elapsed() {
        let t = TempDir::new("rolling-rate");
        t.write("proc/meminfo", MEMINFO);
        t.write("proc/pressure/memory", PRESSURE);
        t.write("proc/vmstat", "workingset_refault_file 100\npswpout 1000\n");
        t.write("proc/self/cgroup", "0::/worker1\n");
        t.write("cgroup/worker1/memory.current", "1048576\n");
        t.write("cgroup/worker1/memory.max", "max\n");
        let start = Instant::now();
        let (clock, set) = fake_clock(start);
        let rolling =
            RollingProbe::with_clock(t.path().join("proc"), t.path().join("cgroup"), clock);
        let _ = rolling.snapshot(Duration::ZERO).expect("first");
        // Two seconds pass and the counter advances by 400: 200 per second.
        t.write("proc/vmstat", "workingset_refault_file 500\npswpout 3000\n");
        *set.lock().expect("clock") = start + Duration::from_secs(2);
        let s = rolling.snapshot(Duration::ZERO).expect("second");
        assert_eq!(s.refaults_per_s, Some(200.0));
        // pswpout advanced by 2000 over the same two seconds: 1000 per second.
        assert_eq!(s.swapout_per_s, Some(1000.0));
    }

    #[test]
    fn rolling_probe_counter_reset_gives_no_rate() {
        let t = TempDir::new("rolling-reset");
        t.write("proc/meminfo", MEMINFO);
        t.write("proc/pressure/memory", PRESSURE);
        t.write("proc/vmstat", "workingset_refault_file 500\npswpout 3000\n");
        t.write("proc/self/cgroup", "0::/worker1\n");
        t.write("cgroup/worker1/memory.current", "1048576\n");
        t.write("cgroup/worker1/memory.max", "max\n");
        let start = Instant::now();
        let (clock, set) = fake_clock(start);
        let rolling =
            RollingProbe::with_clock(t.path().join("proc"), t.path().join("cgroup"), clock);
        let _ = rolling.snapshot(Duration::ZERO).expect("first");
        t.write("proc/vmstat", "workingset_refault_file 100\npswpout 10\n");
        *set.lock().expect("clock") = start + Duration::from_secs(1);
        let s = rolling.snapshot(Duration::ZERO).expect("second");
        assert_eq!(s.refaults_per_s, None);
        assert_eq!(s.swapout_per_s, None);
    }

    #[test]
    fn rolling_probe_too_soon_keeps_counters_and_last_rate() {
        let t = TempDir::new("rolling-mininterval");
        t.write("proc/meminfo", MEMINFO);
        t.write("proc/pressure/memory", PRESSURE);
        t.write("proc/vmstat", "workingset_refault_file 100\npswpout 1000\n");
        t.write("proc/self/cgroup", "0::/worker1\n");
        t.write("cgroup/worker1/memory.current", "1048576\n");
        t.write("cgroup/worker1/memory.max", "max\n");
        let start = Instant::now();
        let (clock, set) = fake_clock(start);
        let rolling =
            RollingProbe::with_clock(t.path().join("proc"), t.path().join("cgroup"), clock);
        // default min_interval is 1 s
        assert_eq!(rolling.min_interval, Duration::from_secs(1));
        let _ = rolling.snapshot(Duration::ZERO).expect("first");
        // 2 s later the rate is computed over the whole span: 400/2 = 200/s.
        t.write("proc/vmstat", "workingset_refault_file 500\npswpout 3000\n");
        *set.lock().expect("clock") = start + Duration::from_secs(2);
        let s = rolling.snapshot(Duration::ZERO).expect("second");
        assert_eq!(s.refaults_per_s, Some(200.0));
        assert_eq!(s.swapout_per_s, Some(1000.0));
        // A few milliseconds later: no new rate over a tiny span; the last rate
        // is returned and the counters from the 2 s reading are kept.
        t.write("proc/vmstat", "workingset_refault_file 501\npswpout 3001\n");
        *set.lock().expect("clock") = start + Duration::from_secs(2) + Duration::from_millis(5);
        let s = rolling.snapshot(Duration::ZERO).expect("too soon");
        assert_eq!(s.refaults_per_s, Some(200.0));
        assert_eq!(s.swapout_per_s, Some(1000.0));
        // At the interval the rate measures from the kept 2 s reading, not
        // from the too-soon one: (1100 - 500) = 600 over 3 s = 200/s.
        t.write(
            "proc/vmstat",
            "workingset_refault_file 1100\npswpout 6000\n",
        );
        *set.lock().expect("clock") = start + Duration::from_secs(5);
        let s = rolling.snapshot(Duration::ZERO).expect("third");
        assert_eq!(s.refaults_per_s, Some(200.0));
        assert_eq!(s.swapout_per_s, Some(1000.0));
    }

    #[test]
    fn parse_vmstat_pswpout_cases() {
        assert_eq!(parse_vmstat_pswpout("pswpout 42\n"), Some(42));
        assert_eq!(parse_vmstat_pswpout("nr_free_pages 1\n"), None);
        assert_eq!(parse_vmstat_pswpout(""), None);
        assert_eq!(parse_vmstat_pswpout("pswpout junk\n"), None);
    }

    #[test]
    fn parse_vmstat_pswpin_cases() {
        assert_eq!(parse_vmstat_pswpin("pswpin 4242\n"), Some(4242));
        assert_eq!(parse_vmstat_pswpin("nr_free_pages 1\n"), None);
        assert_eq!(parse_vmstat_pswpin(""), None);
        assert_eq!(parse_vmstat_pswpin("pswpin junk\n"), None);
        assert_eq!(parse_vmstat_pswpin("pswpin\n"), None);
        assert_eq!(parse_vmstat_pswpin("pswpout 9\npswpin 7\n"), Some(7));
    }

    #[test]
    fn parse_vmstat_refault_anon_cases() {
        // The anon counter is chosen on its own line, never the file counter.
        assert_eq!(
            parse_vmstat_refault_anon(
                "workingset_refault_file 777000\nworkingset_refault_anon 1234\n"
            ),
            Some(1234)
        );
        assert_eq!(
            parse_vmstat_refault_anon("workingset_refault_anon 5\n"),
            Some(5)
        );
        // Absent anon counter is None even when the file counter is present.
        assert_eq!(
            parse_vmstat_refault_anon("workingset_refault_file 777000\n"),
            None
        );
        assert_eq!(parse_vmstat_refault_anon("nr_free_pages 1\n"), None);
        assert_eq!(parse_vmstat_refault_anon(""), None);
        assert_eq!(
            parse_vmstat_refault_anon("workingset_refault_anon junk\n"),
            None
        );
        assert_eq!(parse_vmstat_refault_anon("workingset_refault_anon\n"), None);
    }

    #[test]
    fn parse_psi_full_cases() {
        assert_eq!(
            parse_psi_full("full avg10=1.25 avg60=2.50 avg300=9.99 total=5\n"),
            Some((1.25, 2.5))
        );
        assert_eq!(parse_psi_full(PRESSURE), Some((0.0, 0.0)));
        // Absent full line: None here, and the caller reports 0.0, 0.0.
        let some_only = "some avg10=1.25 avg60=2.50 avg300=9.99 total=5\n";
        assert_eq!(parse_psi_full(some_only), None);
        assert_eq!(parse_psi(some_only), Some((1.25, 2.5)));
        // Garbled full line: None (caller reports 0.0, 0.0); some still parses.
        let garbled_full =
            "some avg10=1.25 avg60=2.50 total=5\nfull avg10=soon avg60=0.10 total=0\n";
        assert_eq!(parse_psi_full(garbled_full), None);
        assert_eq!(parse_psi(garbled_full), Some((1.25, 2.5)));
        assert_eq!(parse_psi_full("full avg10=1.00 total=0\n"), None);
        assert_eq!(parse_psi_full(""), None);
        assert_eq!(parse_psi_full("garbage\n"), None);
        // A garbled some line still fails parse_psi (the existing Err path).
        let garbled_some =
            "some avg10=soon avg60=0.10 total=0\nfull avg10=1.00 avg60=1.00 total=0\n";
        assert_eq!(parse_psi(garbled_some), None);
        assert_eq!(parse_psi_full(garbled_some), Some((1.0, 1.0)));
    }

    fn active_swap_tree(name: &str, pressure: &str) -> TempDir {
        let t = TempDir::new(name);
        t.write("proc/meminfo", MEMINFO);
        t.write("proc/pressure/memory", pressure);
        t.write(
            "proc/vmstat",
            "workingset_refault_file 100\nworkingset_refault_anon 200\npswpin 1000\npswpout 100\n",
        );
        t.write("proc/self/cgroup", "0::/worker1\n");
        t.write("cgroup/worker1/memory.current", "1048576\n");
        t.write("cgroup/worker1/memory.max", "max\n");
        t
    }

    #[test]
    fn proc_probe_zero_window_new_fields() {
        // Zero window: swapin has no rate (like swapout), anon refaults read 0
        // when the counter exists (like file refaults), full pressure is read.
        let t = active_swap_tree(
            "active-zero",
            "some avg10=1.00 avg60=2.00 total=9\nfull avg10=3.00 avg60=4.00 total=7\n",
        );
        let probe = ProcProbe::new(t.path().join("proc"), t.path().join("cgroup"));
        let s = probe.snapshot(Duration::ZERO).expect("s");
        assert_eq!(s.swapin_per_s, None);
        assert_eq!(s.refault_anon_per_s, Some(0.0));
        assert_eq!(s.psi_full_avg10, 3.0);
        assert_eq!(s.psi_full_avg60, 4.0);
    }

    #[test]
    fn proc_probe_zero_window_without_new_counters() {
        // No pswpin / anon counters and no full line: swapin and anon rates are
        // None, full pressure reports 0.0, 0.0.
        let t = TempDir::new("active-absent");
        t.write("proc/meminfo", MEMINFO);
        t.write(
            "proc/pressure/memory",
            "some avg10=1.00 avg60=2.00 total=9\n",
        );
        t.write("proc/vmstat", "workingset_refault_file 100\npswpout 100\n");
        t.write("proc/self/cgroup", "0::/worker1\n");
        t.write("cgroup/worker1/memory.current", "1048576\n");
        t.write("cgroup/worker1/memory.max", "max\n");
        let probe = ProcProbe::new(t.path().join("proc"), t.path().join("cgroup"));
        let s = probe.snapshot(Duration::ZERO).expect("s");
        assert_eq!(s.swapin_per_s, None);
        assert_eq!(s.refault_anon_per_s, None);
        assert_eq!(s.psi_full_avg10, 0.0);
        assert_eq!(s.psi_full_avg60, 0.0);
    }

    #[test]
    fn proc_probe_window_rates_and_reset_new_fields() {
        // A 1 s window between the two vmstat reads: the snapshot sleeps, so give
        // the second read different counters by rewriting the file partway is not
        // possible; instead assert the zero-window contract above and the reset
        // contract through the rolling probe tests. Here: a real 1 s window over
        // a static fake tree advances by zero, so both rates are Some(0.0).
        let t = active_swap_tree("active-window", PRESSURE);
        let probe = ProcProbe::new(t.path().join("proc"), t.path().join("cgroup"));
        let s = probe.snapshot(Duration::from_secs(1)).expect("s");
        assert_eq!(s.swapin_per_s, Some(0.0));
        assert_eq!(s.refault_anon_per_s, Some(0.0));
    }

    #[test]
    fn rolling_probe_new_rates_first_second_and_too_soon() {
        let t = active_swap_tree("rolling-new", PRESSURE);
        let start = Instant::now();
        let (clock, set) = fake_clock(start);
        let rolling =
            RollingProbe::with_clock(t.path().join("proc"), t.path().join("cgroup"), clock);
        // First call: no previous reading, so both new rates are None.
        let s = rolling.snapshot(Duration::ZERO).expect("first");
        assert_eq!(s.swapin_per_s, None);
        assert_eq!(s.refault_anon_per_s, None);
        // Two seconds pass: pswpin +2000 (1000/s), anon +400 (200/s).
        t.write(
            "proc/vmstat",
            "workingset_refault_file 100\nworkingset_refault_anon 600\npswpin 3000\npswpout 100\n",
        );
        *set.lock().expect("clock") = start + Duration::from_secs(2);
        let s = rolling.snapshot(Duration::ZERO).expect("second");
        assert_eq!(s.swapin_per_s, Some(1000.0));
        assert_eq!(s.refault_anon_per_s, Some(200.0));
        // Too soon: kept counters, last rates returned for the new fields too.
        t.write(
            "proc/vmstat",
            "workingset_refault_file 100\nworkingset_refault_anon 601\npswpin 3001\npswpout 100\n",
        );
        *set.lock().expect("clock") = start + Duration::from_secs(2) + Duration::from_millis(5);
        let s = rolling.snapshot(Duration::ZERO).expect("too soon");
        assert_eq!(s.swapin_per_s, Some(1000.0));
        assert_eq!(s.refault_anon_per_s, Some(200.0));
        // At the interval the rate measures from the kept 2 s reading:
        // pswpin (6000-3000)=3000 over 3 s = 1000/s; anon (1200-600)=600 over 3 s = 200/s.
        t.write(
            "proc/vmstat",
            "workingset_refault_file 100\nworkingset_refault_anon 1200\npswpin 6000\npswpout 100\n",
        );
        *set.lock().expect("clock") = start + Duration::from_secs(5);
        let s = rolling.snapshot(Duration::ZERO).expect("third");
        assert_eq!(s.swapin_per_s, Some(1000.0));
        assert_eq!(s.refault_anon_per_s, Some(200.0));
    }

    #[test]
    fn rolling_probe_new_counter_reset_only_its_rate() {
        let t = active_swap_tree("rolling-new-reset", PRESSURE);
        let start = Instant::now();
        let (clock, set) = fake_clock(start);
        let rolling =
            RollingProbe::with_clock(t.path().join("proc"), t.path().join("cgroup"), clock);
        let _ = rolling.snapshot(Duration::ZERO).expect("first");
        // pswpin resets (1000 -> 10) while anon advances: only swapin is None.
        t.write(
            "proc/vmstat",
            "workingset_refault_file 100\nworkingset_refault_anon 600\npswpin 10\npswpout 100\n",
        );
        *set.lock().expect("clock") = start + Duration::from_secs(2);
        let s = rolling.snapshot(Duration::ZERO).expect("second");
        assert_eq!(s.swapin_per_s, None);
        assert_eq!(s.refault_anon_per_s, Some(200.0));
        // Anon resets (600 -> 5) while pswpin advances from the kept reading
        // (10 -> 2010): only the anon rate is None.
        t.write(
            "proc/vmstat",
            "workingset_refault_file 100\nworkingset_refault_anon 5\npswpin 2010\npswpout 100\n",
        );
        *set.lock().expect("clock") = start + Duration::from_secs(4);
        let s = rolling.snapshot(Duration::ZERO).expect("third");
        assert_eq!(s.swapin_per_s, Some(1000.0));
        assert_eq!(s.refault_anon_per_s, None);
    }

    #[test]
    fn caller_limit_value_parsing() {
        assert_eq!(parse_limit_value("max\n"), None);
        assert_eq!(parse_limit_value(""), None);
        assert_eq!(parse_limit_value("junk\n"), None);
        assert_eq!(parse_limit_value("12288\n"), Some(12));
    }
}
