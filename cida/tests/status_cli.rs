//! CLI test: `cida status` (and `cida guard status`) against fake proc/cgroup/state fixtures.

#[path = "../../testsupport/folders.rs"]
mod testsupport;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

/// 2026-12-21T07:00:00Z, pinned so "today" is deterministic.
const NOW: &str = "1797836400";

/// `cida` with a memory gate of the test's own below `own`: never the machine's shared directory or state.
fn cida(own: &Path) -> std::process::Command {
    let shared = own.join("shared");
    std::fs::create_dir_all(&shared).expect("mkdir shared");
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_cida"));
    command
        .env("CIDA_ADMIT_SHARED_DIR", shared)
        .env_remove("CIDA_ADMIT_SHARED_DIR_FILE")
        .env("CIDA_ADMIT_STATE", own.join("state"))
        .env_remove("CIDA_ADMIT_HELD");
    command
}

struct Fixture {
    root: PathBuf,
    proc: PathBuf,
    cgroup: PathBuf,
    state: PathBuf,
}

impl Fixture {
    fn new() -> Fixture {
        let n = NEXT.fetch_add(1, AtomicOrdering::SeqCst);
        let root = std::env::temp_dir().join(format!("cida-status-cli-{}-{n}", std::process::id()));
        testsupport::gone_with_the_test(&root);
        let _ = std::fs::remove_dir_all(&root);
        let proc = root.join("proc");
        let cgroup = root.join("cgroup");
        let state = root.join("state");
        let armed_dir = cgroup
            .join("user.slice/u")
            .join("cida-admit-abc123worker.scope");
        std::fs::create_dir_all(proc.join("pressure")).expect("mkdir");
        std::fs::create_dir_all(proc.join("spl/kstat/zfs")).expect("mkdir");
        std::fs::create_dir_all(proc.join("sys/kernel/random")).expect("mkdir");
        std::fs::create_dir_all(&armed_dir).expect("mkdir");
        std::fs::create_dir_all(&state).expect("mkdir");
        std::fs::write(
            proc.join("meminfo"),
            "MemTotal: 67108864 kB\nMemAvailable: 56623104 kB\n",
        )
        .expect("w");
        std::fs::write(
            proc.join("pressure/memory"),
            "some avg10=0.00 avg60=0.08 avg300=0.00 total=1\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        )
        .expect("w");
        std::fs::write(
            proc.join("spl/kstat/zfs/arcstats"),
            "24 1 0x01 148 40256 1741276184 152451429050837\nname                            type data\nhits                            4    24580676692\nsize                            4    4294967296\nc_min                           4    1073741824\nc_max                           4    999999999999\n",
        )
        .expect("w");
        std::fs::write(proc.join("sys/kernel/random/boot_id"), "test-boot\n").expect("w");
        // Armed worker cgroup: 2 GiB current, anon 1.5 GiB + shmem 256 MiB + swap 512 MiB
        // committed, 2.5 GiB peak, 42 pids with no numeric pids.max (fallback: tasks_max).
        std::fs::write(armed_dir.join("memory.current"), "2147483648\n").expect("w");
        std::fs::write(
            armed_dir.join("memory.stat"),
            "anon 1610612736\nfile 1048576\nshmem 268435456\n",
        )
        .expect("w");
        std::fs::write(armed_dir.join("memory.swap.current"), "536870912\n").expect("w");
        std::fs::write(armed_dir.join("memory.peak"), "2684354560\n").expect("w");
        std::fs::write(armed_dir.join("pids.current"), "42\n").expect("w");
        std::fs::write(armed_dir.join("pids.max"), "max\n").expect("w");
        // Reservations: one armed (step-1), one fresh pending.
        std::fs::write(
            state.join("reservations.json"),
            "{\"version\":2,\"boot_id\":\"test-boot\",\"reservations\":[\
             {\"id\":\"abc123worker\",\"class\":\"builder\",\"peak_kib\":3145728,\"stop_kib\":4718592,\"owner_uid\":1000,\"boot_id\":\"test-boot\",\"unit\":\"cida-admit-abc123worker.scope\",\"granted_at\":1797835800,\"state\":\"armed\",\"invocation_id\":\"inv-1\",\"cgroup\":\"/user.slice/u/cida-admit-abc123worker.scope\",\"cgroup_inode\":42,\"armed_at\":1797835900,\"repo\":\"example/repo\",\"work_id\":\"step-1\",\"tasks_max\":2500},\
             {\"id\":\"pend1\",\"class\":\"reviewer\",\"peak_kib\":2097152,\"stop_kib\":0,\"owner_uid\":1000,\"boot_id\":\"test-boot\",\"unit\":\"cida-admit-pend1.scope\",\"granted_at\":1797836390,\"state\":\"pending\",\"invocation_id\":null,\"cgroup\":null,\"cgroup_inode\":null,\"armed_at\":null,\"repo\":null,\"work_id\":null,\"tasks_max\":0}\
             ],\"last_admitted_at\":1797836390}\n",
        )
        .expect("w");
        // One stop yesterday UTC, one today UTC: only today's may appear.
        std::fs::write(
            state.join("stops.jsonl"),
            concat!(
                "{\"ts\":\"2026-12-20T07:00:00Z\",\"id\":\"old1\",\"unit\":\"cida-admit-old1.scope\",\"class\":\"builder\",\"repo\":\"example/repo\",\"work_id\":\"step-old\",\"why\":\"pids_ceiling\",\"detail\":\"pids\",\"memory_kib\":4194304,\"memory_current_kib\":null,\"memory_peak_kib\":null,\"reserved_kib\":3145728,\"pids_current\":null,\"pids_max\":0,\"requeued\":true,\"restart_blocked\":false}\n",
                "{\"ts\":\"2026-12-21T06:59:00Z\",\"id\":\"today1\",\"unit\":\"cida-admit-today1.scope\",\"class\":\"builder\",\"repo\":\"example/repo\",\"work_id\":\"step-1\",\"why\":\"pressure_youngest\",\"detail\":\"pressure\",\"memory_kib\":2359296,\"memory_current_kib\":2097152,\"memory_peak_kib\":2621440,\"reserved_kib\":3145728,\"pids_current\":42,\"pids_max\":2500,\"requeued\":true,\"restart_blocked\":false}\n",
            ),
        )
        .expect("w");
        std::fs::write(
            state.join("requeue.json"),
            "{\"version\":1,\"entries\":[\
             {\"work_id\":\"step-1\",\"class\":\"builder\",\"repo\":\"example/repo\",\"status\":\"requeued\",\"stop_count\":1,\"last_why\":\"pressure_youngest\",\"last_detail\":\"pressure\",\"last_stopped_at\":\"2026-12-21T06:59:00Z\",\"last_memory_kib\":2359296,\"last_pids_current\":42},\
             {\"work_id\":\"step-2\",\"class\":\"builder\",\"repo\":\"example/repo\",\"status\":\"blocked\",\"stop_count\":2,\"last_why\":\"pids_ceiling\",\"last_detail\":\"pids\",\"last_stopped_at\":\"2026-12-21T06:58:00Z\",\"last_memory_kib\":4194304,\"last_pids_current\":2501}\
             ]}\n",
        )
        .expect("w");
        Fixture {
            root,
            proc,
            cgroup,
            state,
        }
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        cida(&self.root)
            .args(args)
            .arg("--proc-root")
            .arg(&self.proc)
            .arg("--cgroup-root")
            .arg(&self.cgroup)
            .arg("--state-dir")
            .arg(&self.state)
            .arg("--now-epoch")
            .arg(NOW)
            .output()
            .expect("run cida")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn worker<'a>(doc: &'a serde_json::Value, id: &str) -> &'a serde_json::Value {
    doc["workers"]
        .as_array()
        .expect("workers array")
        .iter()
        .find(|w| w["id"] == serde_json::json!(id))
        .unwrap_or_else(|| panic!("worker {id} present"))
}

#[test]
fn status_json_reports_memory_workers_stops_today_and_requeue() {
    let fx = Fixture::new();
    let out = fx.run(&["status", "--json"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("stdout is one JSON object");
    assert_eq!(doc["timestamp"], serde_json::json!("2026-12-21T07:00:00Z"));
    let memory = &doc["memory"];
    assert_eq!(memory["mem_available_kib"], serde_json::json!(56623104));
    assert_eq!(memory["arc_available"], serde_json::json!(true));
    assert_eq!(memory["arc_reclaimable_kib"], serde_json::json!(3145728));
    assert_eq!(memory["arc_credit_kib"], serde_json::json!(1572864));
    assert_eq!(memory["reserve_kib"], serde_json::json!(0));
    // armed: peak 3145728 - (anon+shmem 1835008) = 1310720; pending fresh: full 2097152.
    assert_eq!(memory["reserved_kib"], serde_json::json!(3407872));
    assert_eq!(memory["budget_kib"], serde_json::json!(54788096));
    assert_eq!(memory["guard_floor_kib"], serde_json::json!(10485760));
    assert_eq!(memory["psi_full_avg10"], serde_json::json!(0.0));
    assert_eq!(memory["psi_full_avg60"], serde_json::json!(0.0));
    // First run against this state dir: no previous swap-cache reading, so the
    // rates are null and swap is not active. The run still writes the cache
    // for the next invocation.
    assert_eq!(memory["swapin_per_s"], serde_json::Value::Null);
    assert_eq!(memory["refault_anon_per_s"], serde_json::Value::Null);
    assert_eq!(memory["swap_active"], serde_json::json!(false));
    assert_eq!(memory["swapin_gate_per_s"], serde_json::json!(2560.0));
    assert_eq!(
        memory["guard_swapin_gate_per_s"],
        serde_json::json!(12800.0)
    );
    assert_eq!(memory["unreadable"], serde_json::Value::Null);

    let armed = worker(&doc, "abc123worker");
    assert_eq!(armed["class"], serde_json::json!("builder"));
    assert_eq!(armed["repo"], serde_json::json!("example/repo"));
    assert_eq!(armed["work_id"], serde_json::json!("step-1"));
    assert_eq!(armed["state"], serde_json::json!("armed"));
    assert_eq!(armed["stoppable"], serde_json::json!(true));
    assert_eq!(armed["reserved_kib"], serde_json::json!(3145728));
    assert_eq!(armed["stop_kib"], serde_json::json!(4718592));
    assert_eq!(armed["memory_current_kib"], serde_json::json!(2097152));
    assert_eq!(armed["memory_committed_kib"], serde_json::json!(2359296));
    assert_eq!(armed["memory_peak_kib"], serde_json::json!(2621440));
    assert_eq!(armed["pids_current"], serde_json::json!(42));
    // pids.max is "max" on disk, so the reservation's own tasks_max is the ceiling.
    assert_eq!(armed["pids_max"], serde_json::json!(2500));
    assert_eq!(armed["granted_at"], serde_json::json!(1797835800));
    assert_eq!(armed["armed_at"], serde_json::json!(1797835900));
    assert_eq!(armed["paused"], serde_json::json!(false));
    assert_eq!(armed["paused_at"], serde_json::Value::Null);

    let pending = worker(&doc, "pend1");
    assert_eq!(pending["state"], serde_json::json!("pending"));
    assert_eq!(pending["paused"], serde_json::json!(false));
    assert_eq!(pending["paused_at"], serde_json::Value::Null);
    assert_eq!(pending["stoppable"], serde_json::json!(false));
    assert_eq!(pending["memory_current_kib"], serde_json::Value::Null);

    // Only today's stop (2026-12-21 UTC) counts; yesterday's is filtered out.
    assert_eq!(doc["stops_today"]["count"], serde_json::json!(1));
    let events = doc["stops_today"]["events"].as_array().expect("events");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["work_id"], serde_json::json!("step-1"));
    assert_eq!(events[0]["why"], serde_json::json!("pressure_youngest"));

    let requeue = doc["requeue"].as_array().expect("requeue array");
    assert_eq!(requeue.len(), 2);
    let statuses: Vec<&str> = requeue
        .iter()
        .map(|e| e["status"].as_str().expect("status"))
        .collect();
    assert!(statuses.contains(&"requeued"), "{statuses:?}");
    assert!(statuses.contains(&"blocked"), "{statuses:?}");
}

#[test]
fn status_text_reports_the_same_facts_for_humans_and_the_bar() {
    let fx = Fixture::new();
    let out = fx.run(&["status"]);
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        text.contains("memory: free 54.0 GiB"),
        "memory line:\n{text}"
    );
    assert!(text.contains("reserved 3.2 GiB"), "reserved:\n{text}");
    assert!(text.contains("budget 52.2 GiB"), "budget:\n{text}");
    // What was not measured is left out.
    assert!(!text.contains("not available"), "{text}");
    assert!(!text.contains("swapin"), "{text}");
    assert!(text.contains("pressure-full avg10 0.00 %"), "full:\n{text}");
    assert!(text.contains("workers: 2"), "workers:\n{text}");
    assert!(text.contains("step-1"), "armed worker:\n{text}");
    assert!(text.contains("example/repo"), "repo:\n{text}");
    assert!(text.contains("armed"), "state:\n{text}");
    assert!(text.contains("pids 42/2500"), "pids:\n{text}");
    assert!(text.contains("stops today: 1"), "stops:\n{text}");
    assert!(text.contains("pressure_youngest"), "stop reason:\n{text}");
    assert!(
        !text.contains("step-old"),
        "yesterday's stop must not appear:\n{text}"
    );
    assert!(
        text.contains("requeued: 1, blocked: 1"),
        "requeue counts:\n{text}"
    );
    assert!(text.contains("step-2"), "blocked work:\n{text}");
    assert!(text.contains("blocked"), "blocked status:\n{text}");
    assert!(text.contains("stops=2"), "stop count:\n{text}");
}

#[test]
fn guard_status_is_identical_to_status() {
    let fx = Fixture::new();
    let plain = fx.run(&["status", "--json"]);
    let guard = fx.run(&["guard", "status", "--json"]);
    assert_eq!(plain.status.code(), Some(0));
    assert_eq!(
        guard.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&guard.stderr)
    );
    assert_eq!(plain.stdout, guard.stdout);
}

#[test]
fn status_unreadable_memory_exits_1_but_still_prints_the_report() {
    let fx = Fixture::new();
    std::fs::remove_file(fx.proc.join("meminfo")).expect("rm meminfo");
    let out = fx.run(&["status", "--json"]);
    assert_eq!(out.status.code(), Some(1));
    let doc: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("still one JSON object");
    let unreadable = doc["memory"]["unreadable"]
        .as_str()
        .expect("unreadable reason is a string");
    assert!(unreadable.contains("MemAvailable"), "{unreadable}");
    assert_eq!(doc["memory"]["mem_available_kib"], serde_json::Value::Null);
    assert_eq!(doc["memory"]["budget_kib"], serde_json::Value::Null);
    // Workers and today's stops are still populated from the state directory.
    assert_eq!(doc["workers"].as_array().expect("workers").len(), 2);
    assert_eq!(doc["stops_today"]["count"], serde_json::json!(1));

    let out = fx.run(&["status"]);
    assert_eq!(out.status.code(), Some(1));
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(text.contains("memory: unreadable ("), "text:\n{text}");
    assert!(text.contains("workers: 2"), "text:\n{text}");
}

#[test]
fn status_seeded_swap_cache_reports_rates_and_paused_worker() {
    let fx = Fixture::new();
    // Previous reading 10 s before the pinned now: pswpin 1000, anon 200.
    // Current counters below advance them by 2000 / 500 over 10 s.
    std::fs::write(
        fx.state.join("status-swap-cache.json"),
        "{\"recorded_at_epoch_s\":1797836390,\"pswpin\":1000,\"workingset_refault_anon\":200}\n",
    )
    .expect("write swap cache");
    std::fs::write(
        fx.proc.join("vmstat"),
        "workingset_refault_anon 700\npswpin 3000\n",
    )
    .expect("write vmstat");
    // The armed worker was paused for sustained active swap, unresumed.
    let stops = fx.state.join("stops.jsonl");
    let mut content = std::fs::read_to_string(&stops).expect("read stops");
    content.push_str(
        "{\"ts\":\"2026-12-21T06:50:00Z\",\"id\":\"abc123worker\",\"unit\":\"cida-admit-abc123worker.scope\",\"class\":\"builder\",\"repo\":\"example/repo\",\"work_id\":\"step-1\",\"why\":\"paused_active_swap\",\"detail\":\"sustained active swap\",\"memory_kib\":2359296,\"memory_current_kib\":null,\"memory_peak_kib\":null,\"reserved_kib\":3145728,\"pids_current\":null,\"pids_max\":0,\"requeued\":false,\"restart_blocked\":false}\n",
    );
    std::fs::write(&stops, content).expect("write stops");

    let out = fx.run(&["status", "--json"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("stdout is one JSON object");
    assert_eq!(doc["memory"]["swapin_per_s"], serde_json::json!(200.0));
    assert_eq!(doc["memory"]["refault_anon_per_s"], serde_json::json!(50.0));
    assert_eq!(doc["memory"]["swap_active"], serde_json::json!(false));
    let armed = worker(&doc, "abc123worker");
    assert_eq!(armed["state"], serde_json::json!("armed"));
    assert_eq!(armed["paused"], serde_json::json!(true));
    assert_eq!(
        armed["paused_at"],
        serde_json::json!("2026-12-21T06:50:00Z")
    );
    // The cache now holds this reading for the next invocation.
    let cache: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(fx.state.join("status-swap-cache.json")).expect("read cache"),
    )
    .expect("cache is JSON");
    assert_eq!(cache["recorded_at_epoch_s"], serde_json::json!(1797836400));
    assert_eq!(cache["pswpin"], serde_json::json!(3000));

    // Second invocation 10 s later, counters advanced again: the cache the
    // first invocation wrote (recorded at the pinned now) yields the rates.
    std::fs::write(
        fx.proc.join("vmstat"),
        "workingset_refault_anon 1200\npswpin 5000\n",
    )
    .expect("rewrite vmstat");
    let out = cida(&fx.root)
        .args(["status"])
        .arg("--proc-root")
        .arg(&fx.proc)
        .arg("--cgroup-root")
        .arg(&fx.cgroup)
        .arg("--state-dir")
        .arg(&fx.state)
        .arg("--now-epoch")
        .arg("1797836410")
        .output()
        .expect("run cida");
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    // pswpin 3000 -> 5000 over 10 s = 200/s; anon 700 -> 1200 = 50/s.
    assert!(text.contains("swapin 200/s"), "swapin rate:\n{text}");
    assert!(text.contains("refaults-anon 50/s"), "anon rate:\n{text}");
    assert!(
        text.contains("paused since 2026-12-21T06:50:00Z"),
        "paused worker:\n{text}"
    );
}

#[test]
fn status_usage_error_exits_2() {
    let fx = Fixture::new();
    let out = fx.run(&["status", "--bogus-flag"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(Path::new(&fx.state).exists());
}

#[test]
fn textfile_carries_the_gauges_and_keeps_the_old_file_when_the_ledger_is_gone() {
    let root = std::env::temp_dir().join(format!("cida-status-textfile-{}", std::process::id()));
    testsupport::gone_with_the_test(&root);
    let _ = std::fs::remove_dir_all(&root);
    let ledger = root.join("ledger");
    std::fs::create_dir_all(&ledger).expect("mkdir");
    let file = root.join("cida.prom");
    let run = |args: &[&str]| cida(&root).args(args).output().expect("run cida");
    let status = |now: &str| {
        let out = run(&[
            "status",
            "--ledger-dir",
            ledger.to_str().expect("utf-8"),
            "--state-dir",
            root.join("state").to_str().expect("utf-8"),
            "--now-epoch",
            now,
            "--textfile",
            file.to_str().expect("utf-8"),
        ]);
        (out.status.code(), std::fs::read_to_string(&file).ok())
    };

    // No ledger yet: nothing is claimed.
    assert_eq!(status(NOW), (Some(1), None));

    let added = run(&[
        "ledger",
        "add-order",
        "--repo",
        "git.example.org/o/r",
        "--requested-by",
        "ada@git.example.org",
        "--title",
        "work",
        "--state-dir",
        ledger.to_str().expect("utf-8"),
    ]);
    assert!(added.status.success(), "{added:?}");
    let (code, text) = status(NOW);
    let text = text.expect("written");
    assert_eq!(code, Some(0), "{text}");
    assert!(
        text.contains(&format!("\ncida_status_timestamp_seconds {NOW}\n")),
        "{text}"
    );
    let since: i64 = text
        .lines()
        .find_map(|l| l.strip_prefix("cida_work_waiting_since_timestamp_seconds "))
        .expect("gauge")
        .parse()
        .expect("number");
    assert!(since > 0, "an order nobody planned waits: {text}");

    // What the dispatcher wrote is read where it was written; none of it yet, so no pass gauge.
    assert!(!text.contains("cida_pass_owed_since"), "{text}");
    assert!(
        text.contains("\ncida_landing_owed_since_timestamp_seconds 0\n"),
        "{text}"
    );
    let state = root.join("state");
    std::fs::create_dir_all(&state).expect("state");
    std::fs::write(
        state.join("holds.json"),
        r#"{"updated_at":1234,"holds":[]}"#,
    )
    .expect("holds");
    let line = r#"{"ts":"t","epoch":1500,"event":"engine_fault","code":"growing_failure_reason_class","item":"x","kind":"check","repo":"git.example.org/o/r","unstarted_secs":0,"free_bytes":0,"reservations_bytes":0,"allowance_bytes":0,"detail":"d","reason_class":"check:red"}"#;
    std::fs::write(state.join("events.jsonl"), format!("{line}\n{{\"ts\":")).expect("events");
    let (code, text) = status(NOW);
    let text = text.expect("written");
    assert_eq!(code, Some(0), "{text}");
    for series in [
        "cida_pass_owed_since_timestamp_seconds 1234",
        "cida_failure_repeating_since_timestamp_seconds{class=\"check:red\"} 1500",
    ] {
        assert!(text.contains(&format!("\n{series}\n")), "{series}: {text}");
    }

    // One that is there and cannot be read leaves the old file.
    std::fs::write(state.join("holds.json"), "{").expect("holds");
    assert_eq!(status("1797836500"), (Some(1), Some(text.clone())));
    std::fs::remove_file(state.join("holds.json")).expect("holds");
    std::fs::remove_file(state.join("events.jsonl")).expect("events");
    std::fs::create_dir(state.join("events.jsonl")).expect("events");
    assert_eq!(status("1797836500"), (Some(1), Some(text.clone())));

    std::fs::remove_dir_all(&ledger).expect("remove");
    assert_eq!(status("1797836500"), (Some(1), Some(text)));
}

/// What the dispatcher last wrote about a ready order says nothing once a person holds it.
#[test]
fn a_held_order_is_told_as_held_and_not_as_waiting_for_a_planner() {
    let fx = Fixture::new();
    let ledger_dir = fx.root.join("ledger");
    let ledger = cida::ledger::Ledger::open(&ledger_dir);
    let order = ledger.add_order("o/r", "work", None, 100).expect("order");
    let mut holds = cida::dispatch::holds::HoldStore::new(&fx.state);
    holds
        .record_hold(cida::dispatch::holds::HoldEntry {
            item: order.id.clone(),
            kind: "order".to_string(),
            repo: "o/r".to_string(),
            reason: "no_executor".to_string(),
            since: 100,
            recorded_at: 100,
            free_bytes: 0,
            reservations_bytes: 0,
            requested_bytes: 0,
            waiting_on: "a person: no planner is configured (executors.order)".to_string(),
            owner: None,
            psi_full_pct: 0.0,
            swapout_mib_per_s: None,
            swapin_mib_per_s: None,
            next_wakeup_epoch: 0,
        })
        .expect("record");
    holds
        .sync_active(&std::iter::once(order.id.clone()).collect(), 100)
        .expect("sync");
    let oldest = || {
        let report = cida::admit::status::collect_status_with_ledger(
            &cida::admit::Settings::default(),
            &fx.state,
            Some(&ledger_dir),
            &fx.proc,
            &fx.cgroup,
            200,
        );
        report.engine.oldest_hold.expect("a hold")
    };
    assert_eq!(oldest().reason, "no_executor");
    ledger
        .hold(&order.id, "not yet", None, None, 150)
        .expect("hold");
    let held = oldest();
    assert_eq!((held.reason.as_str(), held.since), ("not yet", 150));
    assert!(!held.waiting_on.contains("planner"), "{}", held.waiting_on);
}

/// An order with open work waits for that work: the oldest hold names what really waits.
#[test]
fn an_order_with_open_work_is_not_the_oldest_hold() {
    let fx = Fixture::new();
    let ledger_dir = fx.root.join("ledger");
    let ledger = cida::ledger::Ledger::open(&ledger_dir);
    let order = ledger.add_order("o/r", "work", None, 100).expect("order");
    let slice = ledger
        .add_slice(
            "o/r",
            "part",
            Some(&order.id),
            None,
            &[],
            None,
            None,
            cida::ledger::model::SliceClass {
                zone: cida::ledger::model::Zone::Public,
                work_kind: cida::ledger::model::WorkKind::AgenticCoding,
            },
            110,
        )
        .expect("slice");
    let mut holds = cida::dispatch::holds::HoldStore::new(&fx.state);
    for (id, kind, reason, since) in [
        (&order.id, "order", "no_executor", 100),
        (&slice.id, "slice", "waits for a worker", 150),
    ] {
        holds
            .record_hold(cida::dispatch::holds::HoldEntry {
                item: id.clone(),
                kind: kind.to_string(),
                repo: "o/r".to_string(),
                reason: reason.to_string(),
                since,
                recorded_at: since,
                free_bytes: 0,
                reservations_bytes: 0,
                requested_bytes: 0,
                waiting_on: "a worker".to_string(),
                owner: None,
                psi_full_pct: 0.0,
                swapout_mib_per_s: None,
                swapin_mib_per_s: None,
                next_wakeup_epoch: 0,
            })
            .expect("record");
    }
    holds
        .sync_active(&[order.id.clone(), slice.id.clone()].into(), 150)
        .expect("sync");
    let report = cida::admit::status::collect_status_with_ledger(
        &cida::admit::Settings::default(),
        &fx.state,
        Some(&ledger_dir),
        &fx.proc,
        &fx.cgroup,
        200,
    );
    let oldest = report.engine.oldest_hold.clone().expect("a hold");
    assert_eq!(oldest.item, slice.id);
    assert_eq!(
        report.engine.unfinished_by_reason.get("waiting:slices"),
        Some(&1)
    );
    let text = report.format_text();
    assert!(
        text.contains(&format!("oldest hold: slice {}", slice.id)),
        "{text}"
    );
}
