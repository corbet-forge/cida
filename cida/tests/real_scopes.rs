//! Real-process, real-scope integration tests: real `systemd-run --user --scope`
//! cgroups with real `cida admit run`, real `cida guard` and real `cida status`.
//!
//! The allocating/forking children are this test binary itself
//! (`std::env::current_exe()`), run only when `CIDA_REAL_SCOPE_HELPER=1` is in
//! the environment, so `cargo test -- --ignored` by accident is harmless: the
//! helpers return immediately without that variable.
//!
//! Every test child is strictly bounded: allocations are capped (64 MiB),
//! holds are capped (30 s), the fork helper spawns at most 80 `sleep`
//! processes of at most 15 s each, and every admitted worker runs under a
//! tight `TasksMax` process ceiling inside its scope. When no systemd user
//! manager with delegated `memory` + `pids` controllers is available the
//! tests skip gracefully — unless `CIDA_REQUIRE_REAL_SCOPE_TESTS=1` is set,
//! in which case they fail loudly.

#[path = "../../testsupport/folders.rs"]
mod testsupport;

use cida::admit::events::FakeWaiter;
use cida::admit::probe::RollingProbe;
use cida::admit::units::SystemctlUnits;
use cida::admit::watch::{Engine, Watcher};
use cida::admit::Settings;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const HELPER_ENV: &str = "CIDA_REAL_SCOPE_HELPER";

/// `CIDA_ADMIT_*` variables that must not leak from the invoking environment
/// into the `cida` processes spawned here: every setting that matters is
/// passed explicitly instead. The guard-swapin knobs are cleared too, so a
/// developer environment cannot silently tighten/loosen the pause proof.
const ADMIT_ENV_TO_CLEAR: &[&str] = &[
    "CIDA_ADMIT_GUARD_PAUSE_COOLDOWN_S",
    "CIDA_ADMIT_GUARD_RESUME_SWAPIN_PER_S",
    "CIDA_ADMIT_GUARD_SWAPIN_GATE_PER_S",
    "CIDA_ADMIT_GUARD_SWAPIN_WINDOW_S",
    "CIDA_ADMIT_PRESSURE_FULL_GATE",
    "CIDA_ADMIT_SWAPIN_GATE_PER_S",
    "CIDA_ADMIT_ARC_CREDIT_PERCENT",
    "CIDA_ADMIT_CLASS_DEFAULTS",
    "CIDA_ADMIT_CONFIG",
    "CIDA_ADMIT_CONFIRM_INTERVAL_MS",
    "CIDA_ADMIT_COOLDOWN_S",
    "CIDA_ADMIT_DEFAULT_PEAK_MIB",
    "CIDA_ADMIT_GRACE_S",
    "CIDA_ADMIT_GROWTH_WINDOW_S",
    "CIDA_ADMIT_GUARD_FLOOR_MIB",
    "CIDA_ADMIT_NOTIFY_CMD",
    "CIDA_ADMIT_PEAK_MARGIN_PERCENT",
    "CIDA_ADMIT_PEAK_WINDOW",
    "CIDA_ADMIT_PRESSURE_AVG10_GATE",
    "CIDA_ADMIT_PRESSURE_AVG60_GATE",
    "CIDA_ADMIT_PSI_TRIGGER_STALL_US",
    "CIDA_ADMIT_PSI_TRIGGER_WINDOW_US",
    "CIDA_ADMIT_REFAULT_GATE_PER_S",
    "CIDA_ADMIT_REFAULT_WINDOW_MS",
    "CIDA_ADMIT_RESERVATION_TTL_S",
    "CIDA_ADMIT_RESERVE_MIB",
    "CIDA_ADMIT_STATE",
    "CIDA_ADMIT_STOP_FACTOR_PERCENT",
    "CIDA_ADMIT_STOP_SAMPLES",
    "CIDA_ADMIT_STOPPABLE_CLASSES",
    "CIDA_ADMIT_STOPS_EVENTS_FILE",
    "CIDA_ADMIT_STOPS_FILE",
    "CIDA_ADMIT_SWAPOUT_GATE_PER_S",
    "CIDA_ADMIT_TASKS_MAX",
    "CIDA_ADMIT_UNMEASURED_PEAK_MIB",
    "CIDA_ADMIT_WAIT_RETRY_MS",
];

// ---------------------------------------------------------------------------
// Pure-Rust child helpers (run only under CIDA_REAL_SCOPE_HELPER=1)
// ---------------------------------------------------------------------------

fn helper_active() -> bool {
    std::env::var(HELPER_ENV).as_deref() == Ok("1")
}

fn env_capped(name: &str, default: u64, cap: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(default)
        .min(cap)
}

/// Allocating child: commit `CIDA_HELPER_ALLOC_MIB` MiB (default 32, capped
/// at 64), announce readiness, then hold for `CIDA_HELPER_HOLD_SECS` seconds
/// (default 20, capped at 30) unless killed first.
#[test]
#[ignore]
fn helper_alloc_child() {
    if !helper_active() {
        return;
    }
    let target_mib = env_capped("CIDA_HELPER_ALLOC_MIB", 32, 64) as usize;
    let hold_secs = env_capped("CIDA_HELPER_HOLD_SECS", 20, 30);
    let mut chunks: Vec<Vec<u8>> = Vec::new();
    for _ in 0..target_mib {
        let mut buf = vec![0u8; 1024 * 1024];
        let mut off = 0usize;
        while off < buf.len() {
            buf[off] = 1;
            off += 4096;
        }
        chunks.push(buf);
    }
    if let Ok(path) = std::env::var("CIDA_HELPER_READY_FILE") {
        if !path.trim().is_empty() {
            let _ = std::fs::write(&path, "ready\n");
        }
    }
    let deadline = Instant::now() + Duration::from_secs(hold_secs);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(chunks);
}

/// Endless-forking child: keep spawning `/bin/sleep 15` processes — at most
/// 80 successful spawns, handles kept for at most 15 s — retrying briefly
/// when a spawn fails (inside a `TasksMax` scope that is the kernel hitting
/// `pids.max`). All spawned children are reaped on exit, so even outside a
/// cgroup this is never an unbounded fork bomb.
#[test]
#[ignore]
fn helper_fork_child() {
    if !helper_active() {
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut children: Vec<Child> = Vec::new();
    while children.len() < 80 && Instant::now() < deadline {
        match Command::new("/bin/sleep")
            .arg("15")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => children.push(child),
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
        let mut i = 0;
        while i < children.len() {
            if matches!(children[i].try_wait(), Ok(Some(_))) {
                let mut done = children.swap_remove(i);
                let _ = done.wait();
            } else {
                i += 1;
            }
        }
    }
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
        let mut i = 0;
        while i < children.len() {
            if matches!(children[i].try_wait(), Ok(Some(_))) {
                let mut done = children.swap_remove(i);
                let _ = done.wait();
            } else {
                i += 1;
            }
        }
        if children.is_empty() {
            break;
        }
    }
    for child in children.iter_mut() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

// ---------------------------------------------------------------------------
// Availability probe, small process helpers, RAII cleanup
// ---------------------------------------------------------------------------

/// Wait for a child with a deadline; on timeout kill and reap it, returning
/// `None`.
fn wait_child_timeout(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Whether real systemd user scopes with delegated `memory` + `pids`
/// controllers are available on this host. Panics when unavailable and
/// `CIDA_REQUIRE_REAL_SCOPE_TESTS=1`; otherwise prints a skip notice.
fn real_scopes_available() -> bool {
    let script = "cg=$(awk -F: '/^0::/{print $3}' /proc/self/cgroup); \
        test -r \"/sys/fs/cgroup$cg/memory.high\" \
        && test -r \"/sys/fs/cgroup$cg/pids.events\" \
        && grep -qx 32 \"/sys/fs/cgroup$cg/pids.max\"";
    let mut cmd = Command::new("systemd-run");
    cmd.args([
        "--user",
        "--scope",
        "--quiet",
        "--collect",
        "--property=TasksMax=32",
        "--property=MemoryHigh=67108864",
        "--",
        "/bin/sh",
        "-c",
        script,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    let available = match cmd.spawn() {
        Ok(mut child) => wait_child_timeout(&mut child, Duration::from_secs(10))
            .is_some_and(|status| status.success()),
        Err(_) => false,
    };
    if available {
        return true;
    }
    if std::env::var("CIDA_REQUIRE_REAL_SCOPE_TESTS").as_deref() == Ok("1") {
        panic!(
            "CIDA_REQUIRE_REAL_SCOPE_TESTS=1 but systemd user scopes with memory+pids delegation are unavailable"
        );
    }
    count_skipped();
    false
}

/// Says each skip past the test harness's capture, and ends the run with how many there were.
// The counter is never waited for: it prints once this process is gone, and init reaps it.
#[allow(clippy::zombie_processes)]
fn count_skipped() {
    static COUNTER: std::sync::OnceLock<Mutex<std::process::ChildStdin>> =
        std::sync::OnceLock::new();
    let counter = COUNTER.get_or_init(|| {
        // It reads until this process is gone, however it ends, and then says the number.
        let mut child = Command::new("sh")
            .args([
                "-c",
                "n=0; while read -r _; do n=$((n+1)); done; echo \"SKIPPED: $n\" >&2",
            ])
            .stdin(Stdio::piped())
            .spawn()
            .expect("sh");
        Mutex::new(child.stdin.take().expect("stdin"))
    });
    let mut counter = counter.lock().unwrap_or_else(|e| e.into_inner());
    writeln!(counter, "skipped").expect("count");
    writeln!(
        std::io::stderr(),
        "SKIPPED (no systemd user scopes with memory+pids delegation): {}",
        std::thread::current().name().unwrap_or("?")
    )
    .expect("stderr");
}

/// A spawned background process (`cida guard` or `cida admit run`) plus its
/// temporary root. Dropping it kills any leftover `cida-admit-*.scope`
/// recorded in the state directory, then the process itself, then removes
/// the temporary directory — no leaked processes or scopes even on failure.
struct GuardProcess {
    child: Option<Child>,
    root: PathBuf,
    state_dir: PathBuf,
    /// Only the process that owns the test root removes it on drop. A
    /// candidate that lost its `_measure` race must not delete the shared
    /// root out from under the retry that reuses it.
    owns_root: bool,
}

impl GuardProcess {
    fn spawn(root: PathBuf, state_dir: PathBuf, cmd: Command) -> GuardProcess {
        Self::spawn_inner(root, state_dir, cmd, true)
    }

    /// Spawn without owning the test root: dropping this process kills the
    /// child and its scopes but leaves the shared root for a retry.
    fn spawn_detached(root: PathBuf, state_dir: PathBuf, cmd: Command) -> GuardProcess {
        Self::spawn_inner(root, state_dir, cmd, false)
    }

    fn spawn_inner(
        root: PathBuf,
        state_dir: PathBuf,
        mut cmd: Command,
        owns_root: bool,
    ) -> GuardProcess {
        cmd.stdin(Stdio::null());
        let child = cmd.spawn().expect("spawn background cida process");
        GuardProcess {
            child: Some(child),
            root,
            state_dir,
            owns_root,
        }
    }

    /// Take ownership of the shared test root (removed when this process drops).
    fn claim_root(&mut self) {
        self.owns_root = true;
    }

    fn try_wait(&mut self) -> Option<ExitStatus> {
        self.child
            .as_mut()
            .and_then(|c| c.try_wait().ok())
            .flatten()
    }

    fn wait_timeout(&mut self, timeout: Duration, what: &str) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.try_wait() {
                return status;
            }
            if Instant::now() >= deadline {
                panic!("{what} did not finish within {} s", timeout.as_secs());
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn kill_scopes(&self) {
        let Ok(text) = std::fs::read_to_string(self.state_dir.join("reservations.json")) else {
            return;
        };
        let Ok(doc) = serde_json::from_str::<serde_json::Value>(&text) else {
            return;
        };
        let Some(items) = doc["reservations"].as_array() else {
            return;
        };
        for item in items {
            let Some(unit) = item["unit"].as_str() else {
                continue;
            };
            if !unit.starts_with("cida-admit-") || !unit.ends_with(".scope") {
                continue;
            }
            // Defensive SIGCONT first: a worker left stopped (T) cannot be
            // killed cleanly and must never be orphaned in teardown.
            let mut cont = Command::new("systemctl");
            cont.args([
                "--user",
                "kill",
                "--signal=SIGCONT",
                "--kill-whom=all",
                unit,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
            if let Ok(mut child) = cont.spawn() {
                let _ = wait_child_timeout(&mut child, Duration::from_secs(5));
            }
            let mut cmd = Command::new("systemctl");
            cmd.args([
                "--user",
                "kill",
                "--signal=SIGKILL",
                "--kill-whom=all",
                unit,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
            if let Ok(mut child) = cmd.spawn() {
                let _ = wait_child_timeout(&mut child, Duration::from_secs(5));
            }
        }
    }
}

impl Drop for GuardProcess {
    fn drop(&mut self) {
        self.kill_scopes();
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if self.owns_root {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

static NEXT_ROOT: AtomicUsize = AtomicUsize::new(0);

fn test_root(tag: &str) -> (PathBuf, PathBuf) {
    let n = NEXT_ROOT.fetch_add(1, Ordering::SeqCst);
    let root =
        std::env::temp_dir().join(format!("cida-real-scopes-{tag}-{}-{n}", std::process::id()));
    testsupport::gone_with_the_test(&root);
    let _ = std::fs::remove_dir_all(&root);
    let state = root.join("state");
    std::fs::create_dir_all(&state).expect("create state dir");
    (root, state)
}

fn wait_until<F: FnMut() -> bool>(timeout: Duration, what: &str, mut cond: F) {
    let deadline = Instant::now() + timeout;
    while !cond() {
        if Instant::now() >= deadline {
            panic!("timed out after {} s waiting for {what}", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_cida")
}

fn cida_command() -> Command {
    let mut cmd = Command::new(bin());
    for name in ADMIT_ENV_TO_CLEAR {
        cmd.env_remove(name);
    }
    // An enclosing `cida admit run` (the test run itself) must not make these runs its members.
    cmd.env_remove("CIDA_ADMIT_HELD");
    // Nothing inherited names the memory gate; each caller sets its own (`own_seats`).
    cmd.env_remove("CIDA_ADMIT_SHARED_DIR");
    cmd.env_remove("CIDA_ADMIT_SHARED_DIR_FILE");
    cmd
}

/// Seats of the test's own: with the machine's directory a run queues behind other sessions, and inside an
/// admitted run it finds that run's booking among its parents and takes no seat.
fn own_seats(cmd: &mut Command, state: &Path) {
    let shared = state.join("shared");
    std::fs::create_dir_all(&shared).expect("the test's seat directory");
    cmd.env("CIDA_ADMIT_SHARED_DIR", &shared);
}

/// Threshold flags that keep unrelated host load from refusing admission,
/// while everything exercised stays real (scope, cgroup files, guard).
/// Owner policy 2026-12-21: space + quiet swap decide. No `--reserve-mib` and
/// no PSI-`some` pressure gates (deprecated, no longer gating); the swap-in
/// gate is set huge so host background swap noise never flakes admission.
/// `--tasks-max` stays: the process ceiling is the fault stop, unchanged.
fn loose_gates() -> Vec<String> {
    vec![
        "--swapin-gate-per-s".to_string(),
        "100000000".to_string(),
        "--pressure-full-gate".to_string(),
        "100".to_string(),
        "--refault-window-ms".to_string(),
        "0".to_string(),
        "--arc-credit-percent".to_string(),
        "50".to_string(),
    ]
}

/// A `cida admit run` command line for one worker.
fn admit_run_command(
    state: &Path,
    class: &str,
    peak_mib: u64,
    tasks_max: u64,
    extra: &[&str],
    command: &[String],
) -> Command {
    let mut cmd = cida_command();
    own_seats(&mut cmd, state);
    cmd.args(["admit", "run", "--class", class, "--peak-mib"])
        .arg(peak_mib.to_string())
        .args(["--tasks-max"])
        .arg(tasks_max.to_string())
        .args(loose_gates())
        .arg("--state-dir")
        .arg(state)
        .args(extra.iter().copied())
        .arg("--")
        .args(command);
    cmd
}

/// This test binary invoking one of the helpers above.
fn helper_invocation(filter: &str) -> Vec<String> {
    let exe = std::env::current_exe().expect("current exe");
    vec![
        exe.to_string_lossy().into_owned(),
        "--exact".to_string(),
        "--ignored".to_string(),
        "--nocapture".to_string(),
        "--test-threads=1".to_string(),
        filter.to_string(),
    ]
}

fn helper_env(mut cmd: Command, alloc_mib: Option<u64>, hold_secs: Option<u64>) -> Command {
    cmd.env(HELPER_ENV, "1");
    if let Some(mib) = alloc_mib {
        cmd.env("CIDA_HELPER_ALLOC_MIB", mib.to_string());
    }
    if let Some(secs) = hold_secs {
        cmd.env("CIDA_HELPER_HOLD_SECS", secs.to_string());
    }
    cmd
}

/// Start the real `cida guard` in the background.
fn spawn_guard(root: &Path, state: &Path, extra: &[&str]) -> GuardProcess {
    let mut cmd = cida_command();
    own_seats(&mut cmd, state);
    cmd.arg("guard").arg("--state-dir").arg(state).args(extra);
    let guard = GuardProcess::spawn(root.to_path_buf(), state.to_path_buf(), cmd);
    std::thread::sleep(Duration::from_millis(500));
    guard
}

fn status_json(state: &Path) -> serde_json::Value {
    let mut cmd = cida_command();
    own_seats(&mut cmd, state);
    let out = cmd
        .args(["status", "--json", "--state-dir"])
        .arg(state)
        .output()
        .expect("run cida status");
    assert!(
        out.status.success(),
        "cida status failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("cida status prints one JSON object")
}

fn worker_by_work_id<'a>(
    doc: &'a serde_json::Value,
    work_id: &str,
) -> Option<&'a serde_json::Value> {
    doc["workers"]
        .as_array()?
        .iter()
        .find(|w| w["work_id"] == serde_json::json!(work_id))
}

fn stops(state: &Path) -> Vec<serde_json::Value> {
    let Ok(text) = std::fs::read_to_string(state.join("stops.jsonl")) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn requeue_entry<'a>(doc: &'a serde_json::Value, work_id: &str) -> Option<&'a serde_json::Value> {
    doc["requeue"]
        .as_array()?
        .iter()
        .find(|e| e["work_id"] == serde_json::json!(work_id))
}

fn output_text(out: &std::process::Output) -> String {
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    text
}

// ---------------------------------------------------------------------------
// 1. Real scope + status + per-repo peak learning
// ---------------------------------------------------------------------------

#[test]
fn real_scope_hands_arguments_over_as_written() {
    if !real_scopes_available() {
        return;
    }
    let (root, state) = test_root("as-written");
    let command: Vec<String> = ["printf", "%s", "$$ ${HOME} $HOME"]
        .iter()
        .map(|a| a.to_string())
        .collect();
    let out = admit_run_command(&state, "compile", 64, 64, &[], &command)
        .output()
        .expect("cida admit run");
    let _ = std::fs::remove_dir_all(&root);
    assert!(
        String::from_utf8_lossy(&out.stdout).ends_with("$$ ${HOME} $HOME"),
        "{}",
        output_text(&out)
    );
}

/// `cida run` under real scopes: the job's wrapper writes its own pid (a scope expands the `$$` that
/// asks for it unless told not to), its result is recorded, and it runs once.
#[test]
fn real_scope_engine_job_writes_its_pid_and_runs_once() {
    if !real_scopes_available() {
        return;
    }
    let (root, state) = test_root("engine-job");
    let ledger_dir = root.join("ledger");
    let script = root.join("attempt.sh");
    std::fs::write(
        &script,
        format!(
            "echo x >> '{}/runs'\n\
             printf '{{\"outcome\":\"passed\",\"commit_id\":\"c1\",\"builder_maker\":\"a\"}}' > \"$CIDA_RESULT_FILE\"\n",
            root.display()
        ),
    )
    .expect("script");
    let config = root.join("ex.toml");
    std::fs::write(
        &config,
        format!(
            "[defaults]\ntick_ms = 100\nheadroom_floor_mib = 64\npressure_full_pct = 100\n\
             [executors.attempt]\nzones = [\"private\"]\ncommand = [\"sh\", \"{}\"]\n\
             timeout_secs = 60\nallowance_mib = 64\n",
            script.display()
        ),
    )
    .expect("config");
    let class = cida::ledger::model::SliceClass {
        zone: cida::ledger::model::Zone::Private,
        work_kind: cida::ledger::model::WorkKind::AgenticCoding,
    };
    let ledger = cida::ledger::Ledger::open(&ledger_dir);
    let slice = ledger
        .add_slice("o/r", "t", None, None, &[], Some("b0"), None, class, 1)
        .expect("slice");
    let stats = cida::dispatch::Dispatcher::new(cida::dispatch::DispatchOptions {
        config: cida::dispatch::config::ExecutorConfig::load(&config).expect("config"),
        ledger_dir: ledger_dir.clone(),
        state_dir: state.clone(),
        proc_root: PathBuf::from("/proc"),
        cgroup_root: PathBuf::from("/sys/fs/cgroup"),
        systemd_run: "systemd-run".into(),
        systemctl: "systemctl".into(),
        current_exe: PathBuf::from(bin()),
        use_systemd: true,
        admit_settings: Settings {
            swapin_gate_per_s: 1e8,
            pressure_full_gate: 100.0,
            refault_window_ms: 0,
            ..Settings::default()
        },
        until_idle: true,
        max_ticks: Some(300),
        tick_override_ms: Some(100),
        holder_prefix: "t".into(),
        test_stall_ready: false,
    })
    .run()
    .expect("run");

    let results = state.join("results");
    let pids: Vec<String> = std::fs::read_dir(&results)
        .expect("results")
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "pid"))
        .map(|e| std::fs::read_to_string(e.path()).expect("pid file"))
        .collect();
    let outcome = ledger
        .snapshot()
        .expect("snapshot")
        .items
        .values()
        .find(|i| i.slice_id.as_ref() == Some(&slice.id) && i.outcome.is_some())
        .and_then(|i| i.outcome.clone());
    let runs = std::fs::read_to_string(root.join("runs")).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(pids.len(), 1, "{pids:?} {stats:?}");
    assert!(pids[0].trim().parse::<u32>().is_ok(), "{pids:?} {stats:?}");
    assert!(
        matches!(outcome, Some(cida::ledger::model::Outcome::Passed { .. })),
        "{outcome:?} {stats:?}"
    );
    assert_eq!(runs.lines().count(), 1, "{stats:?}");
}

#[test]
fn real_scope_status_and_repo_peak_learning() {
    if !real_scopes_available() {
        return;
    }
    let (root, state) = test_root("status");
    let ready = root.join("ready-demo-1");
    let mut cmd = admit_run_command(
        &state,
        "compile",
        32,
        32,
        &["--repo", "example/real-demo", "--work-id", "demo-1"],
        &helper_invocation("helper_alloc_child"),
    );
    cmd.env("CIDA_HELPER_READY_FILE", &ready);
    let mut admit = GuardProcess::spawn(
        root.clone(),
        state.clone(),
        helper_env(cmd, Some(12), Some(3)),
    );

    wait_until(Duration::from_secs(15), "alloc helper ready marker", || {
        ready.exists()
    });

    let mut last_status = serde_json::Value::Null;
    wait_until(
        Duration::from_secs(10),
        "armed demo-1 worker in status",
        || {
            last_status = status_json(&state);
            worker_by_work_id(&last_status, "demo-1").is_some_and(|w| {
                w["state"] == serde_json::json!("armed")
                    && w["memory_current_kib"].as_u64().is_some_and(|v| v >= 8192)
                    && w["pids_current"].as_u64().is_some_and(|v| v >= 1)
            })
        },
    );

    let worker = worker_by_work_id(&last_status, "demo-1").expect("worker present");
    assert_eq!(worker["class"], serde_json::json!("compile"));
    assert_eq!(worker["repo"], serde_json::json!("example/real-demo"));
    assert_eq!(worker["work_id"], serde_json::json!("demo-1"));
    assert!(
        worker["memory_current_kib"]
            .as_u64()
            .is_some_and(|v| v >= 8192),
        "memory_current_kib: {}",
        worker["memory_current_kib"]
    );
    assert!(
        worker["pids_current"].as_u64().is_some_and(|v| v >= 1),
        "pids_current: {}",
        worker["pids_current"]
    );
    assert_eq!(worker["pids_max"], serde_json::json!(32));
    assert_eq!(worker["paused"], serde_json::json!(false));
    assert!(
        last_status["memory"]["mem_available_kib"]
            .as_u64()
            .is_some_and(|v| v > 0),
        "mem_available_kib: {}",
        last_status["memory"]["mem_available_kib"]
    );

    let status = admit.wait_timeout(Duration::from_secs(20), "demo-1 admit run");
    assert_eq!(status.code(), Some(0));

    let peaks_text =
        std::fs::read_to_string(state.join("peaks.json")).expect("peaks.json recorded for demo-1");
    let peaks: serde_json::Value =
        serde_json::from_str(&peaks_text).expect("peaks.json is one JSON object");
    let repo_peak = peaks["repo_classes"]["example/real-demo"]["compile"]["peaks_kib"]
        .as_array()
        .and_then(|arr| arr.iter().filter_map(serde_json::Value::as_u64).max())
        .unwrap_or(0);
    let class_peak = peaks["classes"]["compile"]["peaks_kib"]
        .as_array()
        .and_then(|arr| arr.iter().filter_map(serde_json::Value::as_u64).max())
        .unwrap_or(0);
    assert!(
        repo_peak >= 8192,
        "repo_classes[example/real-demo][compile] peak {repo_peak} KiB < 8192 KiB: {peaks_text}"
    );
    assert!(
        class_peak >= 8192,
        "classes[compile] peak {class_peak} KiB < 8192 KiB: {peaks_text}"
    );

    // Regression pin (owner policy 2026-12-21): the learned peak is what a
    // later `cida admit` for this class+repo resolves — PeakSource::Measured.
    let mut cmd = cida_command();
    own_seats(&mut cmd, &state);
    let out = cmd
        .args([
            "admit",
            "--class",
            "compile",
            "--repo",
            "example/real-demo",
            "--work-id",
            "demo-1",
            "--json",
            "--state-dir",
        ])
        .arg(&state)
        // The learned peak is asked about, not whether this machine swaps right now.
        .args(loose_gates())
        .output()
        .expect("run cida admit after peak learning");
    assert_eq!(
        out.status.code(),
        Some(0),
        "admit after peak learning: {}",
        output_text(&out)
    );
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("one JSON object");
    assert_eq!(doc["peak_source"], serde_json::json!("measured"));
    assert!(
        doc["peak_kib"].as_u64().is_some_and(|v| v >= 8192),
        "measured peak_kib {} below the 8 MiB floor: {doc}",
        doc["peak_kib"]
    );
}

// ---------------------------------------------------------------------------
// 2. Allocating child stopped by the guard (over_reservation) + requeue once
// ---------------------------------------------------------------------------

#[test]
fn real_scope_allocating_child_stopped_by_guard_and_requeued_once() {
    if !real_scopes_available() {
        return;
    }
    let (root, state) = test_root("alloc-stop");
    let _guard = spawn_guard(
        &root,
        &state,
        &[
            "--no-psi",
            "--stop-over-reservation",
            "--grace-s",
            "1",
            "--stop-samples",
            "2",
            "--confirm-interval-ms",
            "150",
        ],
    );

    // Peak 8 MiB with factor 150 % puts MemoryHigh at 12 MiB; the child
    // allocates 32 MiB, so the guard must stop it long before its 20 s hold.
    let cmd = admit_run_command(
        &state,
        "builder",
        8,
        32,
        &[
            "--stop-over-reservation",
            "--repo",
            "example/alloc",
            "--work-id",
            "alloc-step-1",
            "--stop-factor-percent",
            "150",
        ],
        &helper_invocation("helper_alloc_child"),
    );
    let mut admit = GuardProcess::spawn(
        root.clone(),
        state.clone(),
        helper_env(cmd, Some(32), Some(20)),
    );
    let started = Instant::now();
    let status = admit.wait_timeout(Duration::from_secs(15), "alloc-step-1 admit run");
    let elapsed = started.elapsed();
    assert!(
        matches!(status.code(), Some(143) | Some(137)),
        "alloc-step-1 exit {:?}, expected 143 (SIGTERM) or 137 (SIGKILL)",
        status.code()
    );
    assert!(
        elapsed < Duration::from_secs(20),
        "alloc-step-1 took {elapsed:?}; the guard must stop it well before the 20 s hold"
    );

    wait_until(Duration::from_secs(10), "structured stop record", || {
        !stops(&state).is_empty()
    });
    let records = stops(&state);
    assert_eq!(records.len(), 1, "stops.jsonl: {records:?}");
    let rec = &records[0];
    assert_eq!(rec["work_id"], serde_json::json!("alloc-step-1"));
    assert_eq!(rec["class"], serde_json::json!("builder"));
    assert_eq!(rec["repo"], serde_json::json!("example/alloc"));
    assert_eq!(rec["why"], serde_json::json!("over_reservation"));
    assert!(
        rec["memory_kib"].as_u64().is_some_and(|v| v >= 12 * 1024),
        "memory_kib {} below the 12 MiB stop threshold",
        rec["memory_kib"]
    );
    assert_eq!(rec["requeued"], serde_json::json!(true));
    assert_eq!(rec["restart_blocked"], serde_json::json!(false));

    let status_doc = status_json(&state);
    assert_eq!(status_doc["stops_today"]["count"], serde_json::json!(1));
    let mark = requeue_entry(&status_doc, "alloc-step-1").expect("requeue mark present");
    assert_eq!(mark["status"], serde_json::json!("requeued"));

    // Blind retry refused (exit 3, stop-marked); --from-requeue runs once and
    // clears the mark on a clean exit.
    let blind = admit_run_command(
        &state,
        "builder",
        8,
        32,
        &["--work-id", "alloc-step-1"],
        &["/bin/true".to_string()],
    )
    .output()
    .expect("blind admit run");
    assert_eq!(
        blind.status.code(),
        Some(3),
        "blind retry must be refused with exit 3: {}",
        output_text(&blind)
    );
    assert!(
        output_text(&blind).contains("stop-marked"),
        "blind refusal must name stop-marked: {}",
        output_text(&blind)
    );

    let retry = admit_run_command(
        &state,
        "builder",
        8,
        32,
        &["--work-id", "alloc-step-1", "--from-requeue"],
        &["/bin/true".to_string()],
    )
    .output()
    .expect("--from-requeue admit run");
    assert_eq!(
        retry.status.code(),
        Some(0),
        "--from-requeue retry must succeed: {}",
        output_text(&retry)
    );
    let after = status_json(&state);
    assert!(
        requeue_entry(&after, "alloc-step-1").is_none(),
        "clean --from-requeue exit must clear the mark: {}",
        after["requeue"]
    );
}

#[test]
fn real_scope_allocating_child_not_stopped_for_size_under_default() {
    if !real_scopes_available() {
        return;
    }
    let (root, state) = test_root("alloc-default");
    let _guard = spawn_guard(
        &root,
        &state,
        &[
            "--no-psi",
            "--grace-s",
            "1",
            "--stop-samples",
            "2",
            "--confirm-interval-ms",
            "150",
        ],
    );

    // Default mode (no --stop-over-reservation): an allocating child over its
    // nominal peak (32 MiB vs 8 MiB peak, 150% factor) must NOT be stopped for
    // size and must exit cleanly with no over_reservation event or requeue mark.
    let cmd = admit_run_command(
        &state,
        "builder",
        8,
        32,
        &[
            "--repo",
            "example/alloc-default",
            "--work-id",
            "alloc-default-1",
            "--stop-factor-percent",
            "150",
        ],
        &helper_invocation("helper_alloc_child"),
    );
    let mut admit = GuardProcess::spawn(
        root.clone(),
        state.clone(),
        helper_env(cmd, Some(32), Some(3)),
    );
    let status = admit.wait_timeout(Duration::from_secs(20), "alloc-default-1 admit run");
    assert_eq!(
        status.code(),
        Some(0),
        "alloc-default-1 must not be stopped for size under default: {:?}",
        status.code()
    );
    let records = stops(&state);
    assert!(
        records.iter().all(|r| r["why"] != "over_reservation"),
        "unexpected over_reservation event under default: {records:?}"
    );
    let status_doc = status_json(&state);
    assert!(
        requeue_entry(&status_doc, "alloc-default-1").is_none(),
        "unexpected requeue mark under default: {}",
        status_doc["requeue"]
    );
}

// ---------------------------------------------------------------------------
// 3. Endless-forking child stopped at once at the process ceiling
// ---------------------------------------------------------------------------

#[test]
fn real_scope_endless_fork_child_stopped_at_once_under_tasks_max() {
    if !real_scopes_available() {
        return;
    }
    let (root, state) = test_root("fork-stop");
    // Five-sample memory confirmation with a 5 s confirm interval: a memory
    // stop would take many seconds, so a prompt stop can only come from the
    // immediate pids-ceiling path.
    let _guard = spawn_guard(
        &root,
        &state,
        &[
            "--no-psi",
            "--grace-s",
            "1",
            "--stop-samples",
            "5",
            "--confirm-interval-ms",
            "5000",
        ],
    );

    let run_fork = |extra: &[&str]| -> GuardProcess {
        let mut flags: Vec<&str> = vec!["--repo", "example/fork", "--work-id", "fork-step-1"];
        flags.extend_from_slice(extra);
        let cmd = admit_run_command(
            &state,
            "builder",
            64,
            16,
            &flags,
            &helper_invocation("helper_fork_child"),
        );
        GuardProcess::spawn(root.clone(), state.clone(), helper_env(cmd, None, None))
    };

    // A normal sibling worker in its own scope, started before the fork child:
    // the ceiling stop must leave it untouched (owner policy: the ceiling is a
    // fault stop for the offending scope only). Quiet swap throughout — this
    // pins "process ceiling stays" independently of swap state.
    let sibling_ready = root.join("ready-fork-sibling");
    let mut sibling_cmd = admit_run_command(
        &state,
        "builder",
        32,
        32,
        &["--repo", "example/fork", "--work-id", "fork-sibling-1"],
        &helper_invocation("helper_alloc_child"),
    );
    sibling_cmd.env("CIDA_HELPER_READY_FILE", &sibling_ready);
    let mut sibling = GuardProcess::spawn(
        root.clone(),
        state.clone(),
        helper_env(sibling_cmd, Some(12), Some(20)),
    );
    wait_until(Duration::from_secs(15), "fork sibling ready marker", || {
        sibling_ready.exists()
    });
    let sibling_unit = {
        let doc = status_json(&state);
        let w = worker_by_work_id(&doc, "fork-sibling-1").expect("sibling worker in status");
        w["unit"].as_str().expect("sibling unit").to_string()
    };
    let sibling_pids = scope_pids(&sibling_unit);
    assert!(!sibling_pids.is_empty(), "sibling scope has no pids yet");

    let started = Instant::now();
    let mut first = run_fork(&[]);
    let status = first.wait_timeout(Duration::from_secs(15), "first fork-step-1 run");
    let elapsed = started.elapsed();
    assert!(
        matches!(status.code(), Some(143) | Some(137)),
        "first fork run exit {:?}, expected 143 (SIGTERM) or 137 (SIGKILL)",
        status.code()
    );
    assert!(
        elapsed <= Duration::from_secs(10),
        "first fork run took {elapsed:?}; the pids-ceiling stop must be immediate"
    );

    wait_until(
        Duration::from_secs(10),
        "first pids_ceiling stop record",
        || !stops(&state).is_empty(),
    );
    let records = stops(&state);
    assert_eq!(records.len(), 1, "stops.jsonl: {records:?}");
    let rec = &records[0];
    assert_eq!(rec["work_id"], serde_json::json!("fork-step-1"));
    assert_eq!(rec["why"], serde_json::json!("pids_ceiling"));
    // The guard snapshots pids.max before the TERM (with the reservation's
    // tasks_max as fallback), so the record carries the scope ceiling.
    assert_eq!(
        rec["pids_max"],
        serde_json::json!(16),
        "pids_max must be the scope ceiling (16): {rec:?}"
    );
    assert_eq!(rec["requeued"], serde_json::json!(true));
    assert_eq!(rec["restart_blocked"], serde_json::json!(false));

    // The sibling scope is untouched: same pids, none stopped, still armed.
    for pid in &sibling_pids {
        assert_eq!(
            proc_state(*pid),
            Some('S'),
            "sibling pid {pid} must still be running after the ceiling stop"
        );
    }
    assert!(
        sibling.try_wait().is_none(),
        "sibling admit run must still be running"
    );
    let doc = status_json(&state);
    let sib = worker_by_work_id(&doc, "fork-sibling-1").expect("sibling still in status");
    assert_eq!(sib["paused"], serde_json::json!(false));
    assert!(
        !stops(&state)
            .iter()
            .any(|r| r["work_id"] == serde_json::json!("fork-sibling-1")),
        "no stop event may name the sibling: {:?}",
        stops(&state)
    );
    assert_eq!(
        sibling
            .wait_timeout(Duration::from_secs(30), "fork sibling")
            .code(),
        Some(0)
    );

    // The single requeue is consumed; the fork bomb is stopped again and the
    // work becomes restart-blocked.
    let mut second = run_fork(&["--from-requeue"]);
    let status2 = second.wait_timeout(Duration::from_secs(15), "second fork-step-1 run");
    assert!(
        matches!(status2.code(), Some(143) | Some(137)),
        "second fork run exit {:?}, expected 143 (SIGTERM) or 137 (SIGKILL)",
        status2.code()
    );
    wait_until(Duration::from_secs(10), "second stop record", || {
        stops(&state).len() >= 2
    });
    let records = stops(&state);
    assert_eq!(records.len(), 2, "stops.jsonl: {records:?}");
    let rec2 = &records[1];
    assert_eq!(rec2["work_id"], serde_json::json!("fork-step-1"));
    assert_eq!(rec2["why"], serde_json::json!("pids_ceiling"));
    assert_eq!(rec2["requeued"], serde_json::json!(false));
    assert_eq!(rec2["restart_blocked"], serde_json::json!(true));

    let status_doc = status_json(&state);
    let mark = requeue_entry(&status_doc, "fork-step-1").expect("requeue mark present");
    assert_eq!(mark["status"], serde_json::json!("blocked"));

    // Even --from-requeue is refused now, until the mark is cleared.
    let third = admit_run_command(
        &state,
        "builder",
        64,
        16,
        &["--work-id", "fork-step-1", "--from-requeue"],
        &["/bin/true".to_string()],
    )
    .output()
    .expect("third admit run");
    assert_eq!(
        third.status.code(),
        Some(3),
        "blocked work must be refused with exit 3: {}",
        output_text(&third)
    );
    assert!(
        output_text(&third).contains("stop-marked"),
        "blocked refusal must name stop-marked: {}",
        output_text(&third)
    );

    let mut cmd = cida_command();
    own_seats(&mut cmd, &state);
    let clear = cmd
        .args(["guard", "clear", "fork-step-1", "--state-dir"])
        .arg(&state)
        .output()
        .expect("guard clear");
    assert_eq!(
        clear.status.code(),
        Some(0),
        "guard clear must exit 0: {}",
        output_text(&clear)
    );

    let after_clear = admit_run_command(
        &state,
        "builder",
        64,
        16,
        &["--work-id", "fork-step-1"],
        &["/bin/true".to_string()],
    )
    .output()
    .expect("admit run after clear");
    assert_eq!(
        after_clear.status.code(),
        Some(0),
        "cleared work must be admitted again: {}",
        output_text(&after_clear)
    );
}

// ---------------------------------------------------------------------------
// 4. Guard does nothing on a quiet machine; pauses the youngest only on
//    sustained active swap and resumes when quiet (real scopes, real SIGSTOP)
// ---------------------------------------------------------------------------

/// The state letter of `/proc/<pid>/stat` (`R`, `S`, `T`, …), `None` when the
/// pid is gone or unreadable. The state field follows the parenthesised comm,
/// which may itself contain spaces or parentheses, so parse from the last `)`.
fn proc_state(pid: u64) -> Option<char> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = text.rfind(')')?;
    text.get(close + 2..)?.chars().next()
}

/// Every pid in a unit's cgroup (`cgroup.procs` of its `ControlGroup`).
fn scope_pids(unit: &str) -> Vec<u64> {
    let out = Command::new("systemctl")
        .args(["--user", "show", unit, "-p", "ControlGroup", "--value"])
        .stdin(Stdio::null())
        .output();
    let Ok(out) = out else { return Vec::new() };
    if !out.status.success() {
        return Vec::new();
    }
    let cg = String::from_utf8_lossy(&out.stdout);
    let cg = cg.trim();
    if cg.is_empty() {
        return Vec::new();
    }
    let path = format!("/sys/fs/cgroup{cg}/cgroup.procs");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| line.trim().parse::<u64>().ok())
        .collect()
}

/// Whether a real `systemctl --user kill --signal=SIGSTOP` against a fresh
/// throwaway scope actually stops its process. When it does not (no user
/// manager, kill-whom unsupported, …) the pause proof must SKIP with a named
/// reason rather than pass silently (brief §3 harness note).
fn sigstop_kill_works() -> bool {
    let unit = format!("cida-probe-sigstop-{}.scope", std::process::id());
    let mut run = match Command::new("systemd-run")
        .args([
            "--user",
            "--scope",
            "--quiet",
            "--collect",
            &format!("--unit={unit}"),
            "--property=TasksMax=16",
            "--",
            "/bin/sleep",
            "10",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return false,
    };
    // Ensure the scope is up and the child running before signalling.
    let mut pids: Vec<u64> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        pids = scope_pids(&unit);
        if !pids.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let ok = !pids.is_empty()
        && Command::new("systemctl")
            .args([
                "--user",
                "kill",
                "--signal=SIGSTOP",
                "--kill-whom=all",
                &unit,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
        && wait_until_quiet(Duration::from_secs(5), &pids, 'T');
    // Defensive CONT then kill, so no stopped child is orphaned.
    let _ = Command::new("systemctl")
        .args([
            "--user",
            "kill",
            "--signal=SIGCONT",
            "--kill-whom=all",
            &unit,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = Command::new("systemctl")
        .args([
            "--user",
            "kill",
            "--signal=SIGKILL",
            "--kill-whom=all",
            &unit,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = wait_child_timeout(&mut run, Duration::from_secs(5));
    ok
}

/// Poll (≤ deadline) until every pid reads `want` in `/proc/<pid>/stat`.
fn wait_until_quiet(timeout: Duration, pids: &[u64], want: char) -> bool {
    wait_until_opt(timeout, || {
        pids.iter().all(|pid| proc_state(*pid) == Some(want))
    })
}

fn wait_until_opt<F: FnMut() -> bool>(timeout: Duration, mut cond: F) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if cond() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The fake `/proc` tree the in-process guard engine reads: a pressure file
/// and a `vmstat` the test rewrites per wake (counters seeded, never slept).
/// `meminfo` carries a huge `MemAvailable` so evaluations never stop for
/// memory; `self/cgroup` keeps the engine itself outside every test scope
/// (identity verification); `self` (a directory) gives the engine its uid.
fn write_engine_proc(proc_root: &Path, pswpin: u64, refault_anon: u64, psi_full_avg10: f64) {
    std::fs::create_dir_all(proc_root.join("pressure")).expect("mkdir pressure");
    std::fs::create_dir_all(proc_root.join("self")).expect("mkdir self");
    std::fs::write(
        proc_root.join("meminfo"),
        "MemTotal: 67108864 kB\nMemAvailable: 67108864 kB\n",
    )
    .expect("meminfo");
    // Pressure file is written per reading below; self/cgroup is static.
    std::fs::write(
        proc_root.join("self/cgroup"),
        "0::/user.slice/user-1000.slice/user@1000.service/app.slice\n",
    )
    .expect("self cgroup");
    write_swap_reading(proc_root, pswpin, refault_anon, psi_full_avg10);
}

/// One fake-proc reading: PSI `full` avg10 plus the `pswpin` /
/// `workingset_refault_anon` counters, exactly as the guard's swap legs read.
fn write_swap_reading(proc_root: &Path, pswpin: u64, refault_anon: u64, psi_full_avg10: f64) {
    std::fs::create_dir_all(proc_root.join("pressure")).expect("mkdir pressure");
    std::fs::write(
        proc_root.join("pressure/memory"),
        format!(
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=1\nfull avg10={psi_full_avg10:.2} avg60=0.00 avg300=0.00 total=0\n"
        ),
    )
    .expect("pressure");
    std::fs::write(
        proc_root.join("vmstat"),
        format!("pswpin {pswpin}\nworkingset_refault_anon {refault_anon}\npswpout 0\n"),
    )
    .expect("vmstat");
}

/// Assert none of `units` is still listed as a live user unit.
fn assert_no_test_scopes(units: &[&str]) {
    for unit in units {
        let out = Command::new("systemctl")
            .args([
                "--user",
                "list-units",
                "--type=scope",
                "--all",
                "--no-legend",
                "--plain",
                unit,
            ])
            .stdin(Stdio::null())
            .output()
            .expect("list-units");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            !text
                .lines()
                .any(|line| line.split_whitespace().next() == Some(*unit)),
            "leftover test scope {unit} still listed: {text}"
        );
    }
}

/// The shared clock for the engine and its rolling probe.
struct EngineClock {
    now: Arc<Mutex<Instant>>,
}

impl EngineClock {
    fn advance(&self, secs: u64) {
        *self.now.lock().expect("clock") += Duration::from_secs(secs);
    }
}

/// Build the production guard engine (the same code `cida guard` runs) over
/// the fake proc tree, with a hand-driven clock and REAL `systemctl` units —
/// so pauses/resumes signal real scopes while the swap history is seeded.
/// A fresh `guard --once` is cold by design (`run_once` documents that it
/// pauses nothing), so the pause/resume proof drives the engine's own
/// `run_once` wake repeatedly — the same code path a pressure wake runs —
/// rather than spawning a one-shot binary that can never see a history.
fn guard_engine_real(state: &Path, proc_root: &Path) -> (Engine<'static>, EngineClock) {
    let start = Instant::now();
    let held = Arc::new(Mutex::new(start));
    let probe_held = held.clone();
    let clock_held = held.clone();
    let rolling = RollingProbe::with_clock(
        proc_root.to_path_buf(),
        PathBuf::from("/sys/fs/cgroup"),
        Box::new(move || *probe_held.lock().expect("clock")),
    );
    // Brief §3 numbers, pinned in code (the unit tests use the same shape):
    // gate 1000/s over a 60 s window, PSI full ≥ 1.0 confirms, resume below
    // 100/s with full < 1.0, cooldown large enough not to re-trigger here.
    // Pause tests in this slice run under --stop-over-reservation; Slice 02
    // widens pause candidate eligibility to all armed scopes.
    let settings = Settings {
        stop_over_reservation: true,
        guard_swapin_gate_per_s: 1000.0,
        guard_swapin_window_s: 60,
        guard_resume_swapin_per_s: 100.0,
        guard_pause_cooldown_s: 90,
        grace_s: 1,
        stop_samples: 5,
        ..Settings::default()
    };
    let watcher = Box::new(Watcher {
        settings,
        state_dir: state.to_path_buf(),
        cgroup_root: PathBuf::from("/sys/fs/cgroup"),
        proc_root: proc_root.to_path_buf(),
        // The real boot id: a fake proc tree has none of its own, and
        // `current_boot_id(fake)` falls back to the real /proc file — but on
        // a machine where that fallback is absent it would be empty and the
        // engine would load no reservations. Read /proc directly instead.
        boot_id: std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map(|s| s.trim().to_string())
            .unwrap_or_default(),
        dry_run: false,
        extra_log: None,
        enable_psi: false,
    });
    let units = Box::leak(Box::new(SystemctlUnits::new("systemctl")));
    let watcher_ref: &'static Watcher = Box::leak(watcher);
    // Engine log to a file in the test root, so a failure can show why a
    // pause did not land (verify failure, kill failure, …) instead of a bare
    // "not stopped" panic.
    let log_path = state
        .parent()
        .map(|p| p.join("engine.log"))
        .unwrap_or_else(|| PathBuf::from("engine.log"));
    let log_file = std::fs::File::create(&log_path).expect("engine log file");
    let log_ref: &'static mut std::fs::File = Box::leak(Box::new(log_file));
    let engine = Engine::with_clock(
        watcher_ref,
        units,
        log_ref,
        Box::new(move || *clock_held.lock().expect("clock")),
        rolling,
    );
    (engine, EngineClock { now: held })
}

#[test]
fn real_scope_guard_quiet_swap_does_nothing_and_pauses_youngest_on_active_swap() {
    if !real_scopes_available() {
        return;
    }
    if !sigstop_kill_works() {
        eprintln!(
            "skipping real-scope pause test: real `systemctl --user kill --signal=SIGSTOP` \
             against a user scope is unavailable on this host"
        );
        return;
    }
    let (root, state) = test_root("swap-pause");
    let proc_root = root.join("proc");
    std::fs::create_dir_all(&proc_root).expect("proc root");

    // Two real workers under `cida admit run`: oldest first, youngest second.
    // Both stoppable (class `builder`), small peaks, TasksMax ceilings.
    let ready_old = root.join("ready-swap-old");
    let ready_young = root.join("ready-swap-young");
    let mut cmd_old = admit_run_command(
        &state,
        "builder",
        32,
        32,
        &[
            "--stop-over-reservation",
            "--repo",
            "example/swap",
            "--work-id",
            "swap-old-1",
        ],
        &helper_invocation("helper_alloc_child"),
    );
    cmd_old.env("CIDA_HELPER_READY_FILE", &ready_old);
    let mut old = GuardProcess::spawn(
        root.clone(),
        state.clone(),
        helper_env(cmd_old, Some(12), Some(30)),
    );
    wait_until(
        Duration::from_secs(15),
        "oldest worker ready marker",
        || ready_old.exists(),
    );
    // `armed_at` is epoch seconds: starting both workers inside one second
    // ties them, and the pause tie-break (then smallest id) could pick the
    // older worker. Wait out the second boundary so the youngest is
    // unambiguously the later `armed_at`.
    {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let into_second = 1000 - (now_ms % 1000);
        std::thread::sleep(Duration::from_millis(into_second as u64 + 50));
    }

    let mut cmd_young = admit_run_command(
        &state,
        "builder",
        32,
        32,
        &[
            "--stop-over-reservation",
            "--repo",
            "example/swap",
            "--work-id",
            "swap-young-1",
        ],
        &helper_invocation("helper_alloc_child"),
    );
    cmd_young.env("CIDA_HELPER_READY_FILE", &ready_young);
    let mut young = GuardProcess::spawn(
        root.clone(),
        state.clone(),
        helper_env(cmd_young, Some(12), Some(30)),
    );
    wait_until(
        Duration::from_secs(15),
        "youngest worker ready marker",
        || ready_young.exists(),
    );

    let (old_unit, young_unit, old_pids, young_pids) = {
        let doc = status_json(&state);
        let o = worker_by_work_id(&doc, "swap-old-1").expect("old worker in status");
        let y = worker_by_work_id(&doc, "swap-young-1").expect("young worker in status");
        (
            o["unit"].as_str().expect("old unit").to_string(),
            y["unit"].as_str().expect("young unit").to_string(),
            scope_pids(o["unit"].as_str().expect("old unit")),
            scope_pids(y["unit"].as_str().expect("young unit")),
        )
    };
    assert!(!old_pids.is_empty() && !young_pids.is_empty());
    let units = [old_unit.clone(), young_unit.clone()];

    // --- §2: quiet machine — the guard does nothing. -------------------------
    // Flat `pswpin`, PSI full 0. Two seeded wakes ≥ window apart via the
    // engine history seam (fake clock, no real minutes slept).
    write_engine_proc(&proc_root, 1000, 1000, 0.0);
    let (mut engine, clock) = guard_engine_real(&state, &proc_root);
    let mut waiter = FakeWaiter::new();
    clock.advance(50);
    write_swap_reading(&proc_root, 1000, 1000, 0.0);
    engine.run_once(&mut waiter, true);
    assert!(
        stops(&state)
            .iter()
            .all(|r| r["why"] != "paused_active_swap"),
        "quiet swap must not pause: {:?}",
        stops(&state)
    );
    for pid in old_pids.iter().chain(young_pids.iter()) {
        assert_ne!(
            proc_state(*pid),
            Some('T'),
            "pid {pid} must not be stopped on a quiet machine"
        );
    }
    {
        let doc = status_json(&state);
        for id in ["swap-old-1", "swap-young-1"] {
            let w = worker_by_work_id(&doc, id).expect("worker in status (quiet)");
            assert_eq!(w["paused"], serde_json::json!(false), "{id} quiet-paused");
        }
        assert_eq!(doc["memory"]["swap_active"], serde_json::json!(false));
    }
    assert!(old.try_wait().is_none() && young.try_wait().is_none());

    // --- §3: sustained active swap pauses the youngest only. ----------------
    // Seeded lookback: pswpin rate ≥ gate (1000/s baseline-to-now) with PSI
    // full ≥ 1.0. Real `systemctl kill SIGSTOP` against the real scopes.
    // The fake clock runs ahead of wall time by design; the baseline is the
    // oldest sample 10–60 s old and the rate runs to now, so the pause lands
    // on the third seeded wake, exactly as in the engine's unit tests.
    // `run_once` also evaluates the
    // over-reservation stop on the same wakes — harmless here (workers sit
    // far below their stop thresholds) — but a verify failure there (e.g. a
    // `systemctl show` timeout under load) must not be mistaken for a pause
    // failure, so the wake is retried a bounded number of times with the
    // counters kept climbing (the rate stays above the gate).
    clock.advance(50);
    write_swap_reading(&proc_root, 61_000, 1000, 5.0);
    engine.run_once(&mut waiter, true);
    clock.advance(10);
    write_swap_reading(&proc_root, 73_000, 1000, 5.0);
    engine.run_once(&mut waiter, true);
    if !wait_until_opt(Duration::from_secs(3), || {
        young_pids.iter().all(|pid| proc_state(*pid) == Some('T'))
    }) {
        for extra in 0..3 {
            clock.advance(10);
            let pswpin = 73_000 + 12_000 * (extra as u64 + 1);
            write_swap_reading(&proc_root, pswpin, 1000, 5.0);
            engine.run_once(&mut waiter, true);
            if wait_until_opt(Duration::from_secs(3), || {
                young_pids.iter().all(|pid| proc_state(*pid) == Some('T'))
            }) {
                break;
            }
        }
    }

    if !wait_until_quiet(Duration::from_secs(10), &young_pids, 'T') {
        let log_tail = std::fs::read_to_string(root.join("engine.log"))
            .unwrap_or_else(|_| "(no engine log)".to_string());
        panic!(
            "youngest worker pids {young_pids:?} must be stopped (T), states {:?}; \
             stops.jsonl: {:?}; engine.log:\n{log_tail}",
            young_pids
                .iter()
                .map(|p| proc_state(*p))
                .collect::<Vec<_>>(),
            stops(&state)
        );
    }
    for pid in &old_pids {
        assert_ne!(
            proc_state(*pid),
            Some('T'),
            "oldest pid {pid} must keep running (it gets to finish)"
        );
    }
    let paused: Vec<_> = stops(&state)
        .into_iter()
        .filter(|r| r["why"] == "paused_active_swap")
        .collect();
    assert_eq!(paused.len(), 1, "exactly one pause event: {paused:?}");
    assert_eq!(paused[0]["unit"], serde_json::json!(young_unit));
    assert_eq!(paused[0]["work_id"], serde_json::json!("swap-young-1"));
    {
        let doc = status_json(&state);
        let y = worker_by_work_id(&doc, "swap-young-1").expect("young worker (paused)");
        let o = worker_by_work_id(&doc, "swap-old-1").expect("old worker (paused)");
        assert_eq!(y["paused"], serde_json::json!(true));
        assert_eq!(o["paused"], serde_json::json!(false));
    }

    // --- §3 cont.: quiet again resumes the youngest. ------------------------
    // Keep the counter climbing at the resumed rate (73_050 baseline from the
    // last active reading the pause used, which the retries may have moved):
    // read the last seeded value back from the vmstat we wrote.
    let last_pswpin: u64 = std::fs::read_to_string(proc_root.join("vmstat"))
        .ok()
        .and_then(|t| {
            t.lines().find_map(|l| {
                let mut f = l.split_whitespace();
                if f.next() == Some("pswpin") {
                    f.next()?.parse::<u64>().ok()
                } else {
                    None
                }
            })
        })
        .unwrap_or(73_000);
    clock.advance(50);
    write_swap_reading(&proc_root, last_pswpin + 50, 1000, 0.0);
    engine.run_once(&mut waiter, true);

    assert!(
        wait_until_opt(Duration::from_secs(10), || {
            young_pids.iter().all(|pid| proc_state(*pid) != Some('T'))
        }),
        "youngest worker must run again after quiet swap"
    );
    assert!(
        stops(&state)
            .iter()
            .any(|r| r["why"] == "resumed_swap_quiet"
                && r["unit"] == serde_json::json!(young_unit)),
        "resumed_swap_quiet event for the youngest: {:?}",
        stops(&state)
    );
    {
        let doc = status_json(&state);
        let y = worker_by_work_id(&doc, "swap-young-1").expect("young worker (resumed)");
        assert_eq!(y["paused"], serde_json::json!(false));
    }

    // Teardown: CONT defensively, then let both children finish cleanly.
    cont_scope(&young_unit);
    cont_scope(&old_unit);
    assert_eq!(
        young
            .wait_timeout(Duration::from_secs(30), "youngest worker")
            .code(),
        Some(0)
    );
    assert_eq!(
        old.wait_timeout(Duration::from_secs(30), "oldest worker")
            .code(),
        Some(0)
    );
    assert_no_test_scopes(&[&units[0], &units[1]]);
}

/// `SIGCONT` a test scope defensively (teardown must never orphan a stopped
/// child). Best-effort: a gone unit needs no signal.
fn cont_scope(unit: &str) {
    let _ = Command::new("systemctl")
        .args([
            "--user",
            "kill",
            "--signal=SIGCONT",
            "--kill-whom=all",
            unit,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

// ---------------------------------------------------------------------------
// 5. Blocking admit waits for the running worker to finish (space + quiet swap)
// ---------------------------------------------------------------------------

fn mem_available_kib() -> u64 {
    let text = std::fs::read_to_string("/proc/meminfo").expect("read /proc/meminfo");
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() == Some("MemAvailable:") {
            return fields
                .next()
                .and_then(|v| v.parse::<u64>().ok())
                .expect("MemAvailable value");
        }
    }
    panic!("MemAvailable line missing from /proc/meminfo");
}

/// Credited reclaimable ARC in KiB at the pinned 50 %: `(size - c_min) / 2`.
fn arc_credit_kib() -> u64 {
    let Ok(text) = std::fs::read_to_string("/proc/spl/kstat/zfs/arcstats") else {
        return 0;
    };
    let value = |name: &str| -> Option<u64> {
        text.lines().find_map(|line| {
            let mut fields = line.split_whitespace();
            if fields.next() != Some(name) {
                return None;
            }
            fields.next()?;
            fields.next()?.parse::<u64>().ok().map(|bytes| bytes / 1024)
        })
    };
    let reclaimable = match (value("size"), value("c_min")) {
        (Some(size), Some(c_min)) => size.saturating_sub(c_min),
        _ => 0,
    };
    reclaimable / 2
}

/// The declared peak that sizes the blocking test's space budget (brief §1):
/// the measured budget (`MemAvailable + ARC credit`, no reserve subtracted —
/// owner policy 2026-12-21) minus 64 MiB of headroom, so exactly one worker
/// fits (`budget ≥ peak`) while a second does not (`budget − reservations <
/// peak` while the first reservation is live), and worker 2's `--wait`
/// unblocks only when worker 1 exits/releases. The worker command itself is
/// `/bin/sleep`, touching no memory. Swap gates stay permissive
/// (`loose_gates`), so host swap noise never flakes admission; only space
/// decides. The 64 MiB headroom absorbs ordinary host fluctuation between
/// the attempts' measurements.
fn blocking_peak_mib() -> u64 {
    let room_mib = (mem_available_kib() + arc_credit_kib()) / 1024;
    room_mib.saturating_sub(64).max(1)
}

fn reservations_have_armed(state: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(state.join("reservations.json")) else {
        return false;
    };
    let Ok(doc) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    doc["reservations"].as_array().is_some_and(|items| {
        items
            .iter()
            .any(|r| r["state"] == serde_json::json!("armed"))
    })
}

#[test]
fn real_scope_blocking_admit_waits_for_worker_to_finish() {
    if !real_scopes_available() {
        return;
    }
    // Space + quiet swap (owner policy 2026-12-21): the declared peak is
    // sized against the real budget (see `blocking_peak_mib`) so exactly one
    // worker fits the space budget, with swap gates set permissive
    // (`loose_gates`) exactly as the old test set pressure gates to 100 — host
    // background noise never flakes admission. Admit worker 1, queue worker 2
    // with --wait, prove worker 2 stays queued while worker 1 runs, then prove
    // it unblocks promptly once worker 1 exits/releases. Returns false for a
    // retry when the attempt could not arm (candidate refused before arming)
    // or the sizing no longer described "exactly one worker".
    fn attempt(root: &Path, state: &Path) -> bool {
        for _measure in 0..3 {
            let peak_mib = blocking_peak_mib();
            let cmd = admit_run_command(
                state,
                "check",
                peak_mib,
                16,
                &[],
                &["/bin/sleep".to_string(), "2".to_string()],
            );
            // Detached: a candidate that never arms drops without deleting
            // the shared root the next `_measure` iteration reuses.
            let mut candidate =
                GuardProcess::spawn_detached(root.to_path_buf(), state.to_path_buf(), cmd);
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut armed = false;
            while Instant::now() < deadline {
                if candidate.try_wait().is_some() {
                    break;
                }
                if reservations_have_armed(state) {
                    armed = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            if !armed {
                continue;
            }

            let mut worker1 = candidate;
            worker1.claim_root();
            let worker2_cmd = admit_run_command(
                state,
                "check",
                peak_mib,
                16,
                &["--wait", "--wait-timeout-s", "15", "--wait-retry-ms", "200"],
                &["/bin/true".to_string()],
            );
            let mut worker2 =
                GuardProcess::spawn(root.to_path_buf(), state.to_path_buf(), worker2_cmd);

            std::thread::sleep(Duration::from_millis(700));
            if worker2.try_wait().is_some() {
                // Worker 2 ran during worker 1: the sized budget admitted two
                // workers. That is a test-setup failure, not a pass. Retry.
                let _ = worker1.wait_timeout(Duration::from_secs(30), "worker 1");
                return false;
            }

            let status1 = worker1.wait_timeout(Duration::from_secs(30), "worker 1");
            assert_eq!(status1.code(), Some(0));
            let w1_done = Instant::now();
            // Worker 2 must now unblock promptly (its poll is 200 ms): once
            // worker 1's reservation clears, the space budget fits it again.
            // A refusal after its --wait timeout is the retry signal.
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                if let Some(status2) = worker2.try_wait() {
                    if status2.code() == Some(0) {
                        return w1_done.elapsed() <= Duration::from_secs(15);
                    }
                    return false;
                }
                if Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        // Every `_measure` candidate stayed detached (never armed), so none
        // claimed `root`: remove it here instead of leaking the temp dir.
        let _ = std::fs::remove_dir_all(root);
        false
    }

    for _round in 0..3 {
        let (root, state) = test_root("blocking");
        if attempt(&root, &state) {
            return;
        }
        // Let it settle, then retry against a fresh state directory (the
        // previous root is removed by its GuardProcesses' drops).
        std::thread::sleep(Duration::from_secs(2));
    }
    panic!("blocking admit test did not pass within three attempts");
}
