//! `cida admit run` and the internal `cida admit enter`: start a worker inside a transient
//! scope that admit itself created, so the watcher can only ever stop what admit started.
//!
//! `run` is the gate: under the reservations lock it loads, counts live reservations, decides
//! with want 1, and — when admitted — adds a `pending` reservation, all in one critical
//! section (two concurrent starts cannot both be admitted on the same free memory). It then
//! spawns `systemd-run --user --scope ... -- cida admit enter --id <id> -- <command>` with
//! inherited stdio, waits, and exits with the child's status (128+signal when signalled).
//! If `systemd-run` cannot be spawned it removes the pending reservation and exits 1: the
//! command is NOT started outside a scope (fail closed).
//!
//! `enter` runs inside the scope. It refuses (exit 4) unless its own cgroup's last component
//! is `cida-admit-<id>.scope` for a pending reservation of this boot and uid, confirms the
//! unit through systemctl, turns the reservation `armed` under the lock with the invocation
//! id, cgroup and inode, spawns the command, and afterwards records the scope's
//! `memory.peak` and removes the reservation. Anything failing in the arming steps means
//! the command is not started (exit 4).

use crate::admit::held_peak;
use crate::admit::peaks;
use crate::admit::probe::{parse_proc_self_cgroup, Probe};
use crate::admit::reservations::{self, ResState};
use crate::admit::seats;
use crate::admit::units::{SystemctlUnits, UnitFacts, Units as _};

/// How often `enter` asks `systemctl` about its scope before it gives up.
const SHOW_TRIES: u32 = 4;
use crate::admit::Request;
use crate::admit::{
    cooldown_remaining, decide_with_reserved_and_cooldown, format_json, format_text,
    is_transient_reason, resolve_peak, stop_kib_for, Settings,
};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The exit code of a child that ended by signal, in the usual shell convention.
fn child_exit_code(status: std::process::ExitStatus) -> i32 {
    match status.code() {
        Some(c) => c,
        None => match status.signal() {
            Some(sig) => 128 + sig,
            None => 1,
        },
    }
}

/// Run `command` with inherited stdio; on spawn failure print and return `Err`.
fn spawn_and_wait(command: &[String]) -> Result<i32, String> {
    let Some((prog, rest)) = command.split_first() else {
        return Err("no command given".to_string());
    };
    let mut child = Command::new(prog)
        .args(rest)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("cannot start '{prog}': {e}"))?;
    match child.wait() {
        Ok(status) => Ok(child_exit_code(status)),
        Err(e) => Err(format!("cannot wait for '{prog}': {e}")),
    }
}

pub struct RunToEnter {
    pub state_dir: PathBuf,
    pub proc_root: PathBuf,
    pub cgroup_root: PathBuf,
    pub systemd_run: String,
    pub systemctl: String,
    pub current_exe: PathBuf,
    pub command: Vec<String>,
    pub enter_extra: Vec<String>,
    /// Block until admitted (see `admit --wait`).
    pub wait: bool,
    /// Optional bound, in seconds, on the blocking wait.
    pub wait_timeout_s: Option<u64>,
    /// `--from-requeue`: this admitted start consumes the single requeue of its
    /// `--work-id` (mark `Requeued` → `Retrying`) before the scope is spawned.
    pub from_requeue: bool,
    /// Start the command in a transient scope; `false` (or no user manager) = run it as a child,
    /// the reservation held by this process alone.
    pub scope: bool,
    /// The place in the order of the waiters (`seats::PRIO_*`).
    pub prio: u8,
}

/// The gate + scope start of `cida admit run`. `on_pending` prints the verdict line; the
/// caller prints according to `--json`.
///
/// With `opts.wait`, a transient refusal (memory, swapin, caller-limit,
/// cooldown) waits on `waiter` OUTSIDE the reservations lock and
/// retries; the decision and `push_pending` stay in one critical section on every
/// attempt (`run_scope_attempt`). A non-transient refusal returns at once (exit 3).
/// The production `run_scope` injects a real inotify waiter; tests inject a fake.
pub fn run_scope_with_waiter(
    settings: &Settings,
    request: &Request,
    probe_impl: &dyn Probe,
    opts: &RunToEnter,
    id_out: &mut Option<String>,
    waiter: &mut dyn crate::admit::events::Waiter,
) -> i32 {
    if !opts.wait {
        return run_scope_once(settings, request, probe_impl, opts, id_out);
    }
    let mut seating = match Seating::begin(settings, request, probe_impl, opts) {
        Ok(Start::Seated(s)) => s,
        Ok(Start::Covered) => return run_covered(opts),
        Err(code) => return code,
    };
    let _ = std::fs::create_dir_all(&opts.state_dir);
    let _ = waiter.add_watch(&opts.state_dir);
    if let Some(dir) = &seating.settings.seats.dir {
        let _ = waiter.add_watch(dir);
    }
    let boot_id = reservations::current_boot_id(&opts.proc_root);
    let deadline_epoch = opts
        .wait_timeout_s
        .map(|s| reservations::now_epoch().saturating_add(s as i64));
    let mut told = false;
    loop {
        match run_scope_attempt(&mut seating, request, probe_impl, opts, id_out, false) {
            AttemptOutcome::Done(code) => return code,
            AttemptOutcome::Refused { reasons, doc, text } => {
                let transient =
                    !reasons.is_empty() && reasons.iter().all(|r| is_transient_reason(r));
                if !transient {
                    print_run_verdict(request, settings, doc, text, id_out.as_deref());
                    return 3;
                }
                let now = reservations::now_epoch();
                let remaining_timeout = match deadline_epoch {
                    Some(dl) => {
                        let left = dl.saturating_sub(now);
                        if left <= 0 {
                            print_run_verdict(request, settings, doc, text, id_out.as_deref());
                            return 3;
                        }
                        Some(std::time::Duration::from_secs(left as u64))
                    }
                    None => None,
                };
                let peeked = reservations::peek_reservations(&opts.state_dir, &boot_id);
                if !told && seating.seat.is_some() {
                    let own = reservations::own(&peeked, &seating.settings, now, &opts.cgroup_root);
                    let seats = &seating.settings.seats;
                    let asked = seats.room.map_or(0, |room| room.want_kib);
                    if let Some(notice) = seats.alone_notice(own, asked) {
                        eprintln!("cida admit: {notice}");
                        told = true;
                    }
                }
                let cooldown_left = cooldown_remaining(settings, peeked.last_admitted_at, now);
                let only_cooldown = reasons.len() == 1 && reasons[0] == "cooldown";
                let sleep_for = {
                    let mut d = std::time::Duration::from_millis(settings.wait_retry_ms);
                    if only_cooldown {
                        if let Some(rem) = cooldown_left {
                            if rem > 0 {
                                d = std::time::Duration::from_secs(rem as u64)
                                    + std::time::Duration::from_millis(50);
                            }
                        }
                    }
                    match remaining_timeout {
                        Some(rem) => d.min(rem),
                        None => d,
                    }
                };
                match waiter.wait(Some(sleep_for)) {
                    Ok(_) => {}
                    Err(_) => {
                        print_run_verdict(request, settings, doc, text, id_out.as_deref());
                        return 3;
                    }
                }
            }
        }
    }
}

/// Production `run_scope`: real inotify waiter (a silent fallback to one attempt
/// when inotify cannot be created).
pub fn run_scope(
    settings: &Settings,
    request: &Request,
    probe_impl: &dyn Probe,
    opts: &RunToEnter,
    id_out: &mut Option<String>,
) -> i32 {
    match crate::admit::events::InotifyWaiter::new() {
        Ok(mut w) => run_scope_with_waiter(settings, request, probe_impl, opts, id_out, &mut w),
        Err(_) => run_scope_once(settings, request, probe_impl, opts, id_out),
    }
}

/// The seat of one `admit run`, taken before the first attempt and kept until the command ends.
struct Seating {
    /// The caller's settings, with its own place in the order of the seats.
    settings: Settings,
    seat: Option<seats::Held>,
}

enum Start {
    Seated(Box<Seating>),
    /// The enclosing run already holds at least what this one asks for.
    Covered,
}

impl Seating {
    fn begin(
        settings: &Settings,
        request: &Request,
        probe_impl: &dyn Probe,
        opts: &RunToEnter,
    ) -> Result<Start, i32> {
        let mut settings = settings.clone();
        let Some(dir) = settings.seats.dir.clone() else {
            return Ok(Start::Seated(Box::new(Seating {
                settings,
                seat: None,
            })));
        };
        let fail = |e: String| {
            crate::admit::seats_refusal(&e);
            3
        };
        seats::prepare(&dir, settings.seats.shared).map_err(fail)?;
        let snapshot = probe_impl.snapshot(std::time::Duration::ZERO).ok();
        let resolved = resolve_peak(request, &settings, &peaks::load(&opts.state_dir));
        let peak = match &snapshot {
            Some(snapshot) => resolved.within_limit(snapshot, &settings),
            None => resolved,
        }
        .kib();
        let named = std::env::var(seats::HELD_ENV).ok();
        let gate = seats::gate(&dir).map_err(fail)?;
        seats::sweep(&dir);
        let outer = seats::enclosing(seats::scan(&dir).map_err(fail)?, named.as_deref());
        if let Some(outer) = &outer {
            if peak <= outer.peak_kib {
                return Ok(Start::Covered);
            }
        }
        // What can never start takes no seat: others would count it until it is refused.
        let limit = snapshot.and_then(|s| s.caller_limit);
        if crate::admit::never_fits(&settings, request.floor_slots, peak, limit) {
            drop(gate);
            settings.seats.inside = outer.map(|s| s.place.id);
            return Ok(Start::Seated(Box::new(Seating {
                settings,
                seat: None,
            })));
        }
        let uid = reservations::self_uid(&opts.proc_root);
        let seat = seats::take(
            &dir,
            &reservations::new_id(),
            opts.prio,
            &request.class,
            peak,
            uid,
        )
        .map_err(fail)?;
        drop(gate);
        settings.seats.me = Some(seat.seat.place.clone());
        settings.seats.inside = outer.map(|s| s.place.id);
        Ok(Start::Seated(Box::new(Seating {
            settings,
            seat: Some(seat),
        })))
    }
}

/// A successful run tells how long its class takes. Never fails the run.
fn note_run_time(seat: Option<&seats::Held>, request: &Request, settings: &Settings) {
    let Some(since) = seat.and_then(|held| held.seat.since) else {
        return;
    };
    let Some(dir) = &settings.seats.dir else {
        return;
    };
    let seconds = u64::try_from(reservations::now_epoch().saturating_sub(since)).unwrap_or(0);
    let window = settings.peak_window;
    if let Err(e) = crate::admit::durations::record(dir, &request.class, seconds, window) {
        eprintln!("cida admit: the run time is not recorded: {e}");
    }
}

/// A run inside a run that already holds enough: the command, without a second reservation.
fn run_covered(opts: &RunToEnter) -> i32 {
    spawn_and_wait(&opts.command).unwrap_or_else(|e| {
        eprintln!("cida admit: {e}");
        1
    })
}

/// Whether `systemd-run --user` can work for this account.
fn has_user_manager(systemctl: &str) -> bool {
    Command::new(systemctl)
        .args(["--user", "show-environment"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Run the command as a child of this process, which holds the reservation. TERM, INT and HUP are
/// passed on, so a cancelled job ends its command and then its reservation.
fn run_held(command: &[String], seat_id: &str) -> Result<i32, String> {
    let Some((prog, rest)) = command.split_first() else {
        return Err("no command given".to_string());
    };
    let mut signals = Signals::new([SIGTERM, SIGINT, SIGHUP])
        .map_err(|e| format!("cannot watch for signals: {e}"))?;
    let handle = signals.handle();
    let mut child = Command::new(prog)
        .args(rest)
        .env(seats::HELD_ENV, seat_id)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("cannot start '{prog}': {e}"))?;
    let pid = rustix::process::Pid::from_child(&child);
    let forward = std::thread::spawn(move || {
        for signal in signals.forever() {
            if let Some(signal) = rustix::process::Signal::from_named_raw(signal) {
                let _ = rustix::process::kill_process(pid, signal);
            }
        }
    });
    let status = child.wait();
    handle.close();
    let _ = forward.join();
    status
        .map(child_exit_code)
        .map_err(|e| format!("cannot wait for '{prog}': {e}"))
}

/// What a run without a scope teaches its class: a measured peak, or nothing.
fn record_held_peak(
    state_dir: &Path,
    request: &Request,
    measured: Result<u64, &str>,
    settings: &Settings,
) {
    match measured {
        Ok(kib) => {
            let repo = request.repo.as_deref();
            match peaks::record_and_save_for(state_dir, &request.class, repo, kib, settings) {
                Ok(()) => eprintln!("cida admit: measured peak {kib} KiB recorded"),
                Err(e) => eprintln!("cida admit: the measured peak is not recorded: {e}"),
            }
        }
        Err(why) => eprintln!("cida admit: peak unmeasured, nothing recorded: {why}"),
    }
}

enum AttemptOutcome {
    Done(i32),
    Refused {
        reasons: Vec<String>,
        /// The last verdict's printable forms, for the wait loop to emit
        /// once as the final verdict when the wait ends in a refusal.
        doc: serde_json::Value,
        text: String,
    },
}

/// One gate attempt: snapshot before the locks, decide + `push_pending` under the gate of the
/// seats and the reservations lock (with the cooldown), then — only when admitted — spawn.
/// Returns the final exit code when the attempt decides the run, or the refusal
/// reasons for the wait loop to classify.
fn run_scope_attempt(
    seating: &mut Seating,
    request: &Request,
    probe_impl: &dyn Probe,
    opts: &RunToEnter,
    id_out: &mut Option<String>,
    print_verdict: bool,
) -> AttemptOutcome {
    let Seating { settings, seat } = seating;
    let now = reservations::now_epoch();
    let state_dir = &opts.state_dir;
    // Without a user manager there is no scope: the seat is the whole reservation.
    let scope = seat.is_none() || (opts.scope && has_user_manager(&opts.systemctl));
    let boot_id = reservations::current_boot_id(&opts.proc_root);
    let owner_uid = reservations::self_uid(&opts.proc_root);
    let snapshot_result = probe_impl.snapshot(settings.window_pub());
    // What a smaller request needs to know to pass a waiter that does not fit.
    settings.seats.room = snapshot_result.as_ref().ok().map(|s| seats::Room {
        free_kib: crate::admit::free_kib(s, settings),
        want_kib: resolve_peak(request, settings, &peaks::load(state_dir)).kib(),
    });
    let settings: &Settings = settings;
    let mut verdict: Option<(bool, u64, u64, Vec<String>, serde_json::Value, String)> = None;
    let gate = match (&seat, &settings.seats.dir) {
        (Some(_), Some(dir)) => match seats::gate(dir) {
            Ok(g) => Some(g),
            Err(e) => {
                crate::admit::seats_refusal(&e);
                return AttemptOutcome::Done(3);
            }
        },
        _ => None,
    };
    // A floor's running slots are the seats ahead, unless the caller counted its own.
    let mut request = request.clone();
    if request.floor_slots > 0 && request.running_slots == 0 {
        request.running_slots = settings.seats.ahead();
    }
    let request = &request;
    let result = reservations::with_reservations(state_dir, &boot_id, |res| {
        let _changed = reservations::prune_expired_pending(res, now, settings.reservation_ttl_s);
        // As it was before this attempt reserves anything.
        let own = reservations::own(res, settings, now, &opts.cgroup_root);
        let reserved = reservations::count_reserved_kib(res, settings, now, &opts.cgroup_root);
        let snapshot = match &snapshot_result {
            Ok(s) => s.clone(),
            Err(reason) => {
                verdict = Some((
                    false,
                    0,
                    0,
                    vec![reason.clone()],
                    serde_json::Value::Null,
                    reason.clone(),
                ));
                return;
            }
        };
        let state = peaks::load(state_dir);
        let peak = resolve_peak(request, settings, &state);
        let decision = decide_with_reserved_and_cooldown(
            &snapshot,
            settings,
            request,
            peak,
            reserved,
            res.last_admitted_at,
            now,
        );
        let stop_kib = stop_kib_for(settings, &request.class, decision.peak_kib);
        let mut new_id: Option<String> = None;
        if decision.allow && decision.granted >= 1 && !scope {
            res.last_admitted_at = Some(now);
            new_id = seat.as_ref().map(|s| s.seat.place.id.clone());
        } else if decision.allow && decision.granted >= 1 {
            new_id = Some(reservations::push_pending_with_meta(
                res,
                &request.class,
                decision.peak_kib,
                stop_kib,
                owner_uid,
                &boot_id,
                now,
                request.repo.clone(),
                request.work_id.clone(),
                settings.tasks_max,
            ));
        }
        if seat.is_some() && new_id.is_some() {
            let recorded = |id: &str| res.find(id).is_some();
            let window = settings.growth_window_s;
            if let Err(e) = settings.seats.note_passes(&recorded, own, now, window) {
                eprintln!("cida admit: {e}");
            }
        }
        // The recorded reservation and the seat are one: the same id, counted once.
        if let (Some(seat), Some(_)) = (seat.as_ref(), new_id.as_ref()) {
            let id = seat.seat.place.id.clone();
            if let Some(r) = res.items.last_mut().filter(|_| scope) {
                r.unit = reservations::unit_for(&id);
                r.id = id.clone();
            }
            new_id = Some(id);
        }
        let text = format_text(&snapshot, settings, request, &decision);
        let doc = format_json(&snapshot, settings, request, &decision);
        verdict = Some((
            decision.allow,
            decision.peak_kib,
            stop_kib,
            decision.reasons.clone(),
            doc,
            text,
        ));
        *id_out = new_id;
    });
    if let Err(e) = result {
        eprintln!("cida admit: {e}");
        return AttemptOutcome::Done(1);
    }
    let Some((allow, _peak_kib, stop_kib, reasons, doc, text)) = verdict else {
        return AttemptOutcome::Done(1);
    };
    if !allow {
        if print_verdict {
            print_run_verdict(
                request,
                settings,
                doc.clone(),
                text.clone(),
                id_out.as_deref(),
            );
        }
        return AttemptOutcome::Refused { reasons, doc, text };
    }
    let Some(id) = id_out.clone() else {
        return AttemptOutcome::Done(1);
    };
    if let Some(seat) = seat.as_mut() {
        if let Err(e) = seat.run(now) {
            crate::admit::seats_refusal(&e);
            let _ = reservations::remove_id(state_dir, &boot_id, &id);
            return AttemptOutcome::Done(3);
        }
    }
    drop(gate);
    print_run_verdict(
        request,
        settings,
        doc,
        text,
        id_out.as_deref().filter(|_| scope),
    );
    // Admitted start of a requeued `--work-id`: consume the single requeue
    // (mark Requeued → Retrying) before spawning the scope. A clean exit of
    // the retry clears the mark in `enter_scope`.
    if opts.from_requeue {
        if let Some(work_id) = request.work_id.as_deref() {
            let _ = crate::admit::requeue::consume_requeue(state_dir, work_id);
        }
    }
    if !scope {
        eprintln!("cida admit: no scope; the reservation is held by this process (no MemoryHigh, no TasksMax)");
        let me = std::process::id();
        let before = held_peak::largest_child_kib();
        let meter = held_peak::Meter::begin(&opts.proc_root, &opts.cgroup_root, me, before);
        let ran = run_held(&opts.command, &id);
        let measured = meter.end(held_peak::largest_child_kib());
        return AttemptOutcome::Done(match ran {
            Ok(code) => {
                record_held_peak(state_dir, request, measured, settings);
                if code == 0 {
                    note_run_time(seat.as_ref(), request, settings);
                    if let Some(work_id) = request.work_id.as_deref() {
                        let _ = crate::admit::requeue::clear_mark(state_dir, work_id);
                    }
                }
                code
            }
            Err(e) => {
                eprintln!("cida admit: {e}");
                1
            }
        });
    }
    let unit = reservations::unit_for(&id);
    let exe = opts.current_exe.clone();
    let mut cmd = Command::new(&opts.systemd_run);
    cmd.args([
        "--user",
        "--scope",
        "--quiet",
        "--collect",
        // Arguments reach the program as written: a scope would otherwise expand `$`.
        "--expand-environment=no",
        &format!("--unit={unit}"),
    ])
    .arg(format!("--description=cida admit {id} ({})", request.class));
    if stop_kib > 0 {
        cmd.arg(format!(
            "--property=MemoryHigh={}",
            stop_kib.saturating_mul(1024)
        ));
    }
    if settings.tasks_max > 0 {
        cmd.arg(format!("--property=TasksMax={}", settings.tasks_max));
    }
    cmd.arg(&exe)
        .args(["admit", "enter", "--id", &id, "--state-dir"])
        .arg(state_dir);
    for extra in &opts.enter_extra {
        cmd.arg(extra);
    }
    cmd.arg("--").args(&opts.command);
    if seat.is_some() {
        cmd.env(seats::HELD_ENV, &id);
    }
    cmd.stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = reservations::remove_id(state_dir, &boot_id, &id);
            eprintln!(
                "cida admit: cannot spawn {}: {e}; the command was not started (fail closed)",
                opts.systemd_run
            );
            return AttemptOutcome::Done(1);
        }
    };
    let code = match child.wait() {
        Ok(status) => child_exit_code(status),
        Err(e) => {
            let _ = reservations::remove_id(state_dir, &boot_id, &id);
            eprintln!("cida admit: cannot wait for the scope: {e}");
            1
        }
    };
    let still_pending =
        match reservations::with_reservations(state_dir, &boot_id, |res| match res.find(&id) {
            Some(r) => {
                let pending = r.state == ResState::Pending;
                if pending {
                    res.items.retain(|r| r.id != id);
                }
                pending
            }
            None => false,
        }) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("cida admit: cannot check the reservation: {e}");
                false
            }
        };
    if still_pending {
        eprintln!("cida admit: the scope could not be started (systemd-run exited {code})");
        return AttemptOutcome::Done(5);
    }
    if code == 0 {
        note_run_time(seat.as_ref(), request, settings);
    }
    AttemptOutcome::Done(code)
}

pub fn run_scope_once(
    settings: &Settings,
    request: &Request,
    probe_impl: &dyn Probe,
    opts: &RunToEnter,
    id_out: &mut Option<String>,
) -> i32 {
    // One-shot and unreadable-prints-same behaviour are preserved by delegating to
    // the attempt; a refusal is exit 3 here (no wait).
    let mut seating = match Seating::begin(settings, request, probe_impl, opts) {
        Ok(Start::Seated(s)) => s,
        Ok(Start::Covered) => return run_covered(opts),
        Err(code) => return code,
    };
    match run_scope_attempt(&mut seating, request, probe_impl, opts, id_out, true) {
        AttemptOutcome::Done(code) => code,
        AttemptOutcome::Refused { .. } => 3,
    }
}

/// Print one `admit run` verdict to stderr (the child's stdio is inherited, so
/// stdout stays the command's). The wait loop calls this only for the final
/// verdict, never per retry.
fn print_run_verdict(
    request: &Request,
    settings: &Settings,
    doc: serde_json::Value,
    text: String,
    id: Option<&str>,
) {
    if request.json {
        if doc.is_null() {
            print_json_refusal(request, settings, text);
        } else {
            eprintln!("{}", insert_run_fields(&doc, id));
        }
    } else {
        eprintln!("{text}");
        if let Some(id) = id {
            if request.want >= 1 && doc.get("verdict").and_then(|v| v.as_str()) == Some("allow") {
                eprintln!("scope: {}", reservations::unit_for(id));
            }
        }
    }
}

fn insert_run_fields(doc: &serde_json::Value, id: Option<&str>) -> String {
    let mut doc = doc.clone();
    if let Some(obj) = doc.as_object_mut() {
        obj.insert(
            "reservation_id".to_string(),
            match id {
                Some(i) => serde_json::Value::String(i.to_string()),
                None => serde_json::Value::Null,
            },
        );
        obj.insert(
            "unit".to_string(),
            match id {
                Some(i) => serde_json::Value::String(reservations::unit_for(i)),
                None => serde_json::Value::Null,
            },
        );
    }
    doc.to_string()
}

fn print_json_refusal(request: &Request, settings: &Settings, text: String) {
    let doc = serde_json::json!({
        "verdict": "refuse",
        "granted": 0,
        "want": request.want,
        "floored": false,
        "reasons": [text],
        "class": request.class,
        "repo": match &request.repo { Some(r) => serde_json::json!(r), None => serde_json::Value::Null },
        "work_id": match &request.work_id { Some(w) => serde_json::json!(w), None => serde_json::Value::Null },
        "peak_source": "unmeasured",
        "peak_runs": serde_json::Value::Null,
        "peak_kib": 0,
        "swapout_per_s": serde_json::Value::Null,
        "swapin": "not available",
        "swapin_per_s": serde_json::Value::Null,
        "refault_anon": "not available",
        "refault_anon_per_s": serde_json::Value::Null,
        "pressure_full_avg10": serde_json::Value::Null,
        "pressure_full_avg60": serde_json::Value::Null,
        "reserved_kib": request.reserved_kib,
        "reservation_id": serde_json::Value::Null,
        "unit": serde_json::Value::Null,
        "settings": crate::admit::settings_value_pub(settings),
    });
    eprintln!("{doc}");
}

/// `cida admit enter --id <id> --state-dir <dir> -- <command...>`, run inside the scope
/// `admit run` created. Exit 4 when the arming steps fail (the command is not started);
/// otherwise the command's status.
pub fn enter_scope(
    id: &str,
    state_dir: &Path,
    proc_root: &Path,
    cgroup_root: &Path,
    systemctl: &str,
    settings: &Settings,
    command: &[String],
) -> i32 {
    enter_scope_with_peak_out(
        id,
        state_dir,
        proc_root,
        cgroup_root,
        systemctl,
        settings,
        command,
        None,
    )
}

/// Like [`enter_scope`], optionally writing the measured cgroup peak (in KiB) to `peak_out`
/// right before the scope exits and its cgroup directory is reclaimed by systemd.
#[allow(clippy::too_many_arguments)]
pub fn enter_scope_with_peak_out(
    id: &str,
    state_dir: &Path,
    proc_root: &Path,
    cgroup_root: &Path,
    systemctl: &str,
    settings: &Settings,
    command: &[String],
    peak_out: Option<&Path>,
) -> i32 {
    let boot_id = reservations::current_boot_id(proc_root);
    let uid = reservations::self_uid(proc_root);
    let refuse = |why: &str| -> i32 {
        eprintln!("cida admit enter: refusing to start: {why}");
        4
    };
    // (1) Own cgroup must be exactly this reservation's scope.
    let own = std::fs::read_to_string(proc_root.join("self").join("cgroup"))
        .ok()
        .and_then(|c| parse_proc_self_cgroup(&c))
        .unwrap_or_default();
    let last = own.rsplit('/').next().unwrap_or_default().to_string();
    if last != reservations::unit_for(id) {
        return refuse(&format!(
            "own cgroup '{own}' is not the scope {unit} created for this reservation",
            unit = reservations::unit_for(id)
        ));
    }
    // The reservation must be pending, of this boot and uid.
    let pending_ok =
        reservations::with_reservations(state_dir, &boot_id, |res| match res.find(id) {
            Some(r) => {
                r.state == ResState::Pending
                    && (r.boot_id.is_empty() || r.boot_id == boot_id)
                    && r.owner_uid == uid
                    && r.unit == reservations::unit_for(id)
            }
            None => false,
        });
    match pending_ok {
        Ok(true) => {}
        Ok(false) => return refuse("no pending reservation of this boot and uid for this id"),
        Err(e) => return refuse(&e),
    }
    // (2) Ask systemctl and stat the cgroup directory.
    let units = SystemctlUnits::new(systemctl.to_string());
    let unit = reservations::unit_for(id);
    let facts = match show_patiently(&units, &unit) {
        Ok(f) => f,
        Err(e) => return refuse(&e),
    };
    if facts.control_group.rsplit('/').next().unwrap_or_default() != unit {
        return refuse("the unit's control group is not this scope");
    }
    let cgroup = facts.control_group.clone();
    let dir = reservations::cgroup_dir(cgroup_root, &cgroup);
    let inode = match std::fs::metadata(&dir) {
        Ok(m) => m.ino(),
        Err(e) => return refuse(&format!("cannot stat the cgroup directory: {e}")),
    };
    // (3) Turn the reservation armed under the lock, with the invocation id and
    // inode a caller that owns its cgroup does not have (it calls `arm`).
    let armed = reservations::with_reservations(state_dir, &boot_id, |res| {
        match res.items.iter_mut().find(|r| r.id == id) {
            Some(r) if r.state == ResState::Pending => {
                r.state = ResState::Armed;
                r.invocation_id = Some(facts.invocation_id.clone());
                r.cgroup = Some(cgroup.clone());
                r.cgroup_inode = Some(inode);
                r.armed_at = Some(reservations::now_epoch());
                true
            }
            _ => false,
        }
    });
    match armed {
        Ok(true) => {}
        Ok(false) => return refuse("the reservation was already armed or is gone"),
        Err(e) => return refuse(&e),
    }
    // (3b) Check that `MemoryHigh` was actually applied. If the memory controller is not
    // delegated to the user scope, systemd silently ignores `--property=MemoryHigh=`, no
    // `memory.events` ever fire and the watcher can never stop this worker. Warn once on
    // stderr and clear `stop_kib` under the lock (so the watcher does not treat it as
    // stoppable and `list` shows it as not stoppable), then start the command anyway.
    let armed_stop_kib = reservations::with_reservations(state_dir, &boot_id, |res| {
        res.find(id).map(|r| r.stop_kib).unwrap_or(0)
    })
    .unwrap_or(0);
    if armed_stop_kib > 0 && !memory_high_applied(&dir, armed_stop_kib) {
        eprintln!(
            "cida admit enter: warning: memory.high is not applied to {unit} (memory controller not delegated?); the watcher cannot stop this worker"
        );
        let _ = reservations::with_reservations(state_dir, &boot_id, |res| {
            if let Some(r) = res.items.iter_mut().find(|r| r.id == id) {
                r.stop_kib = 0;
            }
        });
    }
    // (3c) Check `TasksMax` was applied. Unlike `stop_kib`, keep `tasks_max` on
    // the reservation either way: the guard can still compare `pids.current`
    // against it as a fallback.
    let armed_tasks_max = reservations::with_reservations(state_dir, &boot_id, |res| {
        res.find(id).map(|r| r.tasks_max).unwrap_or(0)
    })
    .unwrap_or(0);
    if armed_tasks_max > 0 && !pids_max_applied(&dir, armed_tasks_max) {
        eprintln!(
            "cida admit enter: warning: pids.max is not applied to {unit} (pids controller not delegated?)"
        );
    }
    // (4) Spawn the command as a child with inherited stdio and wait.
    let code = match spawn_and_wait(command) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("cida admit enter: {e}");
            let _ = reservations::remove_id(state_dir, &boot_id, id);
            return 1;
        }
    };
    // (5) Record the scope's peak and remove the reservation. `memory.peak` alone is
    // RAM only: under `memory.high` the rest of a throttled worker is swapped, so the
    // recorded peak includes the swap high-water mark (see below).
    // The command has ended, so the live sizes are ~0 by now: use the scope's high-water
    // marks. RAM peak + swap peak is an upper bound of the committed size (the two peaks
    // need not coincide); without swap it is the RAM peak, as before.
    let ram_peak_kib = peaks::peak_from_cgroup(&dir).unwrap_or(0);
    let swap_peak_kib = reservations::swap_peak_kib(&dir);
    let committed_kib = reservations::committed_kib(&dir).unwrap_or(0);
    let peak_kib = ram_peak_kib
        .saturating_add(swap_peak_kib)
        .max(committed_kib);
    if peak_kib > 0 {
        if let Some(path) = peak_out {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(path, format!("{peak_kib}\n"));
        }
        let class_repo = reservations::with_reservations(state_dir, &boot_id, |res| {
            res.find(id).map(|r| (r.class.clone(), r.repo.clone()))
        })
        .ok()
        .flatten();
        if let Some((class, repo)) = class_repo {
            let _ =
                peaks::record_and_save_for(state_dir, &class, repo.as_deref(), peak_kib, settings);
        }
    }
    // A clean exit clears the requeue mark of this scope's `--work-id`: the
    // successful retry is done, and the work may be admitted blindly again.
    if code == 0 {
        let work_id = reservations::with_reservations(state_dir, &boot_id, |res| {
            res.find(id).and_then(|r| r.work_id.clone())
        })
        .ok()
        .flatten();
        if let Some(work_id) = work_id {
            let _ = crate::admit::requeue::clear_mark(state_dir, &work_id);
        }
    }
    let _ = reservations::remove_id(state_dir, &boot_id, id);
    code
}

/// Whether `<dir>/memory.high` holds the stop threshold: a number equal to
/// `stop_kib * 1024` rounded to the page size (any value within 4096 bytes of it).
/// Absent, `max`, or a different number: not applied.
/// A `systemctl` that is slow or fails has not answered: it is asked again after a growing wait,
/// and only then is the job left unstarted.
fn show_patiently(units: &SystemctlUnits, unit: &str) -> Result<UnitFacts, String> {
    let mut wait = std::time::Duration::from_secs(1);
    for _ in 1..SHOW_TRIES {
        if let Ok(facts) = units.show(unit) {
            return Ok(facts);
        }
        std::thread::sleep(wait);
        wait *= 2;
    }
    units.show(unit)
}

/// Whether `<dir>/pids.max` parses as exactly `tasks_max`.
fn pids_max_applied(dir: &Path, tasks_max: u64) -> bool {
    reservations::pids_max(dir) == Some(tasks_max)
}

fn memory_high_applied(dir: &Path, stop_kib: u64) -> bool {
    let expected = stop_kib.saturating_mul(1024);
    let expected_page = expected.div_ceil(4096).saturating_mul(4096);
    match std::fs::read_to_string(dir.join("memory.high")) {
        Ok(c) => match c.trim().parse::<u64>() {
            Ok(actual) => actual.abs_diff(expected_page) <= 4096,
            Err(_) => false,
        },
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admit::probe::Snapshot;
    use crate::admit::Settings;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    struct World {
        root: PathBuf,
        state: PathBuf,
        cg_root: PathBuf,
        proc_root: PathBuf,
    }

    impl World {
        fn new(name: &str) -> World {
            let n = NEXT.fetch_add(1, Ordering::SeqCst);
            let root = std::env::temp_dir()
                .join(format!("cida-admit-run-{}-{name}-{n}", std::process::id()));
            crate::testsupport::gone_with_the_test(&root);
            let _ = std::fs::remove_dir_all(&root);
            let state = root.join("state");
            let cg_root = root.join("cgroup");
            let proc_root = root.join("proc");
            std::fs::create_dir_all(proc_root.join("self")).expect("mkdir");
            std::fs::create_dir_all(proc_root.join("sys/kernel/random")).expect("mkdir");
            std::fs::create_dir_all(cg_root.join("worker1")).expect("mkdir");
            std::fs::write(proc_root.join("sys/kernel/random/boot_id"), "boot-test\n").expect("w");
            std::fs::write(proc_root.join("self/cgroup"), "0::/worker1\n").expect("w");
            std::fs::write(cg_root.join("worker1/memory.current"), "1048576\n").expect("w");
            std::fs::write(cg_root.join("worker1/memory.max"), "max\n").expect("w");
            World {
                root,
                state,
                cg_root,
                proc_root,
            }
        }
        fn boot(&self) -> String {
            reservations::current_boot_id(&self.proc_root)
        }
        fn uid(&self) -> u32 {
            reservations::self_uid(&self.proc_root)
        }
        fn request(&self) -> Request {
            Request {
                class: "builder".to_string(),
                peak_mib: Some(2),
                want: 1,
                floor_slots: 0,
                running_slots: 0,
                cgroup: None,
                state_dir: self.state.clone(),
                json: false,
                repo: None,
                work_id: None,
                reserved_kib: 0,
            }
        }
        fn opts(&self, systemd_run: &str) -> RunToEnter {
            RunToEnter {
                state_dir: self.state.clone(),
                proc_root: self.proc_root.clone(),
                cgroup_root: self.cg_root.clone(),
                systemd_run: systemd_run.to_string(),
                systemctl: "systemctl".to_string(),
                current_exe: PathBuf::from("/bin/true"),
                command: vec!["/bin/true".to_string()],
                enter_extra: Vec::new(),
                wait: false,
                wait_timeout_s: None,
                from_requeue: false,
                scope: true,
                prio: seats::PRIO_NORMAL,
            }
        }
    }
    impl Drop for World {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn snap() -> Snapshot {
        Snapshot {
            mem_available: 54 * 1024 * 1024,
            arc_size: None,
            arc_c_min: None,
            psi_some_avg10: 0.0,
            psi_some_avg60: 0.08,
            psi_full_avg10: 0.0,
            psi_full_avg60: 0.0,
            refaults_per_s: Some(0.0),
            refault_anon_per_s: None,
            swapout_per_s: None,
            swapin_per_s: None,
            caller_current: Some(1024),
            caller_limit: None,
            caller_cgroup_path: Some("/worker1".to_string()),
        }
    }

    /// A probe whose `snapshot` asserts the reservations lock is NOT held: it opens
    /// `reservations.lock` and must be able to take it via `try_lock`. If `run_scope`
    /// ever snapshots inside the critical section, this fails.
    struct LockAssertingProbe {
        state: PathBuf,
        locked_during: std::sync::Arc<std::sync::atomic::AtomicBool>,
        snapshot: Snapshot,
    }
    impl Probe for LockAssertingProbe {
        fn snapshot(&self, _window: std::time::Duration) -> Result<Snapshot, String> {
            std::fs::create_dir_all(&self.state).expect("mkdir");
            let lock_path = self.state.join("reservations.lock");
            let f = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&lock_path)
                .expect("open lock");
            match f.try_lock() {
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) => {
                    self.locked_during
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                }
                Err(std::fs::TryLockError::Error(e)) => {
                    panic!("try_lock failed unexpectedly: {e}")
                }
            }
            Ok(self.snapshot.clone())
        }
    }

    #[test]
    fn run_wait_refuses_then_starts_when_budget_clears() {
        // Budget for one 2 MiB peak; a pending reservation eats it first.
        // The probe clears it on its second call (modelling reservations.json
        // changing while the waiter slept), so attempt 2 admits and the fake
        // systemd-run (missing binary) fails closed with exit 1 — but only
        // after the gate admitted, proving the wait loop retried.
        let w = World::new("waitclear");
        let settings = Settings {
            reserve_mib: 0,
            wait_retry_ms: 50,
            ..Settings::default()
        };
        let boot = w.boot();
        let now = reservations::now_epoch();
        reservations::with_reservations(&w.state, &boot, |res| {
            reservations::push_pending(res, "builder", 4 * 1024 * 1024, 0, w.uid(), &boot, now);
        })
        .expect("seed");
        struct ClearingProbe {
            snap: Snapshot,
            state: PathBuf,
            boot: String,
            calls: std::sync::atomic::AtomicUsize,
        }
        impl Probe for ClearingProbe {
            fn snapshot(&self, _w: std::time::Duration) -> Result<Snapshot, String> {
                if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 1 {
                    let peeked = reservations::peek_reservations(&self.state, &self.boot);
                    if let Some(first) = peeked.items.first() {
                        let _ = reservations::remove_id(&self.state, &self.boot, &first.id.clone());
                    }
                }
                Ok(self.snap.clone())
            }
        }
        let mut s = snap();
        s.mem_available = 4 * 1024 * 1024;
        let probe = ClearingProbe {
            snap: s,
            state: w.state.clone(),
            boot: boot.clone(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let mut req = w.request();
        req.peak_mib = Some(2048);
        let mut opts = w.opts("/nonexistent-systemd-run-binary-xyz");
        opts.wait = true;
        opts.wait_timeout_s = Some(30);
        let mut waiter = crate::admit::events::FakeWaiter::new();
        waiter.push(vec![crate::admit::events::Event {
            path: w.state.join("reservations.json"),
            modify: true,
            ignored: false,
            create: false,
            moved_to: true,
            delete: false,
            close_write: true,
            pressure: false,
        }]);
        let mut id_out: Option<String> = None;
        let code = run_scope_with_waiter(&settings, &req, &probe, &opts, &mut id_out, &mut waiter);
        // Missing systemd-run after a successful admission: fail closed, exit 1.
        assert_eq!(code, 1, "admission on attempt 2 reaches the spawn step");
        assert_eq!(
            waiter.wait_calls.len(),
            1,
            "exactly one wait between attempts"
        );
        assert!(id_out.is_some(), "attempt 2 reserved");
    }

    #[test]
    fn run_wait_times_out_with_exit_3() {
        let w = World::new("waittimeout");
        let settings = Settings {
            reserve_mib: 0,
            wait_retry_ms: 50,
            ..Settings::default()
        };
        let mut s = snap();
        s.mem_available = 1024; // never fits
        let probe = crate::admit::probe::FixedProbe { snapshot: s };
        let req = w.request();
        let mut opts = w.opts("/nonexistent-systemd-run-binary-xyz");
        opts.wait = true;
        opts.wait_timeout_s = Some(0);
        let mut waiter = crate::admit::events::FakeWaiter::new();
        let mut id_out: Option<String> = None;
        let code = run_scope_with_waiter(&settings, &req, &probe, &opts, &mut id_out, &mut waiter);
        assert_eq!(code, 3, "wait timeout is the gate refusal exit");
        assert!(id_out.is_none());
    }

    #[test]
    fn run_wait_unreadable_fails_at_once_with_exit_3() {
        let w = World::new("waitunreadable");
        struct BadProbe;
        impl Probe for BadProbe {
            fn snapshot(&self, _w: std::time::Duration) -> Result<Snapshot, String> {
                Err("unreadable: MemAvailable".to_string())
            }
        }
        let settings = Settings::default();
        let req = w.request();
        let mut opts = w.opts("/nonexistent-systemd-run-binary-xyz");
        opts.wait = true;
        opts.wait_timeout_s = Some(30);
        let mut waiter = crate::admit::events::FakeWaiter::new();
        let mut id_out: Option<String> = None;
        let code =
            run_scope_with_waiter(&settings, &req, &BadProbe, &opts, &mut id_out, &mut waiter);
        assert_eq!(code, 3);
        assert!(waiter.wait_calls.is_empty(), "no wait on unreadable facts");
    }

    #[test]
    fn run_unmeasured_swapin_stalling_full_refuses_exit_3() {
        // Unmeasured swap-in (None) with PSI `full` stalling: `admit run`
        // refuses before any scope is started — exit 3, no reservation left,
        // nothing started. Setup note: the run probe snapshot below is the
        // measured-quiet twin with the reading then removed, so the refusal
        // can only come from the unmeasured arm.
        let w = World::new("unmeasuredstall");
        let mut s = snap();
        s.psi_full_avg10 = 5.0;
        assert_eq!(s.swapin_per_s, None);
        let probe = crate::admit::probe::FixedProbe { snapshot: s };
        let settings = Settings::default();
        let req = w.request();
        let opts = w.opts("/nonexistent-systemd-run-binary-xyz");
        let mut id_out: Option<String> = None;
        let code = run_scope(&settings, &req, &probe, &opts, &mut id_out);
        assert_eq!(code, 3, "gate refusal is exit 3 for admit run");
        assert!(id_out.is_none(), "nothing was reserved");
        let boot = w.boot();
        let res = reservations::peek_reservations(&w.state, &boot);
        assert!(res.items.is_empty(), "no reservation left: {res:?}");
    }

    #[test]
    fn run_scope_takes_snapshot_before_the_lock() {
        let w = World::new("snaplock");
        let locked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let probe = LockAssertingProbe {
            state: w.state.clone(),
            locked_during: locked.clone(),
            snapshot: snap(),
        };
        let settings = Settings::default();
        let req = w.request();
        let opts = w.opts("/nonexistent-systemd-run-binary-xyz");
        let mut id_out: Option<String> = None;
        // systemd-run is missing, so this is exit 1 — but the snapshot must not have
        // been taken under the lock on the way there.
        let code = run_scope(&settings, &req, &probe, &opts, &mut id_out);
        assert_eq!(code, 1, "missing systemd-run fails closed");
        assert!(
            !locked.load(std::sync::atomic::Ordering::SeqCst),
            "snapshot was taken while the reservations lock was held"
        );
    }

    #[test]
    fn failed_systemd_run_exits_5_and_leaves_no_reservation() {
        let w = World::new("exit5");
        // A fake systemd-run that exits 1 without running its arguments.
        let fake = w.root.join("systemd-run-fail.sh");
        std::fs::write(&fake, "#!/bin/sh\nexit 1\n").expect("w");
        crate::test_exe::make_executable(&fake);
        let probe = crate::admit::probe::FixedProbe { snapshot: snap() };
        let settings = Settings::default();
        let req = w.request();
        let opts = w.opts(&fake.to_string_lossy());
        let mut id_out: Option<String> = None;
        let code = run_scope(&settings, &req, &probe, &opts, &mut id_out);
        assert_eq!(code, 5, "scope could not be started must exit 5, not 1");
        let left =
            reservations::with_reservations(&w.state, &w.boot(), |r| r.items.len()).expect("load");
        assert_eq!(left, 0, "no reservation left behind");
    }

    /// Set up a pending reservation + fake cgroup tree for `enter_scope`, run `command`
    /// (a script), and return (exit code, recorded peaks). The script controls
    /// `memory.peak` / `memory.stat` / `memory.swap.current` / `memory.high`.
    fn enter_case(
        name: &str,
        stop_kib: u64,
        script_body: &str,
        command: &str,
    ) -> (i32, Vec<u64>, u64) {
        let w = World::new(name);
        let id = "a".repeat(32);
        let unit = reservations::unit_for(&id);
        let cg = format!("/user.slice/user-1000.slice/{unit}");
        let dir = w.cg_root.join("user.slice/user-1000.slice").join(&unit);
        std::fs::create_dir_all(&dir).expect("mkdir");
        // pending reservation
        reservations::save(
            &w.state,
            &reservations::Reservations {
                boot_id: w.boot(),
                last_admitted_at: None,
                items: vec![reservations::Reservation {
                    id: id.clone(),
                    class: "builder".to_string(),
                    peak_kib: 2048,
                    stop_kib,
                    owner_uid: w.uid(),
                    boot_id: w.boot(),
                    unit: unit.clone(),
                    granted_at: 1000,
                    state: ResState::Pending,
                    invocation_id: None,
                    cgroup: None,
                    cgroup_inode: None,
                    armed_at: None,
                    repo: None,
                    work_id: None,
                    tasks_max: 0,
                }],
            },
        )
        .expect("save");
        // proc self points into the scope, like systemd-run would leave it
        std::fs::write(w.proc_root.join("self/cgroup"), format!("0::{cg}\n")).expect("w");
        // fake systemctl
        let systemctl = w.root.join("systemctl-fake.sh");
        std::fs::write(
            &systemctl,
            format!(
                "#!/bin/sh\nfor a in \"$@\"; do if [ \"$a\" = \"kill\" ]; then exit 0; fi; done\nprop=\"\"; prev=\"\"\nfor a in \"$@\"; do if [ \"$prev\" = \"-p\" ]; then prop=\"$a\"; fi; prev=\"$a\"; done\ncase \"$prop\" in\nInvocationID) echo inv-1;;\nControlGroup) echo \"{cg}\";;\nDescription) echo \"cida admit {id} (builder)\";;\nActiveState) echo active;;\nesac\n"
            ),
        )
        .expect("w");
        crate::test_exe::make_executable(&systemctl);
        // fake cgroup files, read by enter after the command ends: a small RAM peak
        // and a large committed size (anon + swap), memory.high correctly applied.
        // Like a real scope after its command has ended: nothing is resident or swapped any
        // more, only the peaks remain (RAM 96 MiB held by memory.high, 300 MiB swap peak).
        std::fs::write(dir.join("memory.stat"), "anon 0\nshmem 0\n").expect("w");
        std::fs::write(dir.join("memory.swap.current"), "0\n").expect("w");
        std::fs::write(dir.join("memory.peak"), "100663296\n").expect("w");
        std::fs::write(dir.join("memory.swap.peak"), "314572800\n").expect("w");
        std::fs::write(dir.join("memory.high"), format!("{}\n", stop_kib * 1024)).expect("w");
        let cmd_script = w.root.join("cmd.sh");
        std::fs::write(&cmd_script, script_body).expect("w");
        crate::test_exe::make_executable(&cmd_script);
        let _ = command;
        let settings = Settings::default();
        let code = enter_scope(
            &id,
            &w.state,
            &w.proc_root,
            &w.cg_root,
            &systemctl.to_string_lossy(),
            &settings,
            &[cmd_script.to_string_lossy().into_owned()],
        );
        let peaks = peaks::load(&w.state)
            .classes
            .get("builder")
            .map(|c| c.peaks_kib.clone())
            .unwrap_or_default();
        // Any reservation left (enter normally removes it; the X4 case leaves stop_kib
        // checkable only via a second path — see below where command removes it too).
        let stop_left = reservations::peek_reservations(&w.state, &w.boot())
            .items
            .iter()
            .find(|r| r.id == id)
            .map(|r| r.stop_kib)
            .unwrap_or(u64::MAX);
        (code, peaks, stop_left)
    }

    #[test]
    fn enter_records_committed_not_just_ram_peak() {
        // memory.peak small, anon+swap large: recorded is the large one. The files are
        // written by the test before enter (the command is a no-op) so the directory is
        // known exactly; enter reads them after the command ends.
        let (code, peaks, _) = enter_case("committed-peak", 3072 * 1024, "#!/bin/sh\nexit 0\n", "");
        assert_eq!(code, 0, "enter must run the command");
        // upper bound of the committed size: RAM peak 96 MiB + swap peak 300 MiB = 405504 KiB
        assert_eq!(
            peaks,
            vec![405504],
            "recorded peak must be committed: {peaks:?}"
        );
    }

    #[test]
    fn enter_without_memory_high_warns_and_clears_stop_kib() {
        // memory.high absent: the command cannot be stopped; stop_kib must be cleared.
        // enter removes the reservation at the end, so observe stop_kib via the command
        // itself printing the file mid-run.
        let w = World::new("nohigh");
        let id = "b".repeat(32);
        let unit = reservations::unit_for(&id);
        let cg = format!("/user.slice/user-1000.slice/{unit}");
        let dir = w.cg_root.join("user.slice/user-1000.slice").join(&unit);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let stop_kib = 3072u64 * 1024;
        reservations::save(
            &w.state,
            &reservations::Reservations {
                boot_id: w.boot(),
                last_admitted_at: None,
                items: vec![reservations::Reservation {
                    id: id.clone(),
                    class: "builder".to_string(),
                    peak_kib: 2048 * 1024,
                    stop_kib,
                    owner_uid: w.uid(),
                    boot_id: w.boot(),
                    unit: unit.clone(),
                    granted_at: 1000,
                    state: ResState::Pending,
                    invocation_id: None,
                    cgroup: None,
                    cgroup_inode: None,
                    armed_at: None,
                    repo: None,
                    work_id: None,
                    tasks_max: 0,
                }],
            },
        )
        .expect("save");
        std::fs::write(w.proc_root.join("self/cgroup"), format!("0::{cg}\n")).expect("w");
        let systemctl = w.root.join("systemctl-fake.sh");
        std::fs::write(
            &systemctl,
            format!(
                "#!/bin/sh\nprop=\"\"; prev=\"\"\nfor a in \"$@\"; do if [ \"$prev\" = \"-p\" ]; then prop=\"$a\"; fi; prev=\"$a\"; done\ncase \"$prop\" in\nInvocationID) echo inv-1;;\nControlGroup) echo \"{cg}\";;\nDescription) echo \"cida admit {id} (builder)\";;\nActiveState) echo active;;\nesac\n"
            ),
        )
        .expect("w");
        crate::test_exe::make_executable(&systemctl);
        std::fs::write(dir.join("memory.stat"), "anon 1048576\nshmem 0\n").expect("w");
        std::fs::write(dir.join("memory.peak"), "1048576\n").expect("w");
        // no memory.high file at all
        let snapshot_out = w.root.join("mid-run.json");
        let cmd_script = w.root.join("cmd.sh");
        std::fs::write(
            &cmd_script,
            format!(
                "#!/bin/sh\ncat \"{}\" > \"{}\"\n",
                reservations::state_path(&w.state).display(),
                snapshot_out.display()
            ),
        )
        .expect("w");
        crate::test_exe::make_executable(&cmd_script);
        let settings = Settings::default();
        let code = enter_scope(
            &id,
            &w.state,
            &w.proc_root,
            &w.cg_root,
            &systemctl.to_string_lossy(),
            &settings,
            &[cmd_script.to_string_lossy().into_owned()],
        );
        assert_eq!(code, 0);
        let mid = std::fs::read_to_string(&snapshot_out).expect("mid-run snapshot");
        let doc: serde_json::Value = serde_json::from_str(&mid).expect("json");
        assert_eq!(
            doc["reservations"][0]["stop_kib"],
            serde_json::json!(0),
            "stop_kib must be cleared when memory.high is not applied: {mid}"
        );
        assert_eq!(doc["reservations"][0]["state"], serde_json::json!("armed"));
    }

    #[test]
    fn enter_with_correct_memory_high_keeps_stop_kib() {
        let w = World::new("highok");
        let id = "c".repeat(32);
        let unit = reservations::unit_for(&id);
        let cg = format!("/user.slice/user-1000.slice/{unit}");
        let dir = w.cg_root.join("user.slice/user-1000.slice").join(&unit);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let stop_kib = 3072u64 * 1024;
        reservations::save(
            &w.state,
            &reservations::Reservations {
                boot_id: w.boot(),
                last_admitted_at: None,
                items: vec![reservations::Reservation {
                    id: id.clone(),
                    class: "builder".to_string(),
                    peak_kib: 2048 * 1024,
                    stop_kib,
                    owner_uid: w.uid(),
                    boot_id: w.boot(),
                    unit: unit.clone(),
                    granted_at: 1000,
                    state: ResState::Pending,
                    invocation_id: None,
                    cgroup: None,
                    cgroup_inode: None,
                    armed_at: None,
                    repo: None,
                    work_id: None,
                    tasks_max: 0,
                }],
            },
        )
        .expect("save");
        std::fs::write(w.proc_root.join("self/cgroup"), format!("0::{cg}\n")).expect("w");
        let systemctl = w.root.join("systemctl-fake.sh");
        std::fs::write(
            &systemctl,
            format!(
                "#!/bin/sh\nprop=\"\"; prev=\"\"\nfor a in \"$@\"; do if [ \"$prev\" = \"-p\" ]; then prop=\"$a\"; fi; prev=\"$a\"; done\ncase \"$prop\" in\nInvocationID) echo inv-1;;\nControlGroup) echo \"{cg}\";;\nDescription) echo \"cida admit {id} (builder)\";;\nActiveState) echo active;;\nesac\n"
            ),
        )
        .expect("w");
        crate::test_exe::make_executable(&systemctl);
        std::fs::write(dir.join("memory.stat"), "anon 1048576\nshmem 0\n").expect("w");
        std::fs::write(dir.join("memory.peak"), "1048576\n").expect("w");
        std::fs::write(dir.join("memory.high"), format!("{}\n", stop_kib * 1024)).expect("w");
        let snapshot_out = w.root.join("mid-run.json");
        let cmd_script = w.root.join("cmd.sh");
        std::fs::write(
            &cmd_script,
            format!(
                "#!/bin/sh\ncat \"{}\" > \"{}\"\n",
                reservations::state_path(&w.state).display(),
                snapshot_out.display()
            ),
        )
        .expect("w");
        crate::test_exe::make_executable(&cmd_script);
        let settings = Settings::default();
        let code = enter_scope(
            &id,
            &w.state,
            &w.proc_root,
            &w.cg_root,
            &systemctl.to_string_lossy(),
            &settings,
            &[cmd_script.to_string_lossy().into_owned()],
        );
        assert_eq!(code, 0);
        let mid = std::fs::read_to_string(&snapshot_out).expect("mid-run snapshot");
        let doc: serde_json::Value = serde_json::from_str(&mid).expect("json");
        assert_eq!(
            doc["reservations"][0]["stop_kib"],
            serde_json::json!(stop_kib),
            "stop_kib must be unchanged when memory.high is applied: {mid}"
        );
    }

    #[test]
    fn memory_high_applied_cases() {
        let t = std::env::temp_dir().join(format!("cida-admit-high-{}", std::process::id()));
        crate::testsupport::gone_with_the_test(&t);
        let _ = std::fs::remove_dir_all(&t);
        std::fs::create_dir_all(&t).expect("mkdir");
        // absent
        assert!(!memory_high_applied(&t, 1024));
        std::fs::write(t.join("memory.high"), "max\n").expect("w");
        assert!(!memory_high_applied(&t, 1024));
        // correct (page-rounded)
        std::fs::write(t.join("memory.high"), format!("{}\n", 1024u64 * 1024)).expect("w");
        assert!(memory_high_applied(&t, 1024));
        // within 4096 of the page-rounded value
        std::fs::write(
            t.join("memory.high"),
            format!("{}\n", 1024u64 * 1024 + 4096),
        )
        .expect("w");
        assert!(memory_high_applied(&t, 1024));
        // a different number
        std::fs::write(t.join("memory.high"), "104857600\n").expect("w");
        assert!(!memory_high_applied(&t, 1024));
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn pids_max_applied_cases() {
        let t = std::env::temp_dir().join(format!("cida-admit-pids-{}", std::process::id()));
        crate::testsupport::gone_with_the_test(&t);
        let _ = std::fs::remove_dir_all(&t);
        std::fs::create_dir_all(&t).expect("mkdir");
        assert!(!pids_max_applied(&t, 2500));
        std::fs::write(t.join("pids.max"), "max\n").expect("w");
        assert!(!pids_max_applied(&t, 2500));
        std::fs::write(t.join("pids.max"), "2500\n").expect("w");
        assert!(pids_max_applied(&t, 2500));
        std::fs::write(t.join("pids.max"), "42\n").expect("w");
        assert!(!pids_max_applied(&t, 2500));
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn enter_keeps_tasks_max_when_pids_max_not_applied() {
        // pids.max is "max" (not delegated): enter warns (stderr, not asserted here)
        // and must keep tasks_max on the reservation while the command runs.
        let w = World::new("pidsnotapplied");
        let id = "d".repeat(32);
        let unit = reservations::unit_for(&id);
        let cg = format!("/user.slice/user-1000.slice/{unit}");
        let dir = w.cg_root.join("user.slice/user-1000.slice").join(&unit);
        std::fs::create_dir_all(&dir).expect("mkdir");
        reservations::save(
            &w.state,
            &reservations::Reservations {
                boot_id: w.boot(),
                last_admitted_at: None,
                items: vec![reservations::Reservation {
                    id: id.clone(),
                    class: "compile".to_string(),
                    peak_kib: 2048 * 1024,
                    stop_kib: 0,
                    owner_uid: w.uid(),
                    boot_id: w.boot(),
                    unit: unit.clone(),
                    granted_at: 1000,
                    state: ResState::Pending,
                    invocation_id: None,
                    cgroup: None,
                    cgroup_inode: None,
                    armed_at: None,
                    repo: Some("example/repo".to_string()),
                    work_id: Some("step-7".to_string()),
                    tasks_max: 2500,
                }],
            },
        )
        .expect("save");
        std::fs::write(w.proc_root.join("self/cgroup"), format!("0::{cg}\n")).expect("w");
        let systemctl = w.root.join("systemctl-fake.sh");
        std::fs::write(
            &systemctl,
            format!(
                "#!/bin/sh\nprop=\"\"; prev=\"\"\nfor a in \"$@\"; do if [ \"$prev\" = \"-p\" ]; then prop=\"$a\"; fi; prev=\"$a\"; done\ncase \"$prop\" in\nInvocationID) echo inv-1;;\nControlGroup) echo \"{cg}\";;\nActiveState) echo active;;\nesac\n"
            ),
        )
        .expect("w");
        crate::test_exe::make_executable(&systemctl);
        std::fs::write(dir.join("memory.stat"), "anon 1048576\nshmem 0\n").expect("w");
        std::fs::write(dir.join("memory.peak"), "2097152\n").expect("w");
        std::fs::write(dir.join("pids.max"), "max\n").expect("w");
        std::fs::write(dir.join("pids.current"), "3\n").expect("w");
        let snapshot_out = w.root.join("mid-run.json");
        let cmd_script = w.root.join("cmd.sh");
        std::fs::write(
            &cmd_script,
            format!(
                "#!/bin/sh\ncat \"{}\" > \"{}\"\n",
                reservations::state_path(&w.state).display(),
                snapshot_out.display()
            ),
        )
        .expect("w");
        crate::test_exe::make_executable(&cmd_script);
        let settings = Settings::default();
        let code = enter_scope(
            &id,
            &w.state,
            &w.proc_root,
            &w.cg_root,
            &systemctl.to_string_lossy(),
            &settings,
            &[cmd_script.to_string_lossy().into_owned()],
        );
        assert_eq!(code, 0);
        let mid = std::fs::read_to_string(&snapshot_out).expect("mid-run snapshot");
        let doc: serde_json::Value = serde_json::from_str(&mid).expect("json");
        assert_eq!(
            doc["reservations"][0]["tasks_max"],
            serde_json::json!(2500),
            "tasks_max must be kept when pids.max is not applied: {mid}"
        );
        assert_eq!(
            doc["reservations"][0]["repo"],
            serde_json::json!("example/repo")
        );
        assert_eq!(
            doc["reservations"][0]["work_id"],
            serde_json::json!("step-7")
        );
        // finished scope peak recorded under class and repo
        let p = peaks::load(&w.state);
        assert_eq!(p.classes["compile"].peaks_kib, vec![2048]);
        assert_eq!(
            p.repo_classes["example/repo"]["compile"].peaks_kib,
            vec![2048]
        );
    }
}
