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

use crate::admit::peaks;
use crate::admit::probe::{parse_proc_self_cgroup, Probe};
use crate::admit::reservations::{self, ResState};
use crate::admit::units::{SystemctlUnits, Units as _};
use crate::admit::Request;
use crate::admit::{decide_with_reserved, format_json, format_text, resolve_peak, Settings};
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
}

/// The gate + scope start of `cida admit run`. `on_pending` prints the verdict line; the
/// caller prints according to `--json`.
pub fn run_scope(
    settings: &Settings,
    request: &Request,
    probe_impl: &dyn Probe,
    opts: &RunToEnter,
    id_out: &mut Option<String>,
) -> i32 {
    let now = reservations::now_epoch();
    let state_dir = &opts.state_dir;
    let boot_id = reservations::current_boot_id(&opts.proc_root);
    let owner_uid = reservations::self_uid(&opts.proc_root);

    // The snapshot (which SLEEPS `refault_window_ms` between two counter reads) is taken
    // BEFORE the reservations lock: the critical section below contains no sleep and no
    // process spawn, so a concurrent start never waits out another start's refault window.
    let snapshot_result = probe_impl.snapshot(settings.window_pub());

    // The decision + reservation is ONE critical section under the reservations lock.
    let mut verdict: Option<(bool, u64, u64, Vec<String>, serde_json::Value, String)> = None;
    let result = reservations::with_reservations(state_dir, &boot_id, |res| {
        let _changed = reservations::prune_expired_pending(res, now, settings.reservation_ttl_s);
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
        let decision = decide_with_reserved(&snapshot, settings, request, peak, reserved);
        let stop_kib = if settings
            .stoppable_classes
            .iter()
            .any(|c| c == &request.class)
        {
            (decision.peak_kib as u128 * settings.stop_factor_percent as u128 / 100)
                .min(u64::MAX as u128) as u64
        } else {
            0
        };
        let mut new_id: Option<String> = None;
        if decision.allow && decision.granted >= 1 {
            // One implementation with the library API: pushing the pending
            // reservation inside this same critical section.
            let id = reservations::new_id();
            res.items.push(reservations::Reservation {
                id: id.clone(),
                class: request.class.clone(),
                peak_kib: decision.peak_kib,
                stop_kib,
                owner_uid,
                boot_id: boot_id.clone(),
                unit: reservations::unit_for(&id),
                granted_at: now,
                state: ResState::Pending,
                invocation_id: None,
                cgroup: None,
                cgroup_inode: None,
                armed_at: None,
            });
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
        return 1;
    }
    let Some((allow, _peak_kib, stop_kib, _reasons, doc, text)) = verdict else {
        return 1;
    };
    if request.json {
        if doc.is_null() {
            // Unreadable snapshot: same fail-closed shape as the gate.
            print_json_refusal(request, settings, text);
        } else {
            eprintln!("{}", insert_run_fields(&doc, id_out.as_deref()));
        }
    } else {
        eprintln!("{text}");
        if let Some(id) = id_out.as_deref() {
            if allow {
                eprintln!("scope: {}", reservations::unit_for(id));
            }
        }
    }
    if !allow {
        // Gate refusal of `admit run`: exit 3, nothing started.
        return 3;
    }
    let Some(id) = id_out.clone() else {
        return 1;
    };
    let unit = reservations::unit_for(&id);

    // Spawn systemd-run. Fail closed: no scope, no start.
    let exe = opts.current_exe.clone();
    let mut cmd = Command::new(&opts.systemd_run);
    cmd.args([
        "--user",
        "--scope",
        "--quiet",
        "--collect",
        &format!("--unit={unit}"),
    ])
    .arg(format!("--description=cida admit {id} ({})", request.class));
    if request.json {
        // keep stdout for the verdict JSON; the scope's output still inherits stdio
    }
    if stop_kib > 0 {
        cmd.arg(format!(
            "--property=MemoryHigh={}",
            stop_kib.saturating_mul(1024)
        ));
    }
    cmd.arg(&exe)
        .args(["admit", "enter", "--id", &id, "--state-dir"])
        .arg(state_dir);
    for extra in &opts.enter_extra {
        cmd.arg(extra);
    }
    cmd.arg("--").args(&opts.command);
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
            return 1;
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
    // Did systemd-run ever start the scope? If our reservation is still `pending`,
    // `enter` never ran: the scope could not be started, and systemd-run's exit status
    // must not masquerade as the command's. Exit 5 for that case. If it is armed (enter
    // armed it and removes it at the end) or already gone, the normal case, the
    // command's status passes through unchanged.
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
        return 5;
    }
    code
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
        "peak_source": "unmeasured",
        "peak_runs": serde_json::Value::Null,
        "peak_kib": 0,
        "swapout_per_s": serde_json::Value::Null,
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
    let facts = match units.show(&unit) {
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
        let class = reservations::with_reservations(state_dir, &boot_id, |res| {
            res.find(id).map(|r| r.class.clone())
        })
        .ok()
        .flatten();
        if let Some(class) = class {
            let _ = peaks::record_and_save(state_dir, &class, peak_kib, settings);
        }
    }
    let _ = reservations::remove_id(state_dir, &boot_id, id);
    code
}

/// Whether `<dir>/memory.high` holds the stop threshold: a number equal to
/// `stop_kib * 1024` rounded to the page size (any value within 4096 bytes of it).
/// Absent, `max`, or a different number: not applied.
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
            refaults_per_s: Some(0.0),
            swapout_per_s: None,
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
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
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
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&systemctl, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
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
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&cmd_script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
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
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&systemctl, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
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
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&cmd_script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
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
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&systemctl, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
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
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&cmd_script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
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
}
