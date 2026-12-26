//! Reservations (version 2): what `cida admit run` admitted and started in a scope it created.
//!
//! `reservations.json` in the state directory, written atomically under one lock
//! (`reservations.lock`, an exclusive `std::fs::File::lock()`, released by dropping the file).
//! Every read-modify-write goes through [`with_reservations`]: lock, load (dropping
//! reservations of another boot), run the closure, save only when something changed, unlock.
//! A corrupt file is moved aside to `reservations.json.bad`, never a panic. A reservation can
//! only ever name the transient scope `cida-admit-<id>.scope` that `admit run` itself created:
//! there is no attach, no pid, no pre-existing scope.

use crate::admit::seats;
use crate::admit::Settings;
use serde_json::{Map, Value};
use std::io::Read as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Whether a reservation's scope has been confirmed armed yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResState {
    Pending,
    Armed,
}

/// One admitted-and-started scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reservation {
    pub id: String,
    pub class: String,
    /// The declared/resolved peak admitted against, in KiB.
    pub peak_kib: u64,
    /// Stop threshold in KiB (peak * stop_factor_percent/100); 0 = no stop armed.
    pub stop_kib: u64,
    pub owner_uid: u32,
    pub boot_id: String,
    /// Always `cida-admit-<id>.scope` for this reservation's own id.
    pub unit: String,
    pub granted_at: i64,
    pub state: ResState,
    pub invocation_id: Option<String>,
    pub cgroup: Option<String>,
    pub cgroup_inode: Option<u64>,
    pub armed_at: Option<i64>,
    /// Optional repository name (e.g. `org/repo`); `None` in older files.
    pub repo: Option<String>,
    /// Optional logical work/step identifier; `None` in older files.
    pub work_id: Option<String>,
    /// Process-count ceiling applied to this scope (`0` = none).
    pub tasks_max: u64,
}

impl Reservation {
    fn to_value(&self) -> Value {
        let opt_str = |v: &Option<String>| match v {
            Some(s) => Value::String(s.clone()),
            None => Value::Null,
        };
        let opt_u64 = |v: &Option<u64>| match v {
            Some(n) => Value::from(*n),
            None => Value::Null,
        };
        let opt_i64 = |v: &Option<i64>| match v {
            Some(n) => Value::from(*n),
            None => Value::Null,
        };
        serde_json::json!({
            "id": self.id,
            "class": self.class,
            "peak_kib": self.peak_kib,
            "stop_kib": self.stop_kib,
            "owner_uid": self.owner_uid,
            "boot_id": self.boot_id,
            "unit": self.unit,
            "granted_at": self.granted_at,
            "state": match self.state { ResState::Pending => "pending", ResState::Armed => "armed" },
            "invocation_id": opt_str(&self.invocation_id),
            "cgroup": opt_str(&self.cgroup),
            "cgroup_inode": opt_u64(&self.cgroup_inode),
            "armed_at": opt_i64(&self.armed_at),
            "repo": opt_str(&self.repo),
            "work_id": opt_str(&self.work_id),
            "tasks_max": self.tasks_max,
        })
    }
}

/// The whole reservations file (version 2).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reservations {
    pub boot_id: String,
    pub items: Vec<Reservation>,
    /// Epoch seconds of the last admission (set by `push_pending` and by a
    /// blocking `admit --wait` admission under cooldown); `None` when unknown.
    pub last_admitted_at: Option<i64>,
}

impl Reservations {
    pub fn parse(content: &str) -> Option<Reservations> {
        let doc: Value = serde_json::from_str(content).ok()?;
        let obj = doc.as_object()?;
        let arr = obj.get("reservations")?.as_array()?;
        let boot_id = obj
            .get("boot_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let last_admitted_at = obj.get("last_admitted_at").and_then(Value::as_i64);
        let mut out = Reservations {
            boot_id,
            last_admitted_at,
            items: Vec::new(),
        };
        for entry in arr {
            let e = entry.as_object()?;
            let get_str = |k: &str| e.get(k).and_then(Value::as_str).map(str::to_string);
            let get_u64 = |k: &str| e.get(k).and_then(Value::as_u64);
            let id = get_str("id")?;
            let state = match get_str("state").as_deref() {
                Some("armed") => ResState::Armed,
                _ => ResState::Pending,
            };
            out.items.push(Reservation {
                id,
                class: get_str("class").unwrap_or_default(),
                peak_kib: get_u64("peak_kib").unwrap_or(0),
                stop_kib: get_u64("stop_kib").unwrap_or(0),
                owner_uid: u32::try_from(get_u64("owner_uid").unwrap_or(0)).unwrap_or(0),
                boot_id: get_str("boot_id").unwrap_or_default(),
                unit: get_str("unit").unwrap_or_default(),
                granted_at: e.get("granted_at").and_then(Value::as_i64).unwrap_or(0),
                state,
                invocation_id: get_str("invocation_id"),
                cgroup: get_str("cgroup"),
                cgroup_inode: get_u64("cgroup_inode"),
                armed_at: e.get("armed_at").and_then(Value::as_i64),
                repo: get_str("repo"),
                work_id: get_str("work_id"),
                tasks_max: get_u64("tasks_max").unwrap_or(0),
            });
        }
        Some(out)
    }

    pub fn to_value(&self) -> Value {
        let mut root = Map::new();
        root.insert("version".to_string(), Value::from(2u64));
        root.insert("boot_id".to_string(), Value::String(self.boot_id.clone()));
        root.insert(
            "reservations".to_string(),
            Value::Array(self.items.iter().map(Reservation::to_value).collect()),
        );
        root.insert(
            "last_admitted_at".to_string(),
            match self.last_admitted_at {
                Some(v) => Value::from(v),
                None => Value::Null,
            },
        );
        Value::Object(root)
    }

    pub fn find(&self, id: &str) -> Option<&Reservation> {
        self.items.iter().find(|r| r.id == id)
    }
}

pub fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The current boot id: `<proc_root>/sys/kernel/random/boot_id` trimmed; when a fake proc
/// root has none, the real `/proc` one; when there is none at all, empty.
pub fn current_boot_id(proc_root: &Path) -> String {
    let mut candidates = vec![proc_root.join("sys/kernel/random/boot_id")];
    let real = PathBuf::from("/proc/sys/kernel/random/boot_id");
    if !candidates.contains(&real) {
        candidates.push(real);
    }
    for p in candidates {
        if let Ok(c) = std::fs::read_to_string(&p) {
            let t = c.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
    }
    String::new()
}

/// The uid of `<proc_root>/self` (the runner), via metadata; 0 when unreadable.
pub fn self_uid(proc_root: &Path) -> u32 {
    std::fs::metadata(proc_root.join("self"))
        .map(|m| m.uid())
        .unwrap_or(0)
}

/// The caller's own cgroup path from `<proc_root>/self/cgroup`; empty when unreadable.
pub fn own_cgroup(proc_root: &Path) -> String {
    std::fs::read_to_string(proc_root.join("self").join("cgroup"))
        .ok()
        .and_then(|c| crate::admit::probe::parse_proc_self_cgroup(&c))
        .unwrap_or_default()
}

/// A random reservation id: 32 hex chars from `/dev/urandom` (std only).
pub fn new_id() -> String {
    let mut buf = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut buf);
    } else {
        // Fall back to time/pid mixing; still unique enough for a unit name.
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut x = n ^ (std::process::id() as u128).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        for b in &mut buf {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *b = (x >> 80) as u8;
        }
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// The unit name for a reservation id: the only scopes admit ever creates.
pub fn unit_for(id: &str) -> String {
    format!("cida-admit-{id}.scope")
}

/// The description `admit run` sets on the scope it creates.
pub fn expected_description(id: &str, class: &str) -> String {
    format!("cida admit {id} ({class})")
}

pub fn state_path(state_dir: &Path) -> PathBuf {
    state_dir.join("reservations.json")
}

fn lock_path(state_dir: &Path) -> PathBuf {
    state_dir.join("reservations.lock")
}

/// Load the file content: missing = empty; corrupt = moved to `.bad` when `mutate_bad`.
/// Returns the reservations (other-boot entries already dropped) and whether anything was
/// dropped or moved aside, i.e. whether the file on disk now disagrees with the value.
fn load_inner(state_dir: &Path, current_boot: &str, mutate_bad: bool) -> (Reservations, bool) {
    let path = state_path(state_dir);
    let content = match std::fs::read_to_string(&path) {
        Ok(c) => c,
        Err(_) => {
            return (
                Reservations {
                    boot_id: current_boot.to_string(),
                    last_admitted_at: None,
                    items: Vec::new(),
                },
                false,
            )
        }
    };
    match Reservations::parse(&content) {
        Some(mut res) => {
            let before = res.items.len();
            // A reboot never leaves a stale stop target: another boot's entries are dropped.
            // (An empty current boot id means "unknown"; drop nothing on that basis.)
            if !current_boot.is_empty() {
                res.items
                    .retain(|r| r.boot_id.is_empty() || r.boot_id == current_boot);
            }
            let dropped = res.items.len() != before || res.boot_id != current_boot;
            res.boot_id = current_boot.to_string();
            (res, dropped)
        }
        None => {
            if mutate_bad {
                let bad = state_dir.join("reservations.json.bad");
                let _ = std::fs::rename(&path, &bad);
            }
            (
                Reservations {
                    boot_id: current_boot.to_string(),
                    last_admitted_at: None,
                    items: Vec::new(),
                },
                mutate_bad,
            )
        }
    }
}

/// Write the reservations atomically: a temp file beside the target, then a rename.
pub fn save(state_dir: &Path, res: &Reservations) -> Result<(), String> {
    std::fs::create_dir_all(state_dir)
        .map_err(|e| format!("cannot create state directory {}: {e}", state_dir.display()))?;
    let target = state_path(state_dir);
    let tmp = state_dir.join(format!(".reservations.json.tmp{}", std::process::id()));
    let text = format!("{}\n", res.to_value());
    std::fs::write(&tmp, text).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &target).map_err(|e| {
        format!(
            "cannot rename {} to {}: {e}",
            tmp.display(),
            target.display()
        )
    })?;
    Ok(())
}

/// The one API for every read-modify-write of `reservations.json`: take the exclusive lock
/// on `reservations.lock`, load (dropping other-boot reservations), run `f`, save atomically
/// only when the closure changed something (or other-boot entries were dropped), unlock by
/// dropping the lock file handle. No code path loads/saves the file outside this API (the one
/// exception is [`peek_reservations`], a lock-free read-only snapshot: the file is replaced
/// by atomic rename, so a lock-free read is consistent and never blocks behind a writer).
pub fn with_reservations<R>(
    state_dir: &Path,
    current_boot: &str,
    f: impl FnOnce(&mut Reservations) -> R,
) -> Result<R, String> {
    std::fs::create_dir_all(state_dir)
        .map_err(|e| format!("cannot create state directory {}: {e}", state_dir.display()))?;
    // Read-only when it exists: locking needs no more, and a waiter watching the state directory
    // is not woken by its own attempt closing it.
    let lock_file = std::fs::File::open(lock_path(state_dir))
        .or_else(|_| {
            std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(lock_path(state_dir))
        })
        .map_err(|e| format!("cannot open {}: {e}", lock_path(state_dir).display()))?;
    lock_file
        .lock()
        .map_err(|e| format!("cannot lock {}: {e}", lock_path(state_dir).display()))?;
    let _guard = lock_file;
    let (mut res, dropped) = load_inner(state_dir, current_boot, true);
    let before = res.clone();
    let out = f(&mut res);
    if dropped || res != before {
        save(state_dir, &res)?;
    }
    Ok(out)
}

/// A lock-free read-only snapshot: loads without touching the file (no lock file created,
/// nothing rewritten, a corrupt file is not moved aside). Other-boot entries are dropped
/// in memory only. Used by every read-only path (the watcher's loads, `admit list`), so a
/// reader returns immediately even while a writer holds the reservations lock.
pub fn peek_reservations(state_dir: &Path, current_boot: &str) -> Reservations {
    load_inner(state_dir, current_boot, false).0
}

/// Push one `pending` reservation onto an already-locked [`Reservations`] and
/// return its id. This is the single construction both `admit run` (inside its
/// `with_reservations` closure) and the library `reserve` entry point use, so
/// there is one implementation of what a pending reservation is. The caller
/// holds the lock; this helper only appends.
pub fn push_pending(
    res: &mut Reservations,
    class: &str,
    peak_kib: u64,
    stop_kib: u64,
    owner_uid: u32,
    boot_id: &str,
    now: i64,
) -> String {
    push_pending_with_meta(
        res, class, peak_kib, stop_kib, owner_uid, boot_id, now, None, None, 0,
    )
}

/// [`push_pending`] with scope metadata: repository, work id and process ceiling.
#[allow(clippy::too_many_arguments)]
pub fn push_pending_with_meta(
    res: &mut Reservations,
    class: &str,
    peak_kib: u64,
    stop_kib: u64,
    owner_uid: u32,
    boot_id: &str,
    now: i64,
    repo: Option<String>,
    work_id: Option<String>,
    tasks_max: u64,
) -> String {
    let id = new_id();
    res.last_admitted_at = Some(now);
    res.items.push(Reservation {
        id: id.clone(),
        class: class.to_string(),
        peak_kib,
        stop_kib,
        owner_uid,
        boot_id: boot_id.to_string(),
        unit: unit_for(&id),
        granted_at: now,
        state: ResState::Pending,
        invocation_id: None,
        cgroup: None,
        cgroup_inode: None,
        armed_at: None,
        repo,
        work_id,
        tasks_max,
    });
    id
}

/// Drop pending reservations older than `reservation_ttl_s` since `granted_at`.
/// Returns whether anything was dropped.
pub fn prune_expired_pending(res: &mut Reservations, now: i64, ttl_s: u64) -> bool {
    let before = res.items.len();
    res.items.retain(|r| {
        !(r.state == ResState::Pending && now.saturating_sub(r.granted_at) > ttl_s as i64)
    });
    res.items.len() != before
}

/// The directory of a reservation's cgroup under `cgroup_root`.
pub fn cgroup_dir(cgroup_root: &Path, cgroup: &str) -> PathBuf {
    let rel = cgroup.strip_prefix('/').unwrap_or(cgroup);
    cgroup_root.join(rel)
}

/// `anon + shmem` of a cgroup directory (`memory.stat`, bytes to KiB); `None` when unreadable.
pub fn anon_shmem_kib(dir: &Path) -> Option<u64> {
    let content = std::fs::read_to_string(dir.join("memory.stat")).ok()?;
    let mut total: u64 = 0;
    let mut seen = false;
    for line in content.lines() {
        let mut fields = line.split_whitespace();
        match (fields.next(), fields.next()) {
            (Some("anon"), Some(v)) | (Some("shmem"), Some(v)) => {
                total = total.saturating_add(v.parse::<u64>().ok()?);
                seen = true;
            }
            _ => {}
        }
    }
    if seen {
        Some(total / 1024)
    } else {
        None
    }
}

/// What a scope has committed: `anon + shmem + swap` in KiB. This is the figure the stop is
/// judged on, because under `memory.high` the kernel swaps anonymous pages out instead of
/// letting them stay resident, so a runaway tree can sit at its threshold in RAM while its
/// real size keeps growing in swap.
pub fn committed_kib(dir: &Path) -> Option<u64> {
    let resident = anon_shmem_kib(dir)?;
    let swap = std::fs::read_to_string(dir.join("memory.swap.current"))
        .ok()
        .and_then(|c| c.trim().parse::<u64>().ok())
        .map_or(0, |b| b / 1024);
    Some(resident.saturating_add(swap))
}

/// `memory.swap.peak` of a cgroup directory in KiB (rounded up); 0 when the file is absent
/// (kernels before 6.5, or no swap accounting).
pub fn swap_peak_kib(dir: &Path) -> u64 {
    std::fs::read_to_string(dir.join("memory.swap.peak"))
        .ok()
        .and_then(|c| c.trim().parse::<u64>().ok())
        .map_or(0, |b| b.div_ceil(1024))
}

/// `pids.current` of a cgroup directory.
pub fn pids_current(dir: &Path) -> Option<u64> {
    std::fs::read_to_string(dir.join("pids.current"))
        .ok()
        .and_then(|c| c.trim().parse::<u64>().ok())
}

/// `pids.max` of a cgroup directory; `None` when absent, `"max"`, or unparseable.
pub fn pids_max(dir: &Path) -> Option<u64> {
    let c = std::fs::read_to_string(dir.join("pids.max")).ok()?;
    let t = c.trim();
    if t == "max" {
        return None;
    }
    t.parse::<u64>().ok()
}

/// `pids.peak` of a cgroup directory.
pub fn pids_peak(dir: &Path) -> Option<u64> {
    std::fs::read_to_string(dir.join("pids.peak"))
        .ok()
        .and_then(|c| c.trim().parse::<u64>().ok())
}

/// The `max <N>` counter from `pids.events`; `None` when absent or no such line.
pub fn pids_events_max(dir: &Path) -> Option<u64> {
    let content = std::fs::read_to_string(dir.join("pids.events")).ok()?;
    for line in content.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() == Some("max") {
            if let Some(v) = fields.next() {
                let n = v.parse::<u64>().ok()?;
                return Some(n);
            }
        }
    }
    None
}

/// `memory.peak` of a cgroup directory in KiB (rounded up from bytes).
pub fn memory_peak_kib(dir: &Path) -> Option<u64> {
    std::fs::read_to_string(dir.join("memory.peak"))
        .ok()
        .and_then(|c| c.trim().parse::<u64>().ok())
        .map(|bytes| bytes.div_ceil(1024))
}

/// `memory.current` of a cgroup directory in KiB.
pub fn memory_current_kib(dir: &Path) -> Option<u64> {
    std::fs::read_to_string(dir.join("memory.current"))
        .ok()
        .and_then(|c| c.trim().parse::<u64>().ok())
        .map(|b| b / 1024)
}

/// What the reservations count against the budget now, in KiB:
/// pending (not expired) counts its full peak; armed counts `max(0, peak - used)` only for
/// `growth_window_s` after `armed_at`, and 0 after the window or when the cgroup is gone.
pub fn count_reserved_kib(
    res: &Reservations,
    settings: &Settings,
    now: i64,
    cgroup_root: &Path,
) -> u64 {
    // Seats of other processes (see `crate::admit::seats`). Unreadable = no room at all.
    let recorded = |id: &str| res.find(id).is_some();
    let own = own(res, settings, now, cgroup_root);
    match settings
        .seats
        .count_kib(&recorded, own, now, settings.growth_window_s)
    {
        Ok(kib) => kib.saturating_add(own.kib),
        Err(e) => {
            crate::admit::seats_refusal(&e);
            u64::MAX
        }
    }
}

/// What the reservations of this account's own `reservations.json` count, and whether any of them
/// stands for work that is running or about to.
pub fn own(res: &Reservations, settings: &Settings, now: i64, cgroup_root: &Path) -> seats::Own {
    let mut total: u64 = 0;
    let mut live = false;
    for r in &res.items {
        match r.state {
            ResState::Pending => {
                if now.saturating_sub(r.granted_at) <= settings.reservation_ttl_s as i64 {
                    live = true;
                    total = total.saturating_add(r.peak_kib);
                }
            }
            ResState::Armed => {
                let Some(armed_at) = r.armed_at else { continue };
                let Some(cgroup) = r.cgroup.as_deref() else {
                    continue;
                };
                let dir = cgroup_dir(cgroup_root, cgroup);
                if !dir.exists() {
                    continue;
                }
                live = true;
                if now.saturating_sub(armed_at) > settings.growth_window_s as i64 {
                    continue;
                }
                match anon_shmem_kib(&dir) {
                    Some(used) => total = total.saturating_add(r.peak_kib.saturating_sub(used)),
                    None => total = total.saturating_add(r.peak_kib),
                }
            }
        }
    }
    seats::Own { kib: total, live }
}

/// Remove one reservation by id under the lock; `true` when it was there.
pub fn remove_id(state_dir: &Path, current_boot: &str, id: &str) -> Result<bool, String> {
    with_reservations(state_dir, current_boot, |res| {
        let before = res.items.len();
        res.items.retain(|r| r.id != id);
        res.items.len() != before
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str) -> TempDir {
            let n = NEXT.fetch_add(1, Ordering::SeqCst);
            let dir = std::env::temp_dir().join(format!(
                "cida-admit-resv2-{}-{name}-{n}",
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
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn committed_counts_swap_because_memory_high_swaps_a_runaway_out() {
        let t = TempDir::new("committed");
        std::fs::write(
            t.path().join("memory.stat"),
            "anon 104857600\nfile 5\nshmem 0\n",
        )
        .expect("stat");
        // no swap file: committed is anon + shmem only (100 MiB)
        assert_eq!(committed_kib(t.path()), Some(102400));
        std::fs::write(t.path().join("memory.swap.current"), "314572800\n").expect("swap");
        // 100 MiB resident + 300 MiB swapped = 400 MiB
        assert_eq!(committed_kib(t.path()), Some(409600));
    }

    /// A clock the test sets by hand.
    struct FakeClock(Rc<Cell<i64>>);
    impl FakeClock {
        fn now(&self) -> i64 {
            self.0.get()
        }
        fn set(&self, t: i64) {
            self.0.set(t);
        }
    }

    fn pending(id: &str, granted_at: i64, boot: &str) -> Reservation {
        Reservation {
            id: id.to_string(),
            class: "builder".to_string(),
            peak_kib: 3 * 1024 * 1024,
            stop_kib: 0,
            owner_uid: 1000,
            boot_id: boot.to_string(),
            unit: unit_for(id),
            granted_at,
            state: ResState::Pending,
            invocation_id: None,
            cgroup: None,
            cgroup_inode: None,
            armed_at: None,
            repo: None,
            work_id: None,
            tasks_max: 0,
        }
    }

    fn armed(id: &str, armed_at: i64, boot: &str) -> Reservation {
        let mut r = pending(id, armed_at - 10, boot);
        r.state = ResState::Armed;
        r.invocation_id = Some("inv-1".to_string());
        r.cgroup = Some(format!("/user.slice/u/{}", unit_for(id)));
        r.armed_at = Some(armed_at);
        r
    }

    #[test]
    fn parse_round_trip() {
        let res = Reservations {
            boot_id: "boot-a".to_string(),
            last_admitted_at: None,
            items: vec![pending("id1", 100, "boot-a"), armed("id2", 200, "boot-a")],
        };
        let again = Reservations::parse(&res.to_value().to_string()).expect("parse");
        assert_eq!(again, res);
    }

    #[test]
    fn other_boot_reservations_dropped_on_load_and_file_rewritten() {
        let t = TempDir::new("boot");
        save(
            t.path(),
            &Reservations {
                boot_id: "old-boot".to_string(),
                last_admitted_at: None,
                items: vec![
                    pending("old", 100, "old-boot"),
                    pending("new", 100, "new-boot"),
                ],
            },
        )
        .expect("save");
        let got = with_reservations(t.path(), "new-boot", |r| r.clone()).expect("with");
        assert_eq!(got.items.len(), 1);
        assert_eq!(got.items[0].id, "new");
        let on_disk =
            Reservations::parse(&std::fs::read_to_string(state_path(t.path())).expect("read"))
                .expect("parse");
        assert_eq!(on_disk.items.len(), 1);
        assert_eq!(on_disk.boot_id, "new-boot");
    }

    #[test]
    fn corrupt_file_moved_aside() {
        let t = TempDir::new("corrupt");
        std::fs::write(state_path(t.path()), "garbage").expect("w");
        let got = with_reservations(t.path(), "b", |r| r.clone()).expect("with");
        assert!(got.items.is_empty());
        assert_eq!(
            std::fs::read_to_string(t.path().join("reservations.json.bad")).expect("bad"),
            "garbage"
        );
    }

    #[test]
    fn counts_pending_armed_window_and_gone() {
        let t = TempDir::new("count");
        let cg_root = t.path().join("cgroup");
        let clock = FakeClock(Rc::new(Cell::new(1100)));
        let settings = Settings::default();
        // pending fresh: full peak
        let mut res = Reservations {
            boot_id: "b".to_string(),
            last_admitted_at: None,
            items: vec![pending("p1", 1000, "b")],
        };
        assert_eq!(
            count_reserved_kib(&res, &settings, clock.now(), &cg_root),
            3 * 1024 * 1024
        );
        // pending expired (>300s): 0
        clock.set(1301);
        assert_eq!(
            count_reserved_kib(&res, &settings, clock.now(), &cg_root),
            0
        );
        assert!(prune_expired_pending(&mut res, clock.now(), 300));
        assert!(res.items.is_empty());

        // armed inside growth window: peak - used (used 2.5 GiB of 3 GiB -> 0.5 GiB)
        let a = armed("a1", 1000, "b");
        let dir = cg_root.join("user.slice/u").join(unit_for("a1"));
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(
            dir.join("memory.stat"),
            format!("anon {}\nshmem 0\n", 2560u64 * 1024 * 1024),
        )
        .expect("w");
        let res = Reservations {
            boot_id: "b".to_string(),
            last_admitted_at: None,
            items: vec![a.clone()],
        };
        clock.set(1500); // slow starter, still inside the 900s window: still counted
        assert_eq!(
            count_reserved_kib(&res, &settings, clock.now(), &cg_root),
            (0.5 * 1048576.0) as u64
        );
        // after the window: 0
        clock.set(1901);
        assert_eq!(
            count_reserved_kib(&res, &settings, clock.now(), &cg_root),
            0
        );
        // cgroup gone inside the window: 0
        clock.set(1500);
        std::fs::remove_dir_all(&dir).expect("rm");
        assert_eq!(
            count_reserved_kib(&res, &settings, clock.now(), &cg_root),
            0
        );
    }

    #[test]
    fn peek_returns_while_writer_holds_the_lock() {
        // One thread holds a `with_reservations` critical section; a `peek`-based read on another
        // thread must return while it still does.
        let t = TempDir::new("peekfast");
        let state = t.path().to_path_buf();
        save(
            &state,
            &Reservations {
                boot_id: "b".to_string(),
                last_admitted_at: None,
                items: vec![pending("p1", 100, "b")],
            },
        )
        .expect("save");
        let started = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let started2 = started.clone();
        // The writer holds the lock until it is told: a read that waits for the lock is then told
        // apart from a slow one without a time bound that a loaded machine can miss.
        let (release, until_released) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let mut told = false;
            let _ = with_reservations(&state, "b", |_| {
                started2.store(true, Ordering::SeqCst);
                told = until_released
                    .recv_timeout(std::time::Duration::from_secs(60))
                    .is_ok();
            });
            told
        });
        // Wait until the writer is inside the critical section.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !started.load(Ordering::SeqCst) {
            assert!(std::time::Instant::now() < deadline, "writer never started");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let got = peek_reservations(t.path(), "b");
        let _ = release.send(());
        assert_eq!(got.items.len(), 1);
        assert!(
            handle.join().expect("writer"),
            "peek returned only after the writer had given up the lock"
        );
    }

    #[test]
    fn old_v2_without_scope_meta_defaults_cleanly() {
        let text = r#"{"version":2,"boot_id":"b","reservations":[{"id":"x","class":"compile","peak_kib":1024,"stop_kib":0,"owner_uid":1000,"boot_id":"b","unit":"cida-admit-x.scope","granted_at":10,"state":"pending"}],"last_admitted_at":null}"#;
        let got = Reservations::parse(text).expect("old v2 parses");
        assert_eq!(got.items[0].repo, None);
        assert_eq!(got.items[0].work_id, None);
        assert_eq!(got.items[0].tasks_max, 0);
    }

    #[test]
    fn scope_meta_round_trips() {
        let mut r = pending("id1", 100, "boot-a");
        r.repo = Some("example/repo".to_string());
        r.work_id = Some("step-7".to_string());
        r.tasks_max = 42;
        let res = Reservations {
            boot_id: "boot-a".to_string(),
            last_admitted_at: None,
            items: vec![r],
        };
        let again = Reservations::parse(&res.to_value().to_string()).expect("parse");
        assert_eq!(again, res);
        assert_eq!(again.items[0].repo.as_deref(), Some("example/repo"));
        assert_eq!(again.items[0].work_id.as_deref(), Some("step-7"));
        assert_eq!(again.items[0].tasks_max, 42);
    }

    #[test]
    fn cgroup_pids_and_memory_peak_readers() {
        let t = TempDir::new("pids");
        let dir = t.path().to_path_buf();
        assert_eq!(pids_current(&dir), None);
        assert_eq!(pids_max(&dir), None);
        assert_eq!(pids_peak(&dir), None);
        assert_eq!(pids_events_max(&dir), None);
        assert_eq!(memory_peak_kib(&dir), None);
        std::fs::write(dir.join("pids.current"), "17\n").expect("w");
        std::fs::write(dir.join("pids.peak"), "99\n").expect("w");
        std::fs::write(dir.join("pids.events"), "oom_kill 0\n").expect("w");
        assert_eq!(pids_current(&dir), Some(17));
        assert_eq!(pids_peak(&dir), Some(99));
        assert_eq!(pids_events_max(&dir), None);
        std::fs::write(dir.join("pids.events"), "max 0\n").expect("w");
        assert_eq!(pids_events_max(&dir), Some(0));
        std::fs::write(dir.join("pids.events"), "max 17\n").expect("w");
        assert_eq!(pids_events_max(&dir), Some(17));
        std::fs::write(dir.join("pids.max"), "2500\n").expect("w");
        assert_eq!(pids_max(&dir), Some(2500));
        std::fs::write(dir.join("pids.max"), "max\n").expect("w");
        assert_eq!(pids_max(&dir), None);
        std::fs::write(dir.join("pids.current"), "bogus\n").expect("w");
        assert_eq!(pids_current(&dir), None);
        std::fs::write(dir.join("memory.peak"), "3145728\n").expect("w");
        assert_eq!(memory_peak_kib(&dir), Some(3072));
        std::fs::write(dir.join("memory.peak"), "1025\n").expect("w");
        assert_eq!(memory_peak_kib(&dir), Some(2));
        std::fs::write(dir.join("memory.peak"), "max\n").expect("w");
        assert_eq!(memory_peak_kib(&dir), None);
    }

    #[test]
    fn new_id_is_32_hex_and_unit_matches() {
        let id = new_id();
        assert_eq!(id.len(), 32);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(unit_for(&id), format!("cida-admit-{id}.scope"));
        assert_ne!(new_id(), new_id());
    }
}
