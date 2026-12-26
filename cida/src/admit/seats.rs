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
//! is a landing check (the queue's batch work), 1 normal work, 2 background work. A caller counts
//! the peaks of the waiters ahead of it, so nobody takes the room a waiter ahead is waiting for.
//!
//! A waiter that does not fit now holds nobody back who asks for less: a smaller request passes it.
//! Each such start is counted in `<id>.passed` beside the seat, and after [`PASSES`] of them
//! a smaller request passes it only when it cannot delay it: the waiter, the request and whatever started
//! after the waiter came and still runs fit together into what is there once the older runs have ended. So
//! the waiter waits for nothing but what ran before it, and the memory beside an old long run is not left
//! idle. What has run longer than the growth window is taken to give back the peak it declared.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read as _, Write as _};
use std::os::fd::AsFd as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The machine's own setting: one line, the absolute path of the shared directory.
pub const MACHINE_FILE: &str = "/etc/cida/shared-dir";

/// The environment variable that names the seat of the enclosing `admit run` or booked `nix`.
pub const HELD_ENV: &str = "CIDA_ADMIT_HELD";

/// The priority of the queue's batch work, and of everybody else.
pub const PRIO_QUEUE: u8 = 0;
pub const PRIO_NORMAL: u8 = 1;
pub const PRIO_BACKGROUND: u8 = 2;

/// How often a waiter that does not fit is passed by smaller ones. A count, not a time: it is the
/// one rule that a test can state, and it bounds the delay to the run time of that many smaller
/// jobs. Eight lets one full round of small builders go by on one machine.
pub const PASSES: u32 = 8;

/// What the caller's check knows about room, for the passing rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Room {
    /// What new work may take before anything reserved comes off, in KiB (`admit::free_kib`).
    pub free_kib: u64,
    /// What the caller asks for, in KiB.
    pub want_kib: u64,
}

/// The reservations of the caller's own `reservations.json` (`reservations::own`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Own {
    pub kib: u64,
    pub live: bool,
}

/// What the waiters ahead of a caller are measured against.
struct Standing {
    /// The peaks of the running seats that count and are not in the caller's own reservations.
    running_kib: u64,
    /// Any seat or own reservation is running.
    busy: bool,
    waiting: Vec<Seat>,
    /// Every other seat that runs, whether it counts or not.
    runs: Vec<Seat>,
    /// The peaks of the runs older than the growth window: theirs comes back when they end.
    old_kib: u64,
    /// What the caller's own reservations hold that no seat shows to be running.
    unseated_kib: u64,
}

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
    /// `None` = the caller passes nobody.
    pub room: Option<Room>,
}

/// One seat as read from the directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seat {
    pub place: Place,
    pub class: String,
    pub peak_kib: u64,
    /// What has to be free for it to start: the peak, and what its holder keeps free besides.
    pub needs_kib: u64,
    /// Epoch seconds since which it runs; `None` while it waits.
    pub since: Option<i64>,
    /// When it started to run, in the unit of [`Place::ticket`]; 0 while it waits.
    pub began: u64,
    pub pid: u32,
    /// A process that is this one, or below it, is inside this run; 0 = none. The holder itself,
    /// but the job's own process for a seat that `cida run` holds for one of its jobs.
    pub under: u32,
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
pub(crate) fn create_for_all(path: &Path) -> std::io::Result<File> {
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
    let (file, path) = gate_file(dir)?;
    file.lock()
        .map_err(|e| format!("cannot lock {}: {e}", path.display()))?;
    Ok(Gate { _file: file })
}

/// [`gate`] for a caller that has something to lose by waiting: it gives up after `limit`.
pub(crate) fn gate_within(dir: &Path, limit: Duration) -> Result<Gate, String> {
    let (file, path) = gate_file(dir)?;
    let end = Instant::now() + limit;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Gate { _file: file }),
            Err(TryLockError::WouldBlock) if Instant::now() < end => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(format!("cannot lock {}: {e}", path.display())),
        }
    }
}

fn gate_file(dir: &Path) -> Result<(File, PathBuf), String> {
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
    Ok((file, path))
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
        "peak_kib": s.peak_kib, "needs_kib": s.needs_kib, "since": s.since, "began": s.began, "pid": s.pid, "under": s.under,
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
        needs_kib: num("needs_kib").or_else(|| num("peak_kib"))?,
        since: v.get("since").and_then(serde_json::Value::as_i64),
        // A seat of an earlier version says only the second.
        began: num("began").unwrap_or_else(|| {
            let since = v.get("since").and_then(serde_json::Value::as_u64);
            since.map_or(0, |s| s.saturating_mul(1_000_000_000))
        }),
        pid: u32::try_from(num("pid")?).ok()?,
        under: u32::try_from(num("under").or_else(|| num("pid"))?).ok()?,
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

/// The run this process is inside of: the running seat that [`HELD_ENV`] names, else the largest
/// one whose process is a parent of this one on this host (the environment may have been cleared,
/// `env -i`).
pub fn enclosing(seats: Vec<Seat>, named: Option<&str>) -> Option<Seat> {
    let running = |seat: &Seat| seat.since.is_some();
    if let Some(seat) = seats
        .iter()
        .find(|s| running(s) && named == Some(s.place.id.as_str()))
    {
        return Some(seat.clone());
    }
    let parents = ancestors();
    let host = hostname();
    let me = std::process::id();
    seats
        .into_iter()
        .filter(|s| {
            running(s)
                && s.host == host
                && (parents.contains(&s.under) || (s.under == me && s.under != s.pid))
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
        needs_kib: peak_kib,
        since: None,
        began: 0,
        pid: std::process::id(),
        under: std::process::id(),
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
    /// What a waiting seat asks for now; it keeps its place. Call it under [`gate`].
    pub fn asks(&mut self, peak_kib: u64, needs_kib: u64) -> Result<(), String> {
        if (self.seat.peak_kib, self.seat.needs_kib) == (peak_kib, needs_kib) {
            return Ok(());
        }
        let mut seat = self.seat.clone();
        (seat.peak_kib, seat.needs_kib) = (peak_kib, needs_kib);
        self.file = publish(&self.path, &seat)?;
        self.seat = seat;
        Ok(())
    }

    /// Whose processes are inside this run (see [`Seat::under`]). Call it under [`gate`].
    pub fn covers(&mut self, under: u32) -> Result<(), String> {
        let mut seat = self.seat.clone();
        seat.under = under;
        self.file = publish(&self.path, &seat)?;
        self.seat = seat;
        Ok(())
    }

    /// The seat is admitted. Call it under [`gate`].
    pub fn run(&mut self, now: i64) -> Result<(), String> {
        let mut seat = self.seat.clone();
        seat.since = Some(now);
        seat.began = now_ns();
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
    for path in named(dir, "passed").unwrap_or_default() {
        if !path.with_extension("seat").exists() {
            let _ = std::fs::remove_file(path);
        }
    }
    for ext in ["seat", "tmp"] {
        for path in named(dir, ext).unwrap_or_default() {
            if let Ok(Some((_, false))) = open_tested(&path) {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

impl View {
    /// The peaks of other seats that count against a new admission, in KiB: running seats inside
    /// their growth window and waiting seats ahead of the caller. `recorded` names the
    /// reservations that the caller's own `reservations.json` already counts, `own` says what
    /// those come to.
    pub fn count_kib(
        &self,
        recorded: &dyn Fn(&str) -> bool,
        own: Own,
        now: i64,
        growth_window_s: u64,
    ) -> Result<u64, String> {
        let Some(dir) = &self.dir else {
            return Ok(0);
        };
        if !self.shared && !dir.exists() {
            return Ok(0);
        }
        let standing = self.standing(dir, recorded, own, now, growth_window_s)?;
        let passed = self.passable(dir, &standing, own);
        Ok(standing
            .waiting
            .iter()
            .filter(|seat| !passed.contains(&seat.place.id))
            .fold(standing.running_kib, |total, seat| {
                total.saturating_add(seat.peak_kib)
            }))
    }

    fn standing(
        &self,
        dir: &Path,
        recorded: &dyn Fn(&str) -> bool,
        own: Own,
        now: i64,
        growth_window_s: u64,
    ) -> Result<Standing, String> {
        let mut out = Standing {
            running_kib: 0,
            busy: own.live,
            waiting: Vec::new(),
            runs: Vec::new(),
            old_kib: 0,
            unseated_kib: own.kib,
        };
        for seat in scan(dir)? {
            let id = seat.place.id.as_str();
            if self.me.as_ref().is_some_and(|me| me.id == id) {
                continue;
            }
            out.busy |= seat.since.is_some();
            if let Some(since) = seat.since {
                if now.saturating_sub(since) > growth_window_s as i64 {
                    out.old_kib = out.old_kib.saturating_add(seat.peak_kib);
                }
                if recorded(id) {
                    out.unseated_kib = out.unseated_kib.saturating_sub(seat.peak_kib);
                }
                if self.inside.as_deref() != Some(id) {
                    out.runs.push(seat.clone());
                }
            }
            if recorded(id) || self.inside.as_deref() == Some(id) {
                continue;
            }
            match seat.since {
                Some(since) if now.saturating_sub(since) <= growth_window_s as i64 => {
                    out.running_kib = out.running_kib.saturating_add(seat.peak_kib);
                }
                Some(_) => {}
                None if self.inside.is_none()
                    && self.me.as_ref().is_none_or(|me| seat.place < *me) =>
                {
                    out.waiting.push(seat);
                }
                None => {}
            }
        }
        Ok(out)
    }

    /// The waiters ahead that this caller may pass: they do not fit beside what is reserved and
    /// running, ask for more than the caller does, and have not been passed too often. While
    /// nothing runs there is no count: waiting behind such a waiter would help nobody.
    fn passable(&self, dir: &Path, standing: &Standing, own: Own) -> Vec<String> {
        let Some(room) = self.room else {
            return Vec::new();
        };
        let taken = standing.running_kib.saturating_add(own.kib);
        standing
            .waiting
            .iter()
            .filter(|seat| {
                !crate::admit::fits(seat.needs_kib, room.free_kib, taken)
                    && seat.peak_kib > room.want_kib
            })
            .filter(|seat| {
                !standing.busy
                    || passes(dir, &seat.place.id) < PASSES
                    || cannot_delay(seat, standing, room)
            })
            .map(|seat| seat.place.id.clone())
            .collect()
    }

    /// What a waiting caller says once when it does not fit although nothing runs: nobody's end
    /// will make room, so a person or its own caller has to see it.
    pub fn alone_notice(&self, own: Own, need_kib: u64) -> Option<String> {
        let room = self.room?;
        let dir = self.dir.as_ref()?;
        if own.live || crate::admit::fits(need_kib, room.free_kib, own.kib) {
            return None;
        }
        let running = |seat: &Seat| {
            seat.since.is_some() && self.me.as_ref().is_none_or(|me| me.id != seat.place.id)
        };
        if scan(dir).map_or(true, |seats| seats.iter().any(running)) {
            return None;
        }
        Some(format!(
            "does not fit although nothing runs (asked {}, available {}); smaller requests go ahead",
            crate::admit::format_gib(need_kib),
            crate::admit::format_gib(room.free_kib.saturating_sub(own.kib))
        ))
    }

    /// The caller is admitted: count it against every waiter it went past. Call it under [`gate`].
    pub fn note_passes(
        &self,
        recorded: &dyn Fn(&str) -> bool,
        own: Own,
        now: i64,
        growth_window_s: u64,
    ) -> Result<(), String> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        let standing = self.standing(dir, recorded, own, now, growth_window_s)?;
        // Nothing runs: going past a waiter costs it nothing and is not counted.
        if !standing.busy {
            return Ok(());
        }
        for id in self.passable(dir, &standing, own) {
            let count = passes(dir, &id).saturating_add(1);
            let path = dir.join(format!("{id}.passed"));
            let tmp = path.with_extension("tmp");
            let _ = std::fs::remove_file(&tmp);
            create_for_all(&tmp)
                .and_then(|mut file| file.write_all(format!("{count}\n").as_bytes()))
                .and_then(|()| std::fs::rename(&tmp, &path))
                .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        }
        Ok(())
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

/// The waiter, the caller and everything that started after the waiter came fit together into what is
/// there once the older runs have ended. Then the caller takes nothing that the waiter will wait for.
fn cannot_delay(waiter: &Seat, standing: &Standing, room: Room) -> bool {
    let later = standing
        .runs
        .iter()
        .filter(|run| run.began >= waiter.place.ticket)
        .fold(0u64, |total, run| total.saturating_add(run.peak_kib));
    let need = waiter
        .needs_kib
        .saturating_add(later)
        .saturating_add(room.want_kib);
    let whole = room.free_kib.saturating_add(standing.old_kib);
    crate::admit::fits(need, whole, standing.unseated_kib)
}

/// How often the waiter `id` has been passed. A count that cannot be read is a full one.
pub fn passes(dir: &Path, id: &str) -> u32 {
    match std::fs::read_to_string(dir.join(format!("{id}.passed"))) {
        Ok(text) => text.trim().parse().unwrap_or(PASSES),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(_) => PASSES,
    }
}

#[cfg(test)]
mod passing {
    use super::*;

    #[test]
    fn only_a_waiter_that_does_not_fit_is_passed_and_only_so_often() {
        let dir = std::env::temp_dir().join(format!("cida-passing-{}", std::process::id()));
        crate::testsupport::gone_with_the_test(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let waiter = take(&dir, "big", PRIO_NORMAL, "heavy", 8000, 0).expect("seat");
        let view = |free_kib, want_kib| View {
            dir: Some(dir.clone()),
            room: Some(Room { free_kib, want_kib }),
            ..View::default()
        };
        let counted = |v: &View| {
            v.count_kib(&|_| false, Own::default(), 0, 60)
                .expect("count")
        };
        // It fits: its room is kept.
        assert_eq!(counted(&view(8000, 100)), 8000);
        // It does not fit: passed by a smaller request only.
        assert_eq!(counted(&view(7999, 100)), 0);
        assert_eq!(counted(&view(7999, 8000)), 8000);
        assert_eq!(
            counted(&View {
                room: None,
                ..view(0, 0)
            }),
            8000
        );
        let running = Own { kib: 0, live: true };
        let busy = |v: &View| v.count_kib(&|_| false, running, 0, 60).expect("count");
        // The caller's own reservations take from what is free.
        let held = Own { kib: 1, live: true };
        let with = view(8000, 100).count_kib(&|_| false, held, 0, 60);
        assert_eq!(with, Ok(0));
        // While nothing runs a pass is not counted.
        view(7999, 100)
            .note_passes(&|_| false, Own::default(), 0, 60)
            .expect("note");
        assert_eq!(passes(&dir, "big"), 0);
        for n in 1..=PASSES {
            view(7999, 100)
                .note_passes(&|_| false, running, 0, 60)
                .expect("note");
            assert_eq!(passes(&dir, "big"), n);
        }
        assert_eq!(busy(&view(7999, 100)), 8000);
        // And stays passable when nothing runs.
        assert_eq!(counted(&view(7999, 100)), 0);
        // A count that cannot be read lets nobody past.
        std::fs::write(dir.join("big.passed"), "junk").expect("write");
        assert_eq!(passes(&dir, "big"), PASSES);
        drop(waiter);
        sweep(&dir);
        assert!(!dir.join("big.passed").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 10000 in all: an old run holds 6000, so 4000 are free; a waiter of 8000 has been passed often
    /// enough. What cannot delay it still starts.
    #[test]
    fn a_waiter_passed_often_enough_still_lets_past_what_cannot_delay_it() {
        let dir = std::env::temp_dir().join(format!("cida-pass-later-{}", std::process::id()));
        crate::testsupport::gone_with_the_test(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let seat = |id: &str, peak| take(&dir, id, PRIO_NORMAL, "heavy", peak, 0).expect("seat");
        let full = |id: &str| {
            std::fs::write(dir.join(format!("{id}.passed")), format!("{PASSES}\n")).expect("write");
        };
        let mut old = seat("old", 6000);
        old.run(0).expect("run");
        let first = seat("w1", 8000);
        full("w1");
        let now = 1000;
        let counted = |want_kib, me: Option<&Place>| {
            View {
                dir: Some(dir.clone()),
                room: Some(Room {
                    free_kib: 4000,
                    want_kib,
                }),
                me: me.cloned(),
                ..View::default()
            }
            .count_kib(&|_| false, Own::default(), now, 60)
            .expect("count")
        };
        // Up to the whole budget less the waiter's need it goes on; over it, it waits as before.
        assert_eq!(counted(2000, None), 0);
        assert_eq!(counted(2001, None), 8000);
        // What started after the waiter came counts, so many small ones never add up past it.
        let mut small = seat("s1", 1500);
        small.run(now).expect("run");
        assert_eq!(counted(500, None), 1500);
        assert_eq!(counted(501, None), 9500);
        // Two waiters: the second counts the first ahead of it, and a small one must delay neither.
        let second = seat("w2", 9800);
        full("w2");
        assert_eq!(counted(200, None), 1500);
        assert_eq!(counted(201, None), 1500 + 9800);
        assert_eq!(counted(9800, Some(&second.seat.place)), 1500 + 8000);
        assert_eq!(counted(8000, Some(&first.seat.place)), 1500);
        drop((old, first, small, second));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
