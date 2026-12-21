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

use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const HELPER_ENV: &str = "CIDA_REAL_SCOPE_HELPER";

/// `CIDA_ADMIT_*` variables that must not leak from the invoking environment
/// into the `cida` processes spawned here: every setting that matters is
/// passed explicitly instead.
const ADMIT_ENV_TO_CLEAR: &[&str] = &[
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
    eprintln!(
        "skipping real-scope test: systemd user scopes with memory+pids delegation unavailable"
    );
    false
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
    cmd
}

/// Threshold flags that keep unrelated host load from refusing admission,
/// while everything exercised stays real (scope, cgroup files, guard).
fn loose_gates(reserve_mib: u64) -> Vec<String> {
    vec![
        "--reserve-mib".to_string(),
        reserve_mib.to_string(),
        "--pressure-avg60-gate".to_string(),
        "100".to_string(),
        "--pressure-avg10-gate".to_string(),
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
    reserve_mib: u64,
    extra: &[&str],
    command: &[String],
) -> Command {
    let mut cmd = cida_command();
    cmd.args(["admit", "run", "--class", class, "--peak-mib"])
        .arg(peak_mib.to_string())
        .args(["--tasks-max"])
        .arg(tasks_max.to_string())
        .args(loose_gates(reserve_mib))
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
    cmd.arg("guard").arg("--state-dir").arg(state).args(extra);
    let guard = GuardProcess::spawn(root.to_path_buf(), state.to_path_buf(), cmd);
    std::thread::sleep(Duration::from_millis(500));
    guard
}

fn status_json(state: &Path) -> serde_json::Value {
    let out = cida_command()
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
        0,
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
        0,
        &[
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
        0,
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
        0,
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
            0,
            &flags,
            &helper_invocation("helper_fork_child"),
        );
        GuardProcess::spawn(root.clone(), state.clone(), helper_env(cmd, None, None))
    };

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
        0,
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

    let clear = cida_command()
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
        0,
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
// 4. Blocking admit waits for the running worker to finish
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

/// Reserve so the budget fits exactly one 256 MiB worker (320 MiB of room),
/// letting 64 MiB of headroom absorb ordinary host fluctuation.
fn reserve_for_one_worker() -> u64 {
    let room_mib = (mem_available_kib() + arc_credit_kib()) / 1024;
    room_mib.saturating_sub(320)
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
    // One attempt: measure the reserve, admit worker 1, queue worker 2 with
    // --wait, prove worker 2 stays queued while worker 1 runs, then prove it
    // unblocks promptly once worker 1 has finished. Returns false when the
    // host memory moved so much during the attempt that the fixed reserve
    // no longer describes "exactly one worker" (worker 2 then times out in
    // its wait or worker 1 never arms); the caller retries with a fresh
    // measurement instead of failing on another load's memory swing.
    fn attempt(root: &Path, state: &Path) -> bool {
        for _measure in 0..3 {
            let reserve = reserve_for_one_worker();
            let cmd = admit_run_command(
                state,
                "check",
                256,
                16,
                reserve,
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
                256,
                16,
                reserve,
                &["--wait", "--wait-timeout-s", "15", "--wait-retry-ms", "200"],
                &["/bin/true".to_string()],
            );
            let mut worker2 =
                GuardProcess::spawn(root.to_path_buf(), state.to_path_buf(), worker2_cmd);

            std::thread::sleep(Duration::from_millis(700));
            if worker2.try_wait().is_some() {
                // Worker 2 ran during worker 1 (host memory rose): the
                // reserve no longer admits exactly one worker. Retry.
                let _ = worker1.wait_timeout(Duration::from_secs(30), "worker 1");
                return false;
            }

            let status1 = worker1.wait_timeout(Duration::from_secs(30), "worker 1");
            assert_eq!(status1.code(), Some(0));
            let w1_done = Instant::now();
            // Worker 2 must now unblock promptly (its poll is 200 ms). Poll
            // for a bounded window instead of sleeping a fixed span: a
            // loaded host still unblocks within seconds once worker 1's
            // reservation is gone, while a stale reserve (host memory fell
            // between measuring and admitting) leaves worker 2 waiting
            // until its own --wait timeout refuses it (exit 3) — that
            // refusal is the retry signal, not a silent hang.
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                if let Some(status2) = worker2.try_wait() {
                    if status2.code() == Some(0) {
                        return w1_done.elapsed() <= Duration::from_secs(15);
                    }
                    // Refused after its --wait timeout: host memory fell
                    // under the stale reserve. Retry with a fresh measure.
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
        // Host memory moved under the fixed reserve: let it settle, then
        // re-measure against a fresh state directory (the previous root is
        // removed by its GuardProcesses' drops).
        std::thread::sleep(Duration::from_secs(2));
    }
    panic!("blocking admit test did not pass within three attempts (host memory kept moving)");
}
