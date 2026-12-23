//! Seats: a reservation that belongs to a live process, visible to every account of a machine.
//!
//! A seat is one file `<id>.seat` in the seat directory, on which the process that owns the
//! reservation holds an exclusive `flock` for as long as it lives. The kernel drops that lock when
//! the process ends, however it ends, so a seat needs no timer and no release: a file that can be
//! locked is a dead seat. The lock is the liveness test rather than the pid, because a pid cannot
//! be checked from another pid namespace (two containers) or under `hidepid`; pid and start time
//! are written into the seat so that a reader can name the holder.
//!
//! The seat directory is the machine's shared directory when one is configured (`--shared-dir`,
//! `$CIDA_ADMIT_SHARED_DIR`, the config key `shared_dir`, or the one line of
//! [`MACHINE_FILE`]), else `<state dir>/seats`. A shared directory is never created here and never
//! replaced by a private one: when it is configured and cannot be used, nothing is admitted.
//! Every account that may admit needs write access to it (a group, setgid, no sticky bit, so a
//! dead seat of another account can be removed), and containers of one machine see the same
//! seats when the same local directory is bind-mounted into each of them.
//!
//! Check and reservation are one step under [`gate`] (`gate.lock` in the seat directory).
//! Readers do not take the gate, so a seat file is never changed: a new content is written to a
//! file of its own, locked, and renamed over the seat.
//!
//! Order: a seat is waiting or running. Waiters are ordered by (priority, arrival, id); priority 0
//! is the queue's batch work, 1 everybody else. A caller counts the peaks of the waiters ahead of
//! it, so nobody takes the room a waiter ahead is waiting for.

use std::fs::{File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::os::fd::AsFd as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// The machine's own setting: one line, the absolute path of the shared directory.
pub const MACHINE_FILE: &str = "/etc/cida/shared-dir";

/// The environment variable that names the seat of the enclosing `admit run` or booked `nix`.
pub const HELD_ENV: &str = "CIDA_ADMIT_HELD";

/// The priority of the queue's batch work, and of everybody else.
pub const PRIO_QUEUE: u8 = 0;
pub const PRIO_NORMAL: u8 = 1;

/// A position in the order of the waiters.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Place {
    pub prio: u8,
    pub ticket: u64,
    pub id: String,
}

/// What a caller sees of the seats; set by the entry point, not a config key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct View {
    /// The seat directory; `None` = no seats are counted (a library caller that set none).
    pub dir: Option<PathBuf>,
    /// The directory is the machine's shared one: it must exist. One of its own may not yet.
    pub shared: bool,
    /// The caller's own place; `None` = newest of all, behind every waiter.
    pub me: Option<Place>,
    /// The seat of an enclosing run that is smaller than this request: it is part of the same
    /// process tree, so it is not counted against it, and the queue is not waited in (the
    /// waiters may be waiting for that very run to end).
    pub inside: Option<String>,
}

/// One seat as read from the directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seat {
    pub place: Place,
    pub class: String,
    pub peak_kib: u64,
    /// Epoch seconds since which it runs; `None` while it waits.
    pub since: Option<i64>,
    pub pid: u32,
    pub uid: u32,
    pub host: String,
}

/// A seat held by this process. Dropping it removes the file and releases the lock.
pub struct Held {
    path: PathBuf,
    file: File,
    pub seat: Seat,
}

impl Drop for Held {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The exclusive lock under which check and reservation happen.
pub struct Gate {
    _file: File,
}

/// The configured shared directory: `explicit` (flag, environment, config key) first, else the
/// machine file. `machine_file` is `None` when none is to be read.
pub fn configured(
    explicit: Option<&str>,
    machine_file: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    let (text, source) = match explicit {
        Some(v) => (v.to_string(), "the shared directory setting".to_string()),
        None => {
            let Some(file) = machine_file else {
                return Ok(None);
            };
            match std::fs::read_to_string(file) {
                Ok(c) => (c, file.display().to_string()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(format!("cannot read {}: {e}", file.display())),
            }
        }
    };
    let path = PathBuf::from(text.trim());
    if !path.is_absolute() {
        return Err(format!("{source} does not name an absolute path"));
    }
    Ok(Some(path))
}

/// Make sure the seat directory can be used. A shared one must exist already.
pub fn prepare(dir: &Path, shared: bool) -> Result<(), String> {
    if !shared {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    std::fs::read_dir(dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    gate(dir).map(drop)
}

/// Create a file for every account that may use the directory, whatever this process's umask is.
fn create_for_all(path: &Path) -> std::io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o660)
        .open(path)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o660))?;
    Ok(file)
}

/// Take the gate: blocks until no other caller is between its check and its reservation.
pub fn gate(dir: &Path) -> Result<Gate, String> {
    let path = dir.join("gate.lock");
    let file = match create_for_all(&path) {
        Ok(f) => f,
        // Read-only is enough to lock, and its close wakes no waiter watching the directory.
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => OpenOptions::new()
            .read(true)
            .open(&path)
            .map_err(|e| format!("cannot open {}: {e}", path.display()))?,
        Err(e) => return Err(format!("cannot create {}: {e}", path.display())),
    };
    file.lock()
        .map_err(|e| format!("cannot lock {}: {e}", path.display()))?;
    Ok(Gate { _file: file })
}

fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// The start time of a process (field 22 of its `stat`), 0 when unreadable.
fn start_of(pid: u32) -> u64 {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| {
            let rest = s.rsplit_once(") ")?.1;
            rest.split_whitespace().nth(19)?.parse().ok()
        })
        .unwrap_or(0)
}

fn to_text(s: &Seat) -> String {
    let doc = serde_json::json!({
        "prio": s.place.prio, "ticket": s.place.ticket, "class": s.class,
        "peak_kib": s.peak_kib, "since": s.since, "pid": s.pid,
        "pid_start": start_of(s.pid), "uid": s.uid, "host": s.host,
    });
    format!("{doc}\n")
}

fn parse(id: &str, text: &str) -> Option<Seat> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    let num = |k: &str| v.get(k).and_then(serde_json::Value::as_u64);
    let text_of = |k: &str| v.get(k).and_then(serde_json::Value::as_str);
    Some(Seat {
        place: Place {
            prio: u8::try_from(num("prio")?).ok()?,
            ticket: num("ticket")?,
            id: id.to_string(),
        },
        class: text_of("class")?.to_string(),
        peak_kib: num("peak_kib")?,
        since: v.get("since").and_then(serde_json::Value::as_i64),
        pid: u32::try_from(num("pid")?).ok()?,
        uid: u32::try_from(num("uid")?).ok()?,
        host: text_of("host").unwrap_or_default().to_string(),
    })
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|h| h.trim().to_string())
        .unwrap_or_default()
}

/// The pids of this process's parents, up to init.
fn ancestors() -> Vec<u32> {
    let mut out = Vec::new();
    let mut pid = std::process::id();
    while let Some(parent) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| {
            let rest = s.rsplit_once(") ")?.1;
            rest.split_whitespace().nth(1)?.parse::<u32>().ok()
        })
        .filter(|p| *p > 1)
    {
        out.push(parent);
        pid = parent;
    }
    out
}

/// The run this process is inside of: the running seat that [`HELD_ENV`] names, or one held by a
/// parent process of this host (the environment may have been cleared, `env -i`). The largest.
pub fn enclosing(seats: Vec<Seat>, named: Option<&str>) -> Option<Seat> {
    let parents = ancestors();
    let host = hostname();
    seats
        .into_iter()
        .filter(|s| {
            s.since.is_some()
                && (named == Some(s.place.id.as_str())
                    || (s.host == host && parents.contains(&s.pid)))
        })
        .max_by_key(|s| s.peak_kib)
}

/// Take a waiting seat. Call it under [`gate`].
pub fn take(
    dir: &Path,
    id: &str,
    prio: u8,
    class: &str,
    peak_kib: u64,
    uid: u32,
) -> Result<Held, String> {
    let path = dir.join(format!("{id}.seat"));
    let seat = Seat {
        place: Place {
            prio,
            ticket: now_ns(),
            id: id.to_string(),
        },
        class: class.to_string(),
        peak_kib,
        since: None,
        pid: std::process::id(),
        uid,
        host: hostname(),
    };
    let file = publish(&path, &seat)?;
    Ok(Held { path, file, seat })
}

/// Put `seat` at `path` in one step: a locked and complete file renamed into place. Returns the
/// file, whose lock is the reservation. Call it under [`gate`].
fn publish(path: &Path, seat: &Seat) -> Result<File, String> {
    let tmp = path.with_extension("tmp");
    let fail = |e: std::io::Error| format!("cannot write {}: {e}", path.display());
    let _ = std::fs::remove_file(&tmp);
    let mut file = create_for_all(&tmp).map_err(fail)?;
    let done = file
        .lock()
        .and_then(|()| file.write_all(to_text(seat).as_bytes()))
        .and_then(|()| std::fs::rename(&tmp, path));
    if let Err(e) = done {
        let _ = std::fs::remove_file(&tmp);
        return Err(fail(e));
    }
    Ok(file)
}

impl Held {
    /// The seat is admitted. Call it under [`gate`].
    pub fn run(&mut self, now: i64) -> Result<(), String> {
        let mut seat = self.seat.clone();
        seat.since = Some(now);
        self.file = publish(&self.path, &seat)?;
        self.seat = seat;
        Ok(())
    }

    /// Carry the seat across `exec`: the program that replaces this process keeps the lock, so
    /// the reservation stays with the same pid and start time and ends with it. The file stays
    /// behind as a dead seat and is removed by a later [`sweep`].
    pub fn keep_across_exec(self) -> Result<(), String> {
        rustix::io::fcntl_setfd(self.file.as_fd(), rustix::io::FdFlags::empty())
            .map_err(|e| format!("cannot keep the seat across exec: {e}"))?;
        std::mem::forget(self);
        Ok(())
    }
}

/// The files of the directory with the extension `ext`.
fn named(dir: &Path, ext: &str) -> Result<Vec<PathBuf>, String> {
    let entries =
        std::fs::read_dir(dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    let mut out = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|e| format!("cannot read {}: {e}", dir.display()))?
            .path();
        if path.extension().and_then(|e| e.to_str()) == Some(ext) {
            out.push(path);
        }
    }
    Ok(out)
}

/// The file at `path`, opened, and whether a process holds its lock; `None` when there is none.
fn open_tested(path: &Path) -> Result<Option<(File, bool)>, String> {
    loop {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed())
            .open(path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("cannot open {}: {e}", path.display())),
        };
        // A shared lock: two readers never take each other for a holder.
        match file.try_lock_shared() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(Some((file, true))),
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(format!("cannot test {}: {e}", path.display()))
            }
        }
        // Unlocked: dead, unless the holder has just renamed a new content over this one.
        let here = file.metadata().map(|m| m.ino());
        match (here, std::fs::symlink_metadata(path)) {
            (Ok(here), Ok(there)) if here != there.ino() => {}
            (_, Err(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            _ => return Ok(Some((file, false))),
        }
    }
}

/// The live seats. Read-only; a live seat that cannot be read is an error, never "no seat".
pub fn scan(dir: &Path) -> Result<Vec<Seat>, String> {
    let mut out = Vec::new();
    for path in named(dir, "seat")? {
        let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some((mut file, true)) = open_tested(&path)? else {
            continue;
        };
        let mut text = String::new();
        file.read_to_string(&mut text)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        out.push(parse(id, &text).ok_or_else(|| format!("{} is not a seat", path.display()))?);
    }
    out.sort_by(|a, b| a.place.cmp(&b.place));
    Ok(out)
}

/// Remove the seats whose holder is gone, and what a holder that died while writing left. Call it
/// under [`gate`], so that a seat being created is never taken for a dead one.
pub fn sweep(dir: &Path) {
    for ext in ["seat", "tmp"] {
        for path in named(dir, ext).unwrap_or_default() {
            if let Ok(Some((_, false))) = open_tested(&path) {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

impl View {
    /// The peaks that count against a new admission, in KiB: running seats inside their growth
    /// window and waiting seats ahead of the caller. `recorded` names the reservations that the
    /// caller's own `reservations.json` already counts.
    pub fn count_kib(
        &self,
        recorded: &dyn Fn(&str) -> bool,
        now: i64,
        growth_window_s: u64,
    ) -> Result<u64, String> {
        let Some(dir) = &self.dir else {
            return Ok(0);
        };
        if !self.shared && !dir.exists() {
            return Ok(0);
        }
        let mut total: u64 = 0;
        for seat in scan(dir)? {
            let id = seat.place.id.as_str();
            if recorded(id) || self.inside.as_deref() == Some(id) {
                continue;
            }
            if self.me.as_ref().is_some_and(|me| me.id == id) {
                continue;
            }
            let counts = match seat.since {
                Some(since) => now.saturating_sub(since) <= growth_window_s as i64,
                None => self.inside.is_none() && self.me.as_ref().is_none_or(|me| seat.place < *me),
            };
            if counts {
                total = total.saturating_add(seat.peak_kib);
            }
        }
        Ok(total)
    }

    /// How many seats run or wait ahead of the caller (the running slots of a floor). Seats that
    /// cannot be read are as many as can be: no floor is owed then.
    pub fn ahead(&self) -> u64 {
        let Some(dir) = &self.dir else {
            return 0;
        };
        if !self.shared && !dir.exists() {
            return 0;
        }
        let Ok(seats) = scan(dir) else {
            return u64::MAX;
        };
        seats
            .iter()
            .filter(|s| {
                let id = s.place.id.as_str();
                self.inside.as_deref() != Some(id)
                    && self.me.as_ref().is_none_or(|me| me.id != id)
                    && (s.since.is_some() || self.me.as_ref().is_none_or(|me| s.place < *me))
            })
            .count() as u64
    }
}
