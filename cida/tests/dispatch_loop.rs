//! End-to-end integration tests for `cida run` (dispatcher loop) and the enhanced `cida status`
//! one-screen report, using stand-in shell script executors and file-fed fake `/proc` & cgroup
//! sensors.

#[path = "../../testsupport/folders.rs"]
mod testsupport;

#[path = "../src/test_exe.rs"]
mod test_exe;

use cida::admit::probe::{parse_proc_stat, CpuUtilization, SensorSampler, SensorSamplerConfig};
use cida::admit::seats;
use cida::admit::{decide_dispatch, DispatchAdmissionRule, PeakSource, Settings};
use cida::dispatch::config::ExecutorConfig;
use cida::dispatch::holds::{
    events_log_path, holds_log_path, load_active_holds, load_engine_faults, FittingUnstarted,
    HoldEntry, SelfCheckTracker,
};
use cida::dispatch::{DispatchOptions, DispatchStats, Dispatcher};
use cida::ledger::model::{ItemDetails, ItemKind, ItemState, Outcome, SourceTier};
use cida::ledger::Ledger;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const CLASS: cida::ledger::model::SliceClass = cida::ledger::model::SliceClass {
    zone: cida::ledger::model::Zone::Private,
    work_kind: cida::ledger::model::WorkKind::AgenticCoding,
};

static NEXT: AtomicUsize = AtomicUsize::new(0);

/// The end of a run that never becomes idle, at least a minute: a safety net, nothing a test is about.
const NET_TICKS: u64 = 1200;

/// Runs until `done`, and half a second more, so that what must not follow had its chance. Gives up
/// after a minute: the assertions then say what is missing.
fn run_to(dispatcher: &mut Dispatcher, done: impl Fn() -> bool + Sync) -> DispatchStats {
    let stop = dispatcher.stop_handle();
    let over = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let t = Instant::now();
            while !over.load(Ordering::SeqCst) && t.elapsed() < Duration::from_secs(60) {
                if done() {
                    std::thread::sleep(Duration::from_millis(500));
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            stop.store(true, Ordering::SeqCst);
        });
        let ran = dispatcher.run();
        over.store(true, Ordering::SeqCst);
        ran.expect("run")
    })
}

struct Harness {
    root: PathBuf,
    ledger_dir: PathBuf,
    state_dir: PathBuf,
    proc_root: PathBuf,
    cgroup_root: PathBuf,
    bin_dir: PathBuf,
}

impl Harness {
    fn new(name: &str) -> Self {
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "cida-dispatch-test-{}-{name}-{n}",
            std::process::id()
        ));
        testsupport::gone_with_the_test(&root);
        let _ = fs::remove_dir_all(&root);
        let ledger_dir = root.join("ledger");
        let state_dir = root.join("state");
        let proc_root = root.join("proc");
        let cgroup_root = root.join("cgroup");
        let bin_dir = root.join("bin");
        for d in [
            &ledger_dir,
            &state_dir,
            &proc_root,
            &cgroup_root,
            &bin_dir,
            &proc_root.join("pressure"),
            &proc_root.join("sys/kernel/random"),
            &proc_root.join("self"),
        ] {
            fs::create_dir_all(d).expect("mkdir");
        }
        fs::write(proc_root.join("sys/kernel/random/boot_id"), "test-boot-1\n").expect("boot_id");
        fs::write(proc_root.join("self/cgroup"), "0::/test-dispatcher\n").expect("self cgroup");
        fs::create_dir_all(cgroup_root.join("test-dispatcher")).expect("cg dir");
        fs::write(
            cgroup_root.join("test-dispatcher/memory.current"),
            "1048576\n",
        )
        .expect("cg cur");
        fs::write(cgroup_root.join("test-dispatcher/memory.max"), "max\n").expect("cg max");
        let h = Harness {
            root,
            ledger_dir,
            state_dir,
            proc_root,
            cgroup_root,
            bin_dir,
        };
        // Default healthy sensors: 16 GiB MemAvailable, zero pressure, quiet swap.
        h.set_mem_available_gib(16);
        h.set_pressure(0.0, 0.0, 0);
        h.set_vmstat(0, 0);
        h.set_proc_stat(1000, 0, 500, 8500, 0, 0, 0, 0, 100, 50, 2, 0);
        h
    }

    fn set_mem_available_gib(&self, gib: u64) {
        let kib = gib * 1024 * 1024;
        fs::write(
            self.proc_root.join("meminfo"),
            format!("MemTotal: 67108864 kB\nMemAvailable: {kib} kB\n"),
        )
        .expect("meminfo");
    }

    fn set_pressure(&self, some_avg10: f64, full_avg10: f64, full_total_us: u64) {
        fs::write(
            self.proc_root.join("pressure/memory"),
            format!(
                "some avg10={some_avg10:.2} avg60=0.00 avg300=0.00 total=0\n\
                 full avg10={full_avg10:.2} avg60=0.00 avg300=0.00 total={full_total_us}\n"
            ),
        )
        .expect("pressure");
    }

    fn set_vmstat(&self, pswpin: u64, pswpout: u64) {
        fs::write(
            self.proc_root.join("vmstat"),
            format!("pswpin {pswpin}\npswpout {pswpout}\nworkingset_refault_anon 0\n"),
        )
        .expect("vmstat");
    }

    #[allow(clippy::too_many_arguments)]
    fn set_proc_stat(
        &self,
        user: u64,
        nice: u64,
        system: u64,
        idle: u64,
        iowait: u64,
        irq: u64,
        softirq: u64,
        steal: u64,
        ctxt: u64,
        processes: u64,
        running: u64,
        blocked: u64,
    ) {
        fs::write(
            self.proc_root.join("stat"),
            format!(
                "cpu  {user} {nice} {system} {idle} {iowait} {irq} {softirq} {steal} 9999 8888\n\
                 ctxt {ctxt}\n\
                 processes {processes}\n\
                 procs_running {running}\n\
                 procs_blocked {blocked}\n"
            ),
        )
        .expect("stat");
    }

    fn write_script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.bin_dir.join(name);
        fs::write(&path, body).expect("write script");
        test_exe::make_executable(&path);
        path
    }

    fn ledger(&self) -> Ledger {
        Ledger::open(&self.ledger_dir)
    }

    fn base_opts(&self, config: ExecutorConfig) -> DispatchOptions {
        DispatchOptions {
            config,
            ledger_dir: self.ledger_dir.clone(),
            state_dir: self.state_dir.clone(),
            proc_root: self.proc_root.clone(),
            cgroup_root: self.cgroup_root.clone(),
            systemd_run: "systemd-run".to_string(),
            systemctl: "systemctl".to_string(),
            current_exe: PathBuf::from(env!("CARGO_BIN_EXE_cida")),
            use_systemd: false,
            admit_settings: Settings::default(),
            until_idle: true,
            max_ticks: None,
            tick_override_ms: Some(50),
            holder_prefix: "test-dispatch".to_string(),
            test_stall_ready: false,
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// 1. The loop fills to the exact admission limit (`H - B >= 4 GiB + allowance`) and stops,
///    recording a hold line for every unstarted ready item, then starts the remainder on
///    completion without waiting for a slow poll. Also verifies smaller jobs fit when a large
///    job does not.
#[test]
fn loop_fills_to_admission_limit_records_holds_and_drains_on_completion() {
    let h = Harness::new("fill-limit");
    // 10 GiB free headroom - 4 GiB floor = 6 GiB available for job allowances.
    // With 3 GiB allowance per attempt, EXACTLY 2 attempts may run concurrently while 2 wait!
    h.set_mem_available_gib(10);

    let active_dir = h.root.join("active");
    let max_seen_file = h.root.join("max_concurrent.txt");
    fs::create_dir_all(&active_dir).expect("mkdir active");

    let script = h.write_script(
        "sleep_attempt.sh",
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
ACTIVE_DIR="{}"
MAX_FILE="{}"
MARKER="$ACTIVE_DIR/$CIDA_ITEM_ID"
touch "$MARKER"
CNT=$(ls -1 "$ACTIVE_DIR" | wc -l)
(
  flock 9
  CUR=$(cat "$MAX_FILE" 2>/dev/null || echo 0)
  if [ "$CNT" -gt "$CUR" ]; then echo "$CNT" > "$MAX_FILE"; fi
) 9>"$MAX_FILE.lock"
sleep 0.35
rm -f "$MARKER"
cat > "$CIDA_RESULT_FILE" <<EOF
{{"outcome":"passed","commit_id":"deadbeef-$CIDA_ITEM_ID","builder":"sh","builder_maker":"maker-a"}}
EOF
"#,
            active_dir.display(),
            max_seen_file.display()
        ),
    );

    let ledger = h.ledger();
    for i in 1..=4 {
        ledger
            .add_slice(
                "org/repo-a",
                &format!("slice-{i}"),
                None,
                None,
                &[],
                Some("base0"),
                None,
                CLASS,
                1000 + i,
            )
            .expect("add slice");
    }

    // Configure only `attempt` (3 GiB) and `review` (1 GiB, fast) so attempts fill to 2 and
    // reviews (smaller!) can even slip in when space opens, and everything drains cleanly.
    let review_script = h.write_script(
        "fast_review.sh",
        r#"#!/usr/bin/env bash
set -euo pipefail
cat > "$CIDA_RESULT_FILE" <<EOF
{"outcome":"land","reviewer":"rev","reviewer_maker":"maker-b","reviewed_base":"$CIDA_ITEM_BASE_COMMIT","reviewed_tip":"$CIDA_ITEM_TIP_COMMIT"}
EOF
"#,
    );
    let check_script = h.write_script(
        "fast_check.sh",
        r#"#!/usr/bin/env bash
set -euo pipefail
echo '{"outcome":"green"}' > "$CIDA_RESULT_FILE"
"#,
    );
    let land_script = h.write_script(
        "fast_land.sh",
        r#"#!/usr/bin/env bash
set -euo pipefail
cat > "$CIDA_RESULT_FILE" <<EOF
{"outcome":"landed","commit_id":"$CIDA_ITEM_COMMIT_ID"}
EOF
"#,
    );

    let toml = format!(
        r#"
[defaults]
headroom_floor_mib = 4096
tick_ms = 50
peak_margin_percent = 100

[executors.attempt]
zones = ["private"]
command = ["{}"]
timeout_secs = 30
allowance_mib = 3072

[executors.review]
zones = ["private"]
command = ["{}"]
timeout_secs = 30
allowance_mib = 1024

[executors.check]
zones = ["private"]
command = ["{}"]
timeout_secs = 30
allowance_mib = 1024

[executors.landing]
zones = ["private"]
command = ["{}"]
timeout_secs = 30
allowance_mib = 1024
"#,
        script.display(),
        review_script.display(),
        check_script.display(),
        land_script.display()
    );
    let cfg = ExecutorConfig::from_toml_str(&toml).expect("parse toml");
    let mut disp = Dispatcher::new(h.base_opts(cfg));
    let stats = disp.run().expect("run dispatcher");
    assert!(stats.completed >= 16, "4 slices * 4 stages: {stats:?}");

    // At most 2 attempts ran concurrently because 10 GiB - 4 GiB floor = 6 GiB = 2 * 3 GiB.
    let max_concurrent: usize = fs::read_to_string(&max_seen_file)
        .expect("max_seen")
        .trim()
        .parse()
        .expect("parse int");
    assert_eq!(
        max_concurrent, 2,
        "loop must fill to exactly 2 concurrent 3 GiB attempts in 10 GiB (4 GiB floor)"
    );

    // Every slice landed!
    let snap = ledger.snapshot().expect("snap");
    let landed_slices = snap
        .items
        .values()
        .filter(|it| {
            it.kind == ItemKind::Slice && matches!(it.outcome, Some(Outcome::Landed { .. }))
        })
        .count();
    assert_eq!(landed_slices, 4, "all 4 slices should land");

    // Holds were recorded in holds.jsonl while items waited for memory!
    let holds_raw = fs::read_to_string(holds_log_path(&h.state_dir)).expect("holds.jsonl");
    let mem_holds: Vec<HoldEntry> = holds_raw
        .lines()
        .filter_map(|l| serde_json::from_str::<HoldEntry>(l).ok())
        .filter(|e| e.reason == "memory")
        .collect();
    assert!(
        !mem_holds.is_empty(),
        "expected memory hold records in holds.jsonl"
    );
    assert_eq!(mem_holds[0].free_bytes, 10 * 1024 * 1024 * 1024);
    assert!(mem_holds[0].reservations_bytes > 0);
}

/// 2. A failed job's successor (and a timed-out job's successor) starts automatically without
///    anybody asking, escalating from `standard` to `stronger` after the 2nd failure!
#[test]
fn failed_and_timed_out_jobs_start_successors_automatically() {
    let h = Harness::new("failed-and-timeout");
    let trace_file = h.root.join("trace.log");

    // Attempt 1: fails with exit 1 (build failure) -> creates attempt 2 (standard, streak=1).
    // Attempt 2: sleeps 30s, killed by timeout_secs=5 -> TimedOut -> creates attempt 3 (stronger, streak=2).
    // Attempt 3: succeeds (`stronger` tier!) -> creates review -> check -> landing -> slice landed!
    let attempt_script = h.write_script(
        "flaky_attempt.sh",
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
echo "attempt=$CIDA_ITEM_ATTEMPT_NUMBER tier=$CIDA_ITEM_TIER streak=$CIDA_ITEM_FAILURE_STREAK" >> "{}"
if [ "$CIDA_ITEM_ATTEMPT_NUMBER" = "1" ]; then
  echo '{{"outcome":"build_err","reason":"compile error"}}' > "$CIDA_RESULT_FILE"
  exit 1
elif [ "$CIDA_ITEM_ATTEMPT_NUMBER" = "2" ]; then
  sleep 30
  exit 0
else
  cat > "$CIDA_RESULT_FILE" <<EOF
{{"outcome":"passed","commit_id":"ok-$CIDA_ITEM_ID","builder":"strong-bot","builder_maker":"maker-a"}}
EOF
  exit 0
fi
"#,
            trace_file.display()
        ),
    );
    let review_script = h.write_script(
        "rev.sh",
        r#"#!/usr/bin/env bash
set -euo pipefail
cat > "$CIDA_RESULT_FILE" <<EOF
{"outcome":"land","reviewer":"rev","reviewer_maker":"maker-b","reviewed_base":"$CIDA_ITEM_BASE_COMMIT","reviewed_tip":"$CIDA_ITEM_TIP_COMMIT"}
EOF
"#,
    );
    let check_script = h.write_script(
        "chk.sh",
        "#!/usr/bin/env bash\necho '{\"outcome\":\"green\"}' > \"$CIDA_RESULT_FILE\"\n",
    );
    let land_script = h.write_script(
        "lnd.sh",
        "#!/usr/bin/env bash\necho '{\"outcome\":\"landed\"}' > \"$CIDA_RESULT_FILE\"\n",
    );

    let toml = format!(
        r#"
[defaults]
headroom_floor_mib = 4096
tick_ms = 50

[executors.attempt]
zones = ["private"]
command = ["{}"]
timeout_secs = 5
allowance_mib = 1024
[executors.attempt.outcomes]
build_err = "failed:build"

[executors.review]
zones = ["private"]
command = ["{}"]
timeout_secs = 10
allowance_mib = 512

[executors.check]
zones = ["private"]
command = ["{}"]
timeout_secs = 10
allowance_mib = 512

[executors.landing]
zones = ["private"]
command = ["{}"]
timeout_secs = 10
allowance_mib = 512
"#,
        attempt_script.display(),
        review_script.display(),
        check_script.display(),
        land_script.display(),
    );

    let ledger = h.ledger();
    let slice = ledger
        .add_slice(
            "org/r",
            "flaky-slice",
            None,
            None,
            &[],
            Some("base0"),
            None,
            CLASS,
            1000,
        )
        .expect("add slice");

    let cfg = ExecutorConfig::from_toml_str(&toml).expect("parse toml");
    let mut disp = Dispatcher::new(h.base_opts(cfg));
    let stats = disp.run().expect("run");
    assert!(stats.timed_out >= 1, "attempt 2 must time out: {stats:?}");

    let trace = fs::read_to_string(&trace_file).expect("trace");
    assert!(
        trace.contains("attempt=1 tier=standard streak=0"),
        "{trace}"
    );
    assert!(
        trace.contains("attempt=2 tier=standard streak=1"),
        "{trace}"
    );
    assert!(
        trace.contains("attempt=3 tier=stronger streak=2"),
        "{trace}"
    );

    let updated = ledger.get(&slice.id).expect("get").expect("exists");
    assert!(
        matches!(updated.outcome, Some(Outcome::Landed { .. })),
        "slice must land after automatic retry + timeout escalation: {updated:?}"
    );
    // Verify attempt 3 ran on Stronger tier in the ledger.
    let snap = ledger.snapshot().expect("snap");
    let att3 = snap
        .items
        .values()
        .find(|it| matches!(&it.details, ItemDetails::Attempt(a) if a.attempt_number == 3))
        .expect("attempt 3 present");
    match &att3.details {
        ItemDetails::Attempt(a) => assert_eq!(a.source_tier, SourceTier::Stronger),
        _ => unreachable!(),
    }
}

/// 3. A job that outgrows its initial allowance (measured from its cgroup via `systemd-run` +
///    `cida admit enter`) records its peak in the ledger AND raises the next allowance for that
///    kind of job — so the subsequent job cannot fit when headroom is below the raised allowance!
#[test]
fn job_outgrowing_allowance_measures_cgroup_peak_and_raises_next_allowance() {
    let h = Harness::new("peak-growth");
    // 10 GiB available - 4 GiB floor = 6 GiB room.
    // Initial attempt allowance = 2 GiB (fits easily!).
    // First attempt's cgroup reports memory.peak = 7 GiB (7,516,192,768 bytes) -> with 120%
    // margin = 8.4 GiB (exceeds 6 GiB room!).
    // Second attempt MUST be held on `memory` because its raised allowance (8.4 GiB) > 6 GiB!
    h.set_mem_available_gib(10);

    // Stub `systemctl` returning `--value` for `systemctl --user show <unit> -p <prop> --value`.
    let fake_systemctl = h.write_script(
        "systemctl",
        r#"#!/usr/bin/env bash
UNIT=""
PROP=""
while [ $# -gt 0 ]; do
  case "$1" in
    -p) PROP="$2"; shift 2 ;;
    cida-admit-*.scope) UNIT="$1"; shift ;;
    *) shift ;;
  esac
done
case "$PROP" in
  ControlGroup) echo "/user.slice/$UNIT" ;;
  InvocationID) echo "inv-test-1" ;;
  ActiveState) echo "active" ;;
  Description) echo "cida admit test" ;;
  *) echo "" ;;
esac
"#,
    );

    // Stub `systemd-run`: verifies `--scope` and `--property=TasksMax=`, creates the fake cgroup
    // directory with `memory.peak` = 7 GiB, sets fake `/proc/self/cgroup`, and runs `cida admit enter`.
    let systemd_args_log = h.root.join("systemd_run_args.log");
    let fake_systemd_run = h.write_script(
        "systemd-run",
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
echo "$@" >> "{}"
UNIT=""
EXPAND=1
while [ $# -gt 0 ]; do
  case "$1" in
    --unit=*) UNIT="${{1#--unit=}}" ; shift ;;
    --expand-environment=no) EXPAND= ; shift ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
CG_DIR="{}/user.slice/$UNIT"
mkdir -p "$CG_DIR"
echo "1048576" > "$CG_DIR/memory.current"
echo -e "anon 1048576\nshmem 0" > "$CG_DIR/memory.stat"
echo "7516192768" > "$CG_DIR/memory.peak"
echo "0" > "$CG_DIR/memory.swap.peak"
echo "1" > "$CG_DIR/pids.current"
echo "512" > "$CG_DIR/pids.max"
echo "0::/user.slice/$UNIT" > "{}/self/cgroup"
# As systemd-run does with a scope's command unless told not to: `$$` is its escape for `$`.
[ -z "$EXPAND" ] || set -- "${{@//\$\$/\$}}"
exec "$@"
"#,
            systemd_args_log.display(),
            h.cgroup_root.display(),
            h.proc_root.display(),
        ),
    );

    // Attempt 1 fails (build) so the ledger immediately creates Attempt 2 of the SAME kind!
    let attempt_script = h.write_script(
        "big_attempt.sh",
        r#"#!/usr/bin/env bash
set -euo pipefail
echo '{"outcome":"failed","class":"build","reason":"first attempt outgrew allowance"}' > "$CIDA_RESULT_FILE"
exit 1
"#,
    );

    let toml = format!(
        r#"
[defaults]
headroom_floor_mib = 4096
tasks_max = 512
peak_margin_percent = 120
tick_ms = 50

[executors.attempt]
zones = ["private"]
command = ["{}"]
timeout_secs = 30
allowance_mib = 2048
"#,
        attempt_script.display()
    );

    let ledger = h.ledger();
    ledger
        .add_slice(
            "org/heavy",
            "heavy-slice",
            None,
            None,
            &[],
            Some("b0"),
            None,
            CLASS,
            1000,
        )
        .expect("add slice");

    let cfg = ExecutorConfig::from_toml_str(&toml).expect("parse toml");
    let mut opts = h.base_opts(cfg);
    opts.use_systemd = true;
    opts.systemd_run = fake_systemd_run.to_string_lossy().into_owned();
    opts.systemctl = fake_systemctl.to_string_lossy().into_owned();
    opts.until_idle = false;
    opts.max_ticks = Some(NET_TICKS);

    let mut disp = Dispatcher::new(opts);
    let second_is_held = || {
        let snap = ledger.snapshot().expect("snap");
        let holds = load_active_holds(&h.state_dir);
        snap.items.values().any(|it| {
            matches!(&it.details, ItemDetails::Attempt(a) if a.attempt_number == 2)
                && holds.iter().any(|e| e.item == it.id)
        })
    };
    let stats = run_to(&mut disp, second_is_held);
    assert_eq!(
        stats.started, 1,
        "only attempt 1 should start; attempt 2 must be held by the raised allowance: {stats:?}"
    );

    // Verify systemd-run was invoked with --scope and --property=TasksMax=512.
    let sr_log = fs::read_to_string(&systemd_args_log).expect("systemd-run log");
    assert!(sr_log.contains("--scope"), "{sr_log}");
    assert!(sr_log.contains("--property=TasksMax=512"), "{sr_log}");

    // Verify peak (7 GiB = 7,340,032 KiB) was persisted right in the ledger!
    let snap = ledger.snapshot().expect("snap");
    let att1 = snap
        .items
        .values()
        .find(|it| matches!(&it.details, ItemDetails::Attempt(a) if a.attempt_number == 1))
        .expect("attempt 1");
    assert_eq!(att1.peak_kib, Some(7 * 1024 * 1024));

    // Attempt 2 must still be `Ready` and held in `holds.json` with requested_bytes > 8 GiB!
    let att2 = snap
        .items
        .values()
        .find(|it| matches!(&it.details, ItemDetails::Attempt(a) if a.attempt_number == 2))
        .expect("attempt 2 created automatically");
    assert_eq!(att2.state, ItemState::Ready);

    let active_holds = load_active_holds(&h.state_dir);
    let hold = active_holds
        .iter()
        .find(|e| e.item == att2.id)
        .expect("attempt 2 must have an active hold");
    assert_eq!(hold.reason, "memory");
    // 7 GiB * 120% = 8.4 GiB = 9,019,431,321 bytes (> 8 GiB, up from initial 2 GiB!).
    assert!(
        hold.requested_bytes >= 8 * 1024 * 1024 * 1024,
        "raised allowance must exceed 8 GiB, got {} bytes",
        hold.requested_bytes
    );
}

/// 4. Nothing is started under sustained vetoing pressure (`memory full PSI >= 1% AND swap-OUT >= 10 MiB/s`
///    for 2 consecutive windows), whereas isolated swap-IN NEVER vetoes admission, and elapsed
///    time NEVER forces admission!
#[test]
fn pressure_veto_blocks_starts_while_swapin_alone_never_vetoes() {
    let h = Harness::new("pressure-veto");
    h.set_mem_available_gib(32);

    // Part A: Pure unit/file-fed SensorSampler check with fake monotonic clock:
    // - High swap-IN (50 MiB/s) + high PSI full (5%) + ZERO swap-OUT -> MUST NOT VETO!
    let base = Instant::now();
    let clock_secs = Arc::new(AtomicU64::new(0));
    let clock_clone = Arc::clone(&clock_secs);
    let sampler = SensorSampler::with_clock(
        &h.proc_root,
        &h.cgroup_root,
        SensorSamplerConfig::default(), // 5s windows, 2 consecutive windows
        Box::new(move || base + Duration::from_secs(clock_clone.load(Ordering::SeqCst))),
    );

    // t=0, 5, 10 with huge swap-IN (12800 pages/s = 50 MiB/s) and PSI full = 5%, swap-OUT = 0.
    h.set_pressure(5.0, 5.0, 0);
    h.set_vmstat(0, 0);
    let _ = sampler.sample().expect("s0");
    clock_secs.store(5, Ordering::SeqCst);
    h.set_vmstat(64_000, 0);
    let _ = sampler.sample().expect("s1");
    clock_secs.store(10, Ordering::SeqCst);
    h.set_vmstat(128_000, 0);
    let r_swapin = sampler.sample().expect("s2");
    assert!(
        !r_swapin.sustained_pressure_veto,
        "isolated swap-in must NEVER veto admission: {r_swapin:?}"
    );
    let dec_swapin = decide_dispatch(
        &r_swapin,
        &DispatchAdmissionRule::default(),
        PeakSource::Declared(2 * 1024 * 1024),
        0,
    );
    assert!(dec_swapin.allow, "must allow under swap-in only");

    // Now feed ONE 5s window of PSI full=2% + swap-OUT=20 MiB/s (25600 pages over 5s):
    // single window must NOT yet trigger sustained veto!
    clock_secs.store(15, Ordering::SeqCst);
    h.set_pressure(2.0, 2.0, 100_000);
    h.set_vmstat(128_000, 25_600);
    let r_one_win = sampler.sample().expect("s3");
    assert!(r_one_win.pressure_veto_now);
    assert!(
        !r_one_win.sustained_pressure_veto,
        "one 5s window alone must not trigger sustained veto"
    );

    // Second consecutive 5s window of PSI full=2% + swap-OUT=20 MiB/s -> MUST VETO!
    clock_secs.store(20, Ordering::SeqCst);
    h.set_pressure(2.0, 2.0, 200_000);
    h.set_vmstat(128_000, 51_200);
    let r_two_win = sampler.sample().expect("s4");
    assert!(
        r_two_win.sustained_pressure_veto,
        "two consecutive 5s windows of PSI full + swap-out MUST veto"
    );
    let dec_veto = decide_dispatch(
        &r_two_win,
        &DispatchAdmissionRule::default(),
        PeakSource::Declared(2 * 1024 * 1024),
        0,
    );
    assert!(!dec_veto.allow);
    assert_eq!(dec_veto.reason.as_deref(), Some("pressure_veto"));

    // Part B: Full dispatcher loop under sustained vetoing pressure fed from files!
    // Use 1-second windows (pressure_window_secs = 1, pressure_windows = 2) and a background
    // feeder updating `/proc/vmstat` swap-out rate continuously while `cida run` runs.
    let started_marker = h.root.join("should_not_run.flag");
    let attempt_script = h.write_script(
        "blocked_attempt.sh",
        &format!(
            "#!/usr/bin/env bash\ntouch \"{}\"\necho '{{\"outcome\":\"passed\",\"commit_id\":\"x\"}}' > \"$CIDA_RESULT_FILE\"\n",
            started_marker.display()
        ),
    );
    let toml = format!(
        r#"
[defaults]
headroom_floor_mib = 4096
pressure_full_pct = 1.0
swapout_veto_mib_per_s = 10.0
pressure_windows = 2
pressure_window_secs = 1
tick_ms = 200

[executors.attempt]
zones = ["private"]
command = ["{}"]
timeout_secs = 10
allowance_mib = 512
"#,
        attempt_script.display()
    );
    let cfg = ExecutorConfig::from_toml_str(&toml).expect("parse toml");

    // Seed pressure BEFORE adding the slice so the 2-window sustained veto is already armed
    // when the item arrives!
    let h2 = Harness::new("pressure-loop");
    h2.set_mem_available_gib(32);
    h2.set_pressure(3.0, 3.0, 0);
    h2.set_vmstat(0, 0);

    let proc_clone = h2.proc_root.clone();
    let ledger_dir_clone = h2.ledger_dir.clone();
    let heartbeat = cida::dispatch::holds::heartbeat_path(&h2.state_dir);
    let stop_feeder = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_feeder_t = Arc::clone(&stop_feeder);
    let feeder = std::thread::spawn(move || {
        // Replaced by rename, never rewritten in place: a reader must not see a cut file.
        let replace = |name: &str, text: String| {
            let tmp = proc_clone.join("feeder.tmp");
            let _ = fs::write(&tmp, text).and_then(|()| fs::rename(&tmp, proc_clone.join(name)));
        };
        let mut pswpout = 0u64;
        let mut total_us = 0u64;
        let mut added = false;
        // The turns of the dispatcher's loop, told apart by the second its heartbeat names.
        let mut beats = std::collections::BTreeSet::new();
        while !stop_feeder_t.load(Ordering::Acquire) {
            pswpout += 51_200; // 200 MiB every 200ms: far over 10 MiB/s on a slow machine too
            total_us += 100_000; // 50% full PSI
            replace("vmstat", format!("pswpin 0\npswpout {pswpout}\n"));
            replace(
                "pressure/memory",
                format!(
                    "some avg10=3.00 avg60=3.00 avg300=1.00 total={total_us}\n\
                     full avg10=3.00 avg60=3.00 avg300=1.00 total={total_us}\n"
                ),
            );
            beats.extend(fs::read_to_string(&heartbeat));
            // Add the slice once the dispatcher has turned for 3s: 2 consecutive 1s windows are
            // then sustained, however late it started.
            if !added && beats.len() >= 4 {
                let l = Ledger::with_proc_root(&ledger_dir_clone, &proc_clone);
                let _ = l.add_slice(
                    "org/p",
                    "vetoed-slice",
                    None,
                    None,
                    &[],
                    None,
                    None,
                    CLASS,
                    2000,
                );
                added = true;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    });

    let mut opts = h2.base_opts(cfg);
    opts.until_idle = false;
    opts.max_ticks = Some(NET_TICKS);
    opts.tick_override_ms = Some(200);
    let mut disp = Dispatcher::new(opts);
    let stats = run_to(&mut disp, || {
        let holds = load_active_holds(&h2.state_dir);
        holds.iter().any(|e| e.reason == "pressure_veto")
    });
    stop_feeder.store(true, Ordering::Release);
    feeder.join().expect("join feeder");

    assert_eq!(
        stats.started, 0,
        "NOTHING may start under sustained vetoing pressure: {stats:?}"
    );
    assert!(
        !started_marker.exists(),
        "executor must never have been spawned under pressure veto"
    );
    let active_holds = load_active_holds(&h2.state_dir);
    assert!(
        active_holds.iter().any(|e| e.reason == "pressure_veto"),
        "hold must record pressure_veto: {active_holds:?}"
    );
}

/// 5. Publication serialization: ONLY `Landing` is serialized per repo (with `publication_lock`
///    hold recorded), while multiple `Attempt`s on the SAME repo run concurrently side by side!
#[test]
fn same_repo_attempts_run_in_parallel_while_landings_serialize() {
    let h = Harness::new("pub-serial");
    h.set_mem_available_gib(32);

    let att_active = h.root.join("att_active");
    let att_max = h.root.join("att_max.txt");
    let lnd_active = h.root.join("lnd_active");
    let lnd_max = h.root.join("lnd_max.txt");
    fs::create_dir_all(&att_active).expect("mkdir");
    fs::create_dir_all(&lnd_active).expect("mkdir");

    let att_script = h.write_script(
        "att.sh",
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
touch "{a}/$CIDA_ITEM_ID"
CNT=$(ls -1 "{a}" | wc -l)
( flock 9; CUR=$(cat "{m}" 2>/dev/null || echo 0); if [ "$CNT" -gt "$CUR" ]; then echo "$CNT" > "{m}"; fi ) 9>"{m}.lock"
sleep 0.35
rm -f "{a}/$CIDA_ITEM_ID"
echo "{{\"outcome\":\"passed\",\"commit_id\":\"c-$CIDA_ITEM_ID\",\"builder\":\"b\",\"builder_maker\":\"m1\"}}" > "$CIDA_RESULT_FILE"
"#,
            a = att_active.display(),
            m = att_max.display(),
        ),
    );
    let rev_script = h.write_script(
        "rev.sh",
        r#"#!/usr/bin/env bash
set -euo pipefail
echo "{\"outcome\":\"land\",\"reviewer\":\"r\",\"reviewer_maker\":\"m2\",\"reviewed_base\":\"$CIDA_ITEM_BASE_COMMIT\",\"reviewed_tip\":\"$CIDA_ITEM_TIP_COMMIT\"}" > "$CIDA_RESULT_FILE"
"#,
    );
    let chk_script = h.write_script(
        "chk.sh",
        "#!/usr/bin/env bash\necho '{\"outcome\":\"green\"}' > \"$CIDA_RESULT_FILE\"\n",
    );
    let lnd_script = h.write_script(
        "lnd.sh",
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
touch "{a}/$CIDA_ITEM_ID"
CNT=$(ls -1 "{a}" | wc -l)
( flock 9; CUR=$(cat "{m}" 2>/dev/null || echo 0); if [ "$CNT" -gt "$CUR" ]; then echo "$CNT" > "{m}"; fi ) 9>"{m}.lock"
sleep 0.30
rm -f "{a}/$CIDA_ITEM_ID"
echo '{{"outcome":"landed"}}' > "$CIDA_RESULT_FILE"
"#,
            a = lnd_active.display(),
            m = lnd_max.display(),
        ),
    );

    let ledger = h.ledger();
    for i in 1..=3 {
        ledger
            .add_slice(
                "org/same-repo",
                &format!("s-{i}"),
                None,
                None,
                &[],
                Some("base0"),
                None,
                CLASS,
                1000 + i,
            )
            .expect("add slice");
    }

    let toml = format!(
        r#"
[defaults]
headroom_floor_mib = 4096
tick_ms = 50
[executors.attempt]
zones = ["private"]
command = ["{}"]
allowance_mib = 1024
[executors.review]
zones = ["private"]
command = ["{}"]
allowance_mib = 512
[executors.check]
zones = ["private"]
command = ["{}"]
allowance_mib = 512
[executors.landing]
zones = ["private"]
command = ["{}"]
allowance_mib = 512
"#,
        att_script.display(),
        rev_script.display(),
        chk_script.display(),
        lnd_script.display()
    );
    let cfg = ExecutorConfig::from_toml_str(&toml).expect("parse toml");
    let mut disp = Dispatcher::new(h.base_opts(cfg));
    let _ = disp.run().expect("run");

    let max_att: usize = fs::read_to_string(&att_max)
        .expect("att_max")
        .trim()
        .parse()
        .expect("int");
    let max_lnd: usize = fs::read_to_string(&lnd_max)
        .expect("lnd_max")
        .trim()
        .parse()
        .expect("int");
    assert!(
        max_att >= 2,
        "same-repo attempts MUST run side by side, got max_att={max_att}"
    );
    assert_eq!(
        max_lnd, 1,
        "same-repo landings MUST serialize strictly (max_lnd=1), got {max_lnd}"
    );

    // Verify publication_lock hold was recorded in holds.jsonl!
    let holds_raw = fs::read_to_string(holds_log_path(&h.state_dir)).expect("holds.jsonl");
    assert!(
        holds_raw.contains("publication_lock"),
        "expected publication_lock hold in holds.jsonl:\n{holds_raw}"
    );
}

/// 6. Self-check: a ready item that fits and stays unstarted for 5 seconds raises an engine
///    fault event in `events.jsonl`.
#[test]
fn self_check_raises_engine_fault_after_five_seconds() {
    let mut tracker = SelfCheckTracker::new(5);
    let cand = vec![FittingUnstarted {
        item: "att-000001".to_string(),
        kind: "attempt".to_string(),
        repo: "org/r".to_string(),
        free_bytes: 16 * 1024 * 1024 * 1024,
        reservations_bytes: 0,
        allowance_bytes: 2 * 1024 * 1024 * 1024,
        detail: "still ready while fitting".to_string(),
    }];
    assert!(tracker.observe(&cand, 1000).is_empty());
    assert!(tracker.observe(&cand, 1004).is_empty());
    let faults = tracker.observe(&cand, 1005);
    assert_eq!(faults.len(), 1);
    assert_eq!(faults[0].event, "engine_fault");
    assert_eq!(faults[0].code, "ready_item_fitting_unstarted");
    assert_eq!(faults[0].item, "att-000001");
    assert_eq!(faults[0].unstarted_secs, 5);

    // Also verify end-to-end via Dispatcher with stall_fault_secs = 1 and test_stall_ready = true.
    let h = Harness::new("self-check-e2e");
    let ledger = h.ledger();
    ledger
        .add_slice("org/r", "stalled", None, None, &[], None, None, CLASS, 1000)
        .expect("add slice");
    let dummy = h.write_script("noop.sh", "#!/usr/bin/env bash\nexit 0\n");
    let toml = format!(
        r#"
[defaults]
stall_fault_secs = 1
tick_ms = 250
[executors.attempt]
zones = ["private"]
command = ["{}"]
allowance_mib = 512
"#,
        dummy.display()
    );
    let cfg = ExecutorConfig::from_toml_str(&toml).expect("parse toml");
    let mut opts = h.base_opts(cfg);
    opts.until_idle = false;
    opts.max_ticks = Some(7);
    opts.tick_override_ms = Some(250);
    opts.test_stall_ready = true;
    let mut disp = Dispatcher::new(opts);
    let stats = disp.run().expect("run");
    assert!(stats.faults >= 1, "expected engine fault: {stats:?}");
    let events = load_engine_faults(&h.state_dir);
    assert!(!events.is_empty(), "events.jsonl must hold the fault");
    assert!(events_log_path(&h.state_dir).exists());
    assert_eq!(events[0].code, "ready_item_fitting_unstarted");
}

/// 7. `cida status` one-screen output: items by state, landed/h (1h, 6h, 24h), unfinished work
///    by reason, oldest hold, host CPU busy % from `/proc/stat` delta (never loadavg, never
///    double-counting guest), free memory, and BOTH swap-in and swap-out paging rates.
#[test]
fn status_one_screen_reports_items_landed_holds_cpu_delta_and_paging() {
    let h = Harness::new("status-screen");
    let now: i64 = 1_797_840_000;

    // Seed ledger with:
    // - 2 slices landed within last 1h, 1 slice landed 3h ago, 1 slice landed 12h ago
    // - 1 slice held manually (oldest hold: 200s ago)
    // - 1 slice waiting on an unlanded prerequisite
    let ledger = h.ledger();
    let s1 = ledger
        .add_slice(
            "org/a",
            "landed-1",
            None,
            None,
            &[],
            None,
            None,
            CLASS,
            now - 4000,
        )
        .expect("s1");
    ledger
        .record_outcome(
            &s1.id,
            Outcome::Landed {
                commit_id: "c1".into(),
            },
            now - 600,
        )
        .expect("land s1");

    let s2 = ledger
        .add_slice(
            "org/a",
            "landed-2",
            None,
            None,
            &[],
            None,
            None,
            CLASS,
            now - 4000,
        )
        .expect("s2");
    ledger
        .record_outcome(
            &s2.id,
            Outcome::Landed {
                commit_id: "c2".into(),
            },
            now - 1200,
        )
        .expect("land s2");

    let s3 = ledger
        .add_slice(
            "org/a",
            "landed-3h",
            None,
            None,
            &[],
            None,
            None,
            CLASS,
            now - 20000,
        )
        .expect("s3");
    ledger
        .record_outcome(
            &s3.id,
            Outcome::Landed {
                commit_id: "c3".into(),
            },
            now - 3 * 3600,
        )
        .expect("land s3");

    let s4 = ledger
        .add_slice(
            "org/a",
            "landed-12h",
            None,
            None,
            &[],
            None,
            None,
            CLASS,
            now - 50000,
        )
        .expect("s4");
    ledger
        .record_outcome(
            &s4.id,
            Outcome::Landed {
                commit_id: "c4".into(),
            },
            now - 12 * 3600,
        )
        .expect("land s4");

    let s_held = ledger
        .add_slice(
            "org/b",
            "held-one",
            None,
            None,
            &[],
            None,
            None,
            CLASS,
            now - 500,
        )
        .expect("s_held");
    ledger
        .hold(
            &s_held.id,
            "owner_decision",
            Some("lead"),
            Some("choose api"),
            now - 200,
        )
        .expect("hold");

    let _s_wait = ledger
        .add_slice(
            "org/c",
            "waiting-dep",
            None,
            None,
            std::slice::from_ref(&s_held.id),
            None,
            None,
            CLASS,
            now - 100,
        )
        .expect("s_wait");

    // Verify CPU delta math ignores guest fields (9999/8888) and uses exact first 8 fields.
    let p1 = parse_proc_stat("cpu  100 0 50 850 0 0 0 0 9999 8888\nctxt 1000\nprocesses 10\nprocs_running 3\nprocs_blocked 1\n").expect("p1");
    let p2 = parse_proc_stat("cpu  500 0 200 1200 100 0 0 0 99999 88888\nctxt 2000\nprocesses 30\nprocs_running 4\nprocs_blocked 0\n").expect("p2");
    // Δbusy = (400+150) = 550; Δidle = 350; Δiowait = 100; Δtotal = 1000 -> busy = 55.0%, idle = 35.0%, iowait = 10.0%
    let u = CpuUtilization::from_delta(&p1, &p2, 10.0).expect("delta");
    assert!((u.busy_pct - 55.0).abs() < 1e-6);
    assert!((u.idle_pct - 35.0).abs() < 1e-6);
    assert!((u.iowait_pct - 10.0).abs() < 1e-6);

    // Run `cida status` twice, 10s apart, advancing `/proc/stat` and `/proc/vmstat` (both pswpin & pswpout).
    h.set_proc_stat(100, 0, 50, 850, 0, 0, 0, 0, 1000, 10, 2, 0);
    h.set_vmstat(1000, 2000);
    let bin = env!("CARGO_BIN_EXE_cida");
    let first = std::process::Command::new(bin)
        .args(["status", "--json"])
        .arg("--state-dir")
        .arg(&h.state_dir)
        .arg("--ledger-dir")
        .arg(&h.ledger_dir)
        .arg("--proc-root")
        .arg(&h.proc_root)
        .arg("--cgroup-root")
        .arg(&h.cgroup_root)
        .arg("--now-epoch")
        .arg((now - 10).to_string())
        .output()
        .expect("status 1");
    assert_eq!(first.status.code(), Some(0));

    // Advance by 10s: CPU busy = 55.0%, pswpin +2560 (256/s = 1 MiB/s), pswpout +5120 (512/s = 2 MiB/s).
    h.set_proc_stat(500, 0, 200, 1200, 100, 0, 0, 0, 2000, 30, 4, 1);
    h.set_vmstat(3560, 7120);

    let second = std::process::Command::new(bin)
        .args(["status", "--json"])
        .arg("--state-dir")
        .arg(&h.state_dir)
        .arg("--ledger-dir")
        .arg(&h.ledger_dir)
        .arg("--proc-root")
        .arg(&h.proc_root)
        .arg("--cgroup-root")
        .arg(&h.cgroup_root)
        .arg("--now-epoch")
        .arg(now.to_string())
        .output()
        .expect("status 2 json");
    assert_eq!(second.status.code(), Some(0));
    let doc: serde_json::Value = serde_json::from_slice(&second.stdout).expect("json");

    // Items by state: 1 waiting, 0 ready, 0 running, 1 held, 4 terminal (total 6)
    assert_eq!(
        doc["engine"]["items_by_state"]["waiting"],
        serde_json::json!(1)
    );
    assert_eq!(
        doc["engine"]["items_by_state"]["held"],
        serde_json::json!(1)
    );
    assert_eq!(
        doc["engine"]["items_by_state"]["terminal"],
        serde_json::json!(4)
    );
    assert_eq!(
        doc["engine"]["items_by_state"]["total"],
        serde_json::json!(6)
    );

    // Landed per hour: 1h = 2 (2.0/h), 6h = 3 (0.5/h), 24h = 4 (4/24)
    assert_eq!(
        doc["engine"]["landed_per_hour"]["last_1h_count"],
        serde_json::json!(2)
    );
    assert_eq!(
        doc["engine"]["landed_per_hour"]["last_6h_count"],
        serde_json::json!(3)
    );
    assert_eq!(
        doc["engine"]["landed_per_hour"]["last_24h_count"],
        serde_json::json!(4)
    );

    // Unfinished work by reason
    assert_eq!(
        doc["engine"]["unfinished_by_reason"]["held:owner_decision"],
        serde_json::json!(1)
    );
    assert_eq!(
        doc["engine"]["unfinished_by_reason"]["waiting:prerequisite"],
        serde_json::json!(1)
    );

    // Oldest hold
    assert_eq!(
        doc["engine"]["oldest_hold"]["item"],
        serde_json::json!(s_held.id)
    );
    assert_eq!(
        doc["engine"]["oldest_hold"]["reason"],
        serde_json::json!("owner_decision")
    );
    assert_eq!(
        doc["engine"]["oldest_hold"]["age_secs"],
        serde_json::json!(200)
    );

    // Host CPU busy % (delta of /proc/stat) and paging rates (swapin & swapout)
    assert!((doc["cpu"]["busy_pct"].as_f64().unwrap() - 55.0).abs() < 1e-6);
    assert_eq!(doc["memory"]["swapin_per_s"], serde_json::json!(256.0));
    assert_eq!(doc["memory"]["swapout_per_s"], serde_json::json!(512.0));
    assert_eq!(doc["memory"]["swapin_mib_per_s"], serde_json::json!(1.0));
    assert_eq!(doc["memory"]["swapout_mib_per_s"], serde_json::json!(2.0));

    // Also verify human one-screen text output includes every required section!
    // (Re-seed cache at now - 10 first so text invocation computes the same delta.)
    h.set_proc_stat(100, 0, 50, 850, 0, 0, 0, 0, 1000, 10, 2, 0);
    h.set_vmstat(1000, 2000);
    let _ = std::process::Command::new(bin)
        .args(["status", "--json"])
        .arg("--state-dir")
        .arg(&h.state_dir)
        .arg("--ledger-dir")
        .arg(&h.ledger_dir)
        .arg("--proc-root")
        .arg(&h.proc_root)
        .arg("--cgroup-root")
        .arg(&h.cgroup_root)
        .arg("--now-epoch")
        .arg((now - 10).to_string())
        .output()
        .expect("reseed");
    h.set_proc_stat(500, 0, 200, 1200, 100, 0, 0, 0, 2000, 30, 4, 1);
    h.set_vmstat(3560, 7120);

    let text_out = std::process::Command::new(bin)
        .args(["status"])
        .arg("--state-dir")
        .arg(&h.state_dir)
        .arg("--ledger-dir")
        .arg(&h.ledger_dir)
        .arg("--proc-root")
        .arg(&h.proc_root)
        .arg("--cgroup-root")
        .arg(&h.cgroup_root)
        .arg("--now-epoch")
        .arg(now.to_string())
        .output()
        .expect("status text");
    assert_eq!(text_out.status.code(), Some(0));
    let text = String::from_utf8_lossy(&text_out.stdout);
    assert!(text.contains("memory: free 16.0 GiB"), "{text}");
    assert!(text.contains("swapin 256/s, swapout 512/s"), "{text}");
    assert!(text.contains("cpu: busy 55.0%"), "{text}");
    assert!(
        text.contains("items: waiting 1, ready 0, running 0, held 1, terminal 4"),
        "{text}"
    );
    assert!(
        text.contains("landed/h: 1h 2.0 (2), 6h 0.5 (3), 24h 0.2 (4)"),
        "{text}"
    );
    assert!(
        text.contains("unfinished by reason: held:owner_decision=1, waiting:prerequisite=1"),
        "{text}"
    );
    assert!(text.contains("oldest hold:"), "{text}");
    assert!(text.contains("owner_decision, age 200s"), "{text}");
}

/// 8. Smaller job starts immediately when a larger ready job cannot fit, and TOML config
///    validation rejects malformed executor definitions.
#[test]
fn smaller_job_runs_while_large_job_is_held_and_config_validates() {
    assert!(ExecutorConfig::from_toml_str("[executors.bogus]\ncommand = [\"x\"]\n").is_err());
    assert!(ExecutorConfig::from_toml_str("[executors.attempt]\ncommand = []\n").is_err());
    assert!(
        ExecutorConfig::from_toml_str(
            "[executors.attempt]\ncommand = [\"x\"]\n[executors.attempt.exit_codes]\n\"0\" = \"nonsense\"\n"
        )
        .is_err()
    );

    let h = Harness::new("smaller-fits");
    // 6 GiB free - 4 GiB floor = 2 GiB available:
    // - `attempt` needs 3 GiB -> MUST be held on `memory`
    // - `review` needs 1 GiB -> MUST run and finish immediately!
    h.set_mem_available_gib(6);

    let ledger = h.ledger();
    // Slice 1: already has a passed attempt -> Review is Ready (1 GiB)!
    let s1 = ledger
        .add_slice(
            "org/r1",
            "already-built",
            None,
            None,
            &[],
            Some("b0"),
            None,
            CLASS,
            1000,
        )
        .expect("s1");
    let att1 = ledger.commission_attempt(&s1.id, 1001).expect("att1");
    let res = ledger
        .record_outcome(
            &att1.id,
            Outcome::Passed {
                builder_session: None,
                base_commit: None,
                commit_id: "tip1".into(),
                commit_ref: "refs/cida/attempts/att1".into(),
                builder: Some("b".into()),
                builder_maker: Some("maker-a".into()),
                peak_kib: None,
            },
            1002,
        )
        .expect("pass att1");
    let rev_id = res.created[0].id.clone();

    // Slice 2: Ready Attempt needing 3 GiB (too large for 2 GiB room).
    let s2 = ledger
        .add_slice(
            "org/r2",
            "too-big",
            None,
            None,
            &[],
            Some("b0"),
            None,
            CLASS,
            1003,
        )
        .expect("s2");
    let att2 = ledger.commission_attempt(&s2.id, 1004).expect("att2");

    let att_script = h.write_script("a.sh", "#!/usr/bin/env bash\nexit 0\n");
    // Review executor tries same maker on attempt 1 (rejected by ledger -> Invalid -> fresh review),
    // then independent maker on review 2 -> Land!
    let marker = h.root.join("rev_first_done");
    let rev_script = h.write_script(
        "r.sh",
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
if [ ! -f "{m}" ]; then
  touch "{m}"
  cat > "$CIDA_RESULT_FILE" <<EOF
{{"outcome":"land","reviewer":"bad","reviewer_maker":"maker-a","reviewed_base":"$CIDA_ITEM_BASE_COMMIT","reviewed_tip":"$CIDA_ITEM_TIP_COMMIT"}}
EOF
else
  cat > "$CIDA_RESULT_FILE" <<EOF
{{"outcome":"land","reviewer":"good","reviewer_maker":"maker-b","reviewed_base":"$CIDA_ITEM_BASE_COMMIT","reviewed_tip":"$CIDA_ITEM_TIP_COMMIT"}}
EOF
fi
"#,
            m = marker.display()
        ),
    );

    let toml = format!(
        r#"
[defaults]
headroom_floor_mib = 4096
retry_wait_secs = 0
tick_ms = 50
[executors.attempt]
zones = ["private"]
command = ["{}"]
allowance_mib = 3072
[executors.review]
zones = ["private"]
command = ["{}"]
allowance_mib = 1024
"#,
        att_script.display(),
        rev_script.display()
    );
    let cfg = ExecutorConfig::from_toml_str(&toml).expect("parse");
    let mut opts = h.base_opts(cfg);
    // The machine's order: another caller's 8 GiB job waits ahead and does not fit.
    let dir = h.root.join("seats");
    fs::create_dir_all(&dir).expect("seats");
    opts.admit_settings.seats.dir = Some(dir.clone());
    let big = seats::take(&dir, "big", seats::PRIO_QUEUE, "other", 8 << 20, 0).expect("seat");
    opts.until_idle = false;
    opts.max_ticks = Some(NET_TICKS);
    let mut disp = Dispatcher::new(opts);
    let stats = run_to(&mut disp, || {
        let snap = ledger.snapshot().expect("snap");
        snap.items.values().any(|it| it.kind == ItemKind::Check)
    });
    assert_eq!(
        stats.completed, 2,
        "both small reviews should run: {stats:?}"
    );

    // First review was turned into Invalid by same-maker guard, second landed into a Check!
    let r1 = ledger.get(&rev_id).expect("get").expect("exists");
    assert!(
        matches!(r1.outcome, Some(Outcome::Invalid { .. })),
        "{r1:?}"
    );
    let snap = ledger.snapshot().expect("snap");
    assert!(
        snap.items.values().any(|it| it.kind == ItemKind::Check),
        "independent second review must create Check"
    );

    // Meanwhile the 3 GiB attempt stayed Ready and held on `memory`.
    let a2 = ledger.get(&att2.id).expect("get").expect("exists");
    assert_eq!(a2.state, ItemState::Ready);
    let holds = load_active_holds(&h.state_dir);
    assert!(holds
        .iter()
        .any(|e| e.item == att2.id && e.reason == "memory"));

    // Both reviews passed the job that does not fit. The first started while nothing ran, which is
    // not counted; the second beside it.
    assert_eq!(seats::passes(&dir, "big"), 1);
    // The jobs that ended with 0 left their run time for their kind.
    let times = fs::read_to_string(dir.join("durations.json")).expect("durations");
    assert!(times.contains("\"review\":["), "{times}");
    // The held attempt keeps a waiting place, which asks for its peak and the headroom floor.
    let places: Vec<_> = seats::scan(&dir)
        .expect("scan")
        .into_iter()
        .filter(|seat| seat.place.id != "big")
        .collect();
    assert_eq!(places.len(), 1, "{places:?}");
    assert_eq!(places[0].class, "attempt");
    assert_eq!(places[0].since, None);
    assert_eq!(places[0].place.prio, seats::PRIO_NORMAL);
    assert_eq!(
        (places[0].peak_kib, places[0].needs_kib),
        (3 << 20, 7 << 20)
    );
    drop((disp, big));
    assert!(seats::scan(&dir).expect("scan").is_empty());
}

/// `{config_dir}` names the directory of the loaded executors file.
#[test]
fn executors_file_expands_config_dir() {
    let h = Harness::new("config-dir");
    let toml = h.root.join("executors.toml");
    fs::write(
        &toml,
        "[executors.check]\nzones = [\"private\"]\ncommand = [\"bash\", \"{config_dir}/check.sh\"]\n",
    )
    .expect("write toml");
    let cfg = ExecutorConfig::load(&toml).expect("load");
    let cmd = &cfg.executor_for(ItemKind::Check).expect("check").command;
    assert_eq!(cmd[1], format!("{}/check.sh", h.root.display()));
}

/// A verdict file left behind by an earlier dispatcher (or written late by a job it orphaned)
/// is never read as the verdict of a new job.
#[test]
fn stale_result_file_is_not_read_as_a_new_jobs_verdict() {
    let h = Harness::new("stale-result");
    let ledger = h.ledger();
    let slice = ledger
        .add_slice("org/r", "s", None, None, &[], Some("b0"), None, CLASS, 1000)
        .expect("slice");
    let att = ledger.commission_attempt(&slice.id, 1001).expect("att");

    let results = h.state_dir.join("results");
    fs::create_dir_all(&results).expect("results dir");
    let stale = r#"{"outcome":"passed","commit_id":"stale","builder_maker":"m"}"#;
    fs::write(results.join(format!("{}.1.json", att.id)), stale).expect("stale");
    fs::write(
        results.join(format!("{}.{}.1.json", att.id, std::process::id())),
        stale,
    )
    .expect("stale same pid");

    let script = h.write_script("silent_fail.sh", "#!/usr/bin/env bash\nexit 1\n");
    let cfg = ExecutorConfig::from_toml_str(&format!(
        "[executors.attempt]\nzones = [\"private\"]\ncommand = [\"{}\"]\n",
        script.display()
    ))
    .expect("toml");
    let mut opts = h.base_opts(cfg);
    opts.until_idle = false;
    opts.max_ticks = Some(NET_TICKS);
    run_to(&mut Dispatcher::new(opts), || {
        let done = ledger.get(&att.id).expect("get").expect("att");
        done.outcome.is_some()
    });

    let done = ledger.get(&att.id).expect("get").expect("att");
    assert!(
        matches!(done.outcome, Some(Outcome::Failed { .. })),
        "{:?}",
        done.outcome
    );
}

fn marking_attempt(h: &Harness) -> (ExecutorConfig, PathBuf, String) {
    let marker = h.root.join("ran");
    let script = h.write_script(
        "mark.sh",
        &format!(
            "#!/usr/bin/env bash\ntouch '{}'\necho '{{\"outcome\":\"failed\",\"class\":\"build\",\"reason\":\"x\"}}' > \"$CIDA_RESULT_FILE\"\n",
            marker.display()
        ),
    );
    let cfg = ExecutorConfig::from_toml_str(&format!(
        "[defaults]\nrepair_rounds_max = 1\n[executors.attempt]\nzones = [\"private\"]\ncommand = [\"{}\"]\n",
        script.display()
    ))
    .expect("config");
    let slice = h
        .ledger()
        .add_slice("org/repo", "s", None, None, &[], None, None, CLASS, 1000)
        .expect("slice");
    (cfg, marker, slice.id)
}

#[test]
fn an_unreadable_pressure_counter_starts_nothing_until_it_can_be_read() {
    let h = Harness::new("unknown-pressure");
    let (cfg, marker, _) = marking_attempt(&h);
    for (file, content) in [
        ("vmstat", "pswpin 0\n"),
        (
            "pressure/memory",
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        ),
    ] {
        fs::write(h.proc_root.join(file), content).expect("break");
        let mut opts = h.base_opts(cfg.clone());
        opts.max_ticks = Some(4);
        Dispatcher::new(opts).run().expect("run");
        assert!(!marker.exists(), "{file}: started blind");
        h.set_vmstat(0, 0);
        h.set_pressure(0.0, 0.0, 0);
    }
    Dispatcher::new(h.base_opts(cfg)).run().expect("run");
    assert!(marker.exists());
}

#[test]
fn a_lease_the_dispatcher_runs_nothing_for_does_not_stay() {
    let h = Harness::new("lost-lease");
    let (cfg, marker, slice) = marking_attempt(&h);
    let ledger = h.ledger();
    let attempt = ledger.commission_attempt(&slice, 1001).expect("attempt");
    let now = cida::admit::reservations::now_epoch();
    ledger
        .acquire_lease(
            &attempt.id,
            "test-dispatch:99",
            std::process::id(),
            3600,
            now,
        )
        .expect("lease");
    let mut opts = h.base_opts(cfg);
    opts.max_ticks = Some(NET_TICKS);
    Dispatcher::new(opts).run().expect("run");
    let after = ledger.get(&attempt.id).expect("get").expect("attempt");
    assert_ne!(after.state, ItemState::Running, "{after:?}");
    // The lost run used the one repair round there is, or the item was run again.
    assert!(
        marker.exists() || after.state != ItemState::Ready,
        "{after:?}"
    );
}

#[test]
fn a_kept_question_without_an_answer_is_asked_again_and_drops_nothing() {
    let h = Harness::new("kept-unknown");
    let runs = h.root.join("runs");
    let asked = h.root.join("asked");
    let attempt = h.write_script(
        "pass.sh",
        &format!(
            "#!/usr/bin/env bash\necho x >> '{}'\necho '{{\"outcome\":\"passed\",\"commit_id\":\"c1\",\"commit_ref\":\"refs/c1\",\"builder\":\"sh\",\"builder_maker\":\"m\"}}' > \"$CIDA_RESULT_FILE\"\n",
            runs.display()
        ),
    );
    // No answer twice, then yes.
    let kept = h.write_script(
        "kept.sh",
        &format!(
            "#!/usr/bin/env bash\necho x >> '{a}'\n[ \"$(wc -l < '{a}')\" -gt 2 ] || exit 2\n",
            a = asked.display()
        ),
    );
    let cfg = ExecutorConfig::from_toml_str(&format!(
        "[executors.attempt]\nzones = [\"private\"]\ncommand = [\"{}\"]\nkept = [\"{}\"]\n",
        attempt.display(),
        kept.display()
    ))
    .expect("config");
    h.ledger()
        .add_slice("org/repo", "s", None, None, &[], None, None, CLASS, 1000)
        .expect("slice");
    let mut opts = h.base_opts(cfg);
    opts.max_ticks = Some(NET_TICKS);
    Dispatcher::new(opts).run().expect("run");
    assert_eq!(fs::read_to_string(&runs).expect("runs"), "x\n");
    assert_eq!(fs::read_to_string(&asked).expect("asked"), "x\nx\nx\n");
    let attempts = h
        .ledger()
        .list(None, Some(ItemKind::Attempt), None, None)
        .expect("list");
    assert!(
        matches!(attempts[0].outcome, Some(Outcome::Passed { .. })),
        "{attempts:?}"
    );
}

#[test]
fn a_result_written_before_the_limit_struck_counts() {
    let h = Harness::new("late-cleanup");
    let attempt = h.write_script(
        "slow.sh",
        "#!/usr/bin/env bash\necho '{\"outcome\":\"passed\",\"commit_id\":\"c1\",\"builder\":\"sh\",\"builder_maker\":\"m\"}' > \"$CIDA_RESULT_FILE\"\nsleep 6\n",
    );
    let cfg = ExecutorConfig::from_toml_str(&format!(
        "[executors.attempt]\nzones = [\"private\"]\ncommand = [\"{}\"]\ntimeout_secs = 1\n",
        attempt.display()
    ))
    .expect("config");
    h.ledger()
        .add_slice("org/repo", "s", None, None, &[], None, None, CLASS, 1000)
        .expect("slice");
    Dispatcher::new(h.base_opts(cfg)).run().expect("run");
    let attempts = h
        .ledger()
        .list(None, Some(ItemKind::Attempt), None, None)
        .expect("list");
    assert!(
        matches!(attempts[0].outcome, Some(Outcome::Passed { .. })),
        "{attempts:?}"
    );
}

/// A passed attempt of one slice, so that a review is ready, and a fresh attempt of another.
fn a_review_and_an_attempt(h: &Harness) {
    let ledger = h.ledger();
    let s1 = ledger
        .add_slice(
            "org/r1",
            "reviewed",
            None,
            None,
            &[],
            Some("b0"),
            None,
            CLASS,
            1000,
        )
        .expect("s1");
    let att1 = ledger.commission_attempt(&s1.id, 1001).expect("att1");
    ledger
        .record_outcome(
            &att1.id,
            Outcome::Passed {
                builder_session: None,
                base_commit: None,
                commit_id: "tip1".into(),
                commit_ref: "refs/cida/attempts/att1".into(),
                builder: Some("b".into()),
                builder_maker: Some("maker-a".into()),
                peak_kib: None,
            },
            1002,
        )
        .expect("outcome");
    let s2 = ledger
        .add_slice(
            "org/r2",
            "big",
            None,
            None,
            &[],
            Some("b0"),
            None,
            CLASS,
            1003,
        )
        .expect("s2");
    ledger.commission_attempt(&s2.id, 1004).expect("att2");
}

#[test]
fn a_jobs_own_run_is_never_covered_by_the_seat_of_another_job() {
    // The same with the job's environment cleared: then only the process tree names its run.
    for clear in ["", "env -u CIDA_ADMIT_HELD "] {
        let h = Harness::new(if clear.is_empty() { "named" } else { "cleared" });
        h.set_mem_available_gib(10);
        a_review_and_an_attempt(&h);
        let dir = h.root.join("seats");
        fs::create_dir_all(&dir).expect("seats");
        let root = h.root.display();
        let attempt = h.write_script(
            "a.sh",
            &format!("#!/usr/bin/env bash\ntouch {root}/att-runs; for i in $(seq 1200); do [ -e {root}/said ] && break; sleep 0.05; done; exit 0\n"),
        );
        // 10 GiB: the attempt holds 5, the review 1. Its own work asks for 4.5 more than it holds
        // beside the attempt's 5: covered by the attempt's seat it would start unreserved.
        let review = h.write_script(
            "r.sh",
            &format!(
                "#!/usr/bin/env bash\nfor i in $(seq 1200); do [ -e {root}/att-runs ] && break; sleep 0.05; done\n{clear}{} admit run --class nested --peak-mib 5632 --refault-window-ms 0 --systemctl false --proc-root {root}/proc --cgroup-root {root}/cgroup --state-dir {root}/state-x --shared-dir {root}/seats -- true > {root}/out 2>&1; echo \"exit $?\" >> {root}/out; touch {root}/said\nexit 1\n",
                env!("CARGO_BIN_EXE_cida"),
            ),
        );
        let toml = format!(
            "[defaults]\nheadroom_floor_mib = 4096\nretry_wait_secs = 100\ntick_ms = 50\n[executors.attempt]\nzones = [\"private\"]\ncommand = [\"{}\"]\nallowance_mib = 5120\n[executors.review]\nzones = [\"private\"]\ncommand = [\"{}\"]\nallowance_mib = 1024\n",
            attempt.display(),
            review.display()
        );
        let mut opts = h.base_opts(ExecutorConfig::from_toml_str(&toml).expect("parse"));
        opts.admit_settings.seats.dir = Some(dir.clone());
        opts.until_idle = false;
        opts.max_ticks = Some(NET_TICKS);
        run_to(&mut Dispatcher::new(opts), || h.root.join("said").exists());
        let said = fs::read_to_string(h.root.join("out")).expect("out");
        assert!(said.contains("exit 3"), "{clear}: {said}");
    }
}

#[test]
fn waiting_places_are_given_up_while_the_ledger_takes_nothing() {
    let h = Harness::new("behind");
    h.set_mem_available_gib(8);
    a_review_and_an_attempt(&h);
    let dir = h.root.join("seats");
    fs::create_dir_all(&dir).expect("seats");
    let ledger_dir = h.ledger_dir.display();
    let attempt = h.write_script("a.sh", "#!/usr/bin/env bash\nexit 0\n");
    let shut = h.root.join("shut");
    let review = h.write_script(
        "r.sh",
        &format!("#!/usr/bin/env bash\nsleep 0.5; find {ledger_dir} -type d -exec chmod 555 {{}} +; find {ledger_dir} -type f -exec chmod 444 {{}} +; touch {}\nexit 1\n", shut.display()),
    );
    let toml = format!(
        "[defaults]\nheadroom_floor_mib = 4096\nretry_wait_secs = 100\nstop_wait_secs = 0\ntick_ms = 50\n[executors.attempt]\nzones = [\"private\"]\ncommand = [\"{}\"]\nallowance_mib = 5120\n[executors.review]\nzones = [\"private\"]\ncommand = [\"{}\"]\nallowance_mib = 1024\n",
        attempt.display(),
        review.display()
    );
    let mut opts = h.base_opts(ExecutorConfig::from_toml_str(&toml).expect("parse"));
    opts.admit_settings.seats.dir = Some(dir.clone());
    opts.until_idle = false;
    opts.max_ticks = Some(NET_TICKS);
    // The seats as they were last seen while the dispatcher ran with its ledger shut.
    let seen = std::sync::Mutex::new(None);
    run_to(&mut Dispatcher::new(opts), || {
        if !shut.exists() {
            return false;
        }
        let seats = seats::scan(&dir).expect("scan");
        let given_up = seats.iter().all(|seat| seat.since.is_some());
        *seen.lock().expect("seen") = Some(seats);
        given_up
    });
    let seen = seen
        .into_inner()
        .expect("seen")
        .expect("the ledger was shut");
    let _ = std::process::Command::new("chmod")
        .args(["-R", "u+rwX"])
        .arg(&h.ledger_dir)
        .status();
    assert!(seen.iter().all(|seat| seat.since.is_some()), "{seen:?}");
}
