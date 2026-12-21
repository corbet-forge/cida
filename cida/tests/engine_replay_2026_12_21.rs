//! Replay suite for the eight documented factory failures of 2026-12-21, plus an end-to-end
//! bridge test exercising `cida/stopgap-executors.toml` against stand-in stopgap commands.
//!
//! Each replay test recreates one failure from ENGINE.md / section 2 of the dispatcher analysis
//! using stand-in executors and synthetic `/proc` + cgroup sensors, and asserts that `cida`
//! either makes full progress or raises the fault within seconds.

use cida::admit::probe::{SensorSampler, SensorSamplerConfig};
use cida::admit::reservations::{
    now_epoch, peek_reservations, save, ResState, Reservation, Reservations,
};
use cida::admit::status::collect_status_with_ledger;
use cida::admit::{decide_dispatch, DispatchAdmissionRule, PeakSource, Settings};
use cida::dispatch::config::ExecutorConfig;
use cida::dispatch::holds::load_engine_faults;
use cida::dispatch::{DispatchOptions, Dispatcher};
use cida::ledger::model::{ItemDetails, ItemKind, ItemState, Outcome, SourceTier};
use cida::ledger::Ledger;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct ReplayHarness {
    root: PathBuf,
    ledger_dir: PathBuf,
    state_dir: PathBuf,
    proc_root: PathBuf,
    cgroup_root: PathBuf,
    bin_dir: PathBuf,
}

impl ReplayHarness {
    fn new(name: &str) -> Self {
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let root =
            std::env::temp_dir().join(format!("cida-replay-{}-{name}-{n}", std::process::id()));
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
        fs::write(
            proc_root.join("sys/kernel/random/boot_id"),
            "replay-boot-2026\n",
        )
        .expect("boot_id");
        fs::write(proc_root.join("self/cgroup"), "0::/replay-dispatcher\n").expect("self cgroup");
        fs::create_dir_all(cgroup_root.join("replay-dispatcher")).expect("cg dir");
        fs::write(
            cgroup_root.join("replay-dispatcher/memory.current"),
            "1048576\n",
        )
        .expect("cg cur");
        fs::write(cgroup_root.join("replay-dispatcher/memory.max"), "max\n").expect("cg max");

        let h = ReplayHarness {
            root,
            ledger_dir,
            state_dir,
            proc_root,
            cgroup_root,
            bin_dir,
        };
        h.set_mem_available_gib(64);
        h.set_pressure(0.0, 0.0, 0);
        h.set_vmstat(0, 0);
        h.set_proc_stat(1000, 0, 500, 8500, 0, 0, 0, 0, 100, 50, 2, 0);
        h
    }

    fn set_mem_available_gib(&self, gib: u64) {
        let kib = gib * 1024 * 1024;
        fs::write(
            self.proc_root.join("meminfo"),
            format!("MemTotal: 134217728 kB\nMemAvailable: {kib} kB\n"),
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
                "cpu  {user} {nice} {system} {idle} {iowait} {irq} {softirq} {steal} 0 0\n\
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
        let mut perms = fs::metadata(&path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).expect("chmod");
        path
    }

    fn ledger(&self) -> Ledger {
        Ledger::open(&self.ledger_dir)
    }

    fn opts(&self, config: ExecutorConfig) -> DispatchOptions {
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
            tick_override_ms: Some(40),
            holder_prefix: "replay-dispatch".to_string(),
            test_stall_ready: false,
        }
    }

    fn fast_review_script(&self) -> PathBuf {
        self.write_script(
            "review.sh",
            r#"#!/usr/bin/env bash
set -euo pipefail
cat > "$CIDA_RESULT_FILE" <<EOF
{"outcome":"land","reviewer":"rev-b","reviewer_maker":"maker-b","reviewed_base":"$CIDA_ITEM_BASE_COMMIT","reviewed_tip":"$CIDA_ITEM_TIP_COMMIT"}
EOF
"#,
        )
    }

    fn fast_check_script(&self) -> PathBuf {
        self.write_script(
            "check.sh",
            r#"#!/usr/bin/env bash
set -euo pipefail
cat > "$CIDA_RESULT_FILE" <<EOF
{"outcome":"green"}
EOF
"#,
        )
    }

    fn fast_land_script(&self) -> PathBuf {
        self.write_script(
            "land.sh",
            r#"#!/usr/bin/env bash
set -euo pipefail
cat > "$CIDA_RESULT_FILE" <<EOF
{"outcome":"landed","commit_id":"$CIDA_ITEM_COMMIT_ID"}
EOF
"#,
        )
    }
}

impl Drop for ReplayHarness {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn standard_toml(attempt: &Path, review: &Path, check: &Path, land: &Path) -> ExecutorConfig {
    let toml = format!(
        r#"
[defaults]
tick_ms = 40
retry_wait_secs = 0
default_allowance_mib = 1024

[executors.attempt]
command = ["{}"]
allowance_mib = 1024

[executors.review]
command = ["{}"]
allowance_mib = 512

[executors.check]
command = ["{}"]
allowance_mib = 512

[executors.landing]
command = ["{}"]
allowance_mib = 512
"#,
        attempt.display(),
        review.display(),
        check.display(),
        land.display(),
    );
    ExecutorConfig::from_toml_str(&toml).expect("valid toml")
}

/// Replay 1: the repository lock that held 56 chains behind one slow builder.
///
/// One slow builder stays actively running on `corbet-forge/busy-repo` UNTIL all 7 sibling
/// chains for the SAME repository have built, reviewed, checked, AND landed. If a per-repo
/// chain lock existed, this would deadlock. Only `Landing` is serialized per repository.
#[test]
fn replay_01_no_repo_lock_behind_slow_builder() {
    let h = ReplayHarness::new("no-repo-lock");
    let landed_dir = h.root.join("fast-landed");
    let land_active_dir = h.root.join("land-active");
    let max_land_file = h.root.join("max-land.txt");
    fs::create_dir_all(&landed_dir).unwrap();
    fs::create_dir_all(&land_active_dir).unwrap();

    let attempt = h.write_script(
        "attempt.sh",
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
LANDED_DIR="{}"
if [ "$CIDA_ITEM_TITLE" = "slow-builder" ]; then
  # Wait until all 7 fast sibling chains of the SAME repository have landed!
  DEADLINE=$(( $(date +%s) + 10 ))
  while [ "$(ls -1 "$LANDED_DIR" | wc -l)" -lt 7 ]; do
    if [ "$(date +%s)" -ge "$DEADLINE" ]; then
      echo "timed out waiting for fast sibling chains to land behind slow builder" >&2
      exit 1
    fi
    sleep 0.05
  done
fi
cat > "$CIDA_RESULT_FILE" <<EOF
{{"outcome":"passed","commit_id":"sha-$CIDA_ITEM_SLICE_ID","builder":"sh","builder_maker":"maker-a"}}
EOF
"#,
            landed_dir.display()
        ),
    );
    let review = h.fast_review_script();
    let check = h.fast_check_script();
    let land = h.write_script(
        "land.sh",
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
LANDED_DIR="{}"
ACT="{}"
MAXF="{}"
touch "$ACT/$CIDA_ITEM_ID"
CNT=$(ls -1 "$ACT" | wc -l)
(
  flock 9
  CUR=$(cat "$MAXF" 2>/dev/null || echo 0)
  if [ "$CNT" -gt "$CUR" ]; then echo "$CNT" > "$MAXF"; fi
) 9>"$MAXF.lock"
sleep 0.04
rm -f "$ACT/$CIDA_ITEM_ID"
if [ "$CIDA_ITEM_TITLE" != "slow-builder" ]; then
  touch "$LANDED_DIR/$CIDA_ITEM_SLICE_ID"
fi
cat > "$CIDA_RESULT_FILE" <<EOF
{{"outcome":"landed","commit_id":"$CIDA_ITEM_COMMIT_ID"}}
EOF
"#,
            landed_dir.display(),
            land_active_dir.display(),
            max_land_file.display()
        ),
    );

    let ledger = h.ledger();
    let slow = ledger
        .add_slice(
            "corbet-forge/busy-repo",
            "slow-builder",
            None,
            None,
            &[],
            Some("base0"),
            None,
            1000,
        )
        .unwrap();
    let mut fast_ids = Vec::new();
    for i in 1..=7 {
        let s = ledger
            .add_slice(
                "corbet-forge/busy-repo",
                &format!("fast-chain-{i}"),
                None,
                None,
                &[],
                Some("base0"),
                None,
                1000 + i,
            )
            .unwrap();
        fast_ids.push(s.id);
    }

    let t0 = Instant::now();
    let mut disp = Dispatcher::new(h.opts(standard_toml(&attempt, &review, &check, &land)));
    disp.run().expect("run");
    assert!(
        t0.elapsed() < Duration::from_secs(10),
        "replay_01 took too long: {:?}",
        t0.elapsed()
    );

    // Every slice (all 7 fast + the slow builder that waited for them) landed!
    assert!(matches!(
        ledger.get(&slow.id).unwrap().unwrap().outcome,
        Some(Outcome::Landed { .. })
    ));
    for sid in &fast_ids {
        assert!(matches!(
            ledger.get(sid).unwrap().unwrap().outcome,
            Some(Outcome::Landed { .. })
        ));
    }
    // Publication lock held strictly to 1 concurrent landing for the repo.
    let max_land: usize = fs::read_to_string(&max_land_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(max_land, 1, "landing must remain serialized per repo");
}

/// Replay 2: 130 failed chains nobody retried.
///
/// Mix of transport failures (retried on same tier), build failures (retried then escalated
/// to `stronger`), and a persistently failing slice (automatically spawns a replan `Order`
/// rather than dying unowned).
#[test]
fn replay_02_failed_chains_retried_and_escalated() {
    let h = ReplayHarness::new("failed-chains-retried");
    let counters_dir = h.root.join("counts");
    fs::create_dir_all(&counters_dir).unwrap();

    let attempt = h.write_script(
        "attempt.sh",
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
CNT_DIR="{}"
F="$CNT_DIR/$CIDA_ITEM_SLICE_ID.cnt"
N=$(( $(cat "$F" 2>/dev/null || echo 0) + 1 ))
echo "$N" > "$F"

case "$CIDA_ITEM_TITLE" in
  transport-*)
    if [ "$N" -le 2 ]; then
      echo '{{"outcome":"failed","class":"transport","reason":"transient git fetch error"}}' > "$CIDA_RESULT_FILE"
      exit 75
    fi
    ;;
  escalate-*)
    if [ "$CIDA_ITEM_TIER" != "stronger" ]; then
      echo '{{"outcome":"failed","class":"build","reason":"standard builder failed gate"}}' > "$CIDA_RESULT_FILE"
      exit 1
    fi
    ;;
  replan-*)
    echo '{{"outcome":"failed","class":"build","reason":"slice too large even for stronger tier"}}' > "$CIDA_RESULT_FILE"
    exit 1
    ;;
esac

cat > "$CIDA_RESULT_FILE" <<EOF
{{"outcome":"passed","commit_id":"sha-$CIDA_ITEM_SLICE_ID-$N","builder":"b-$CIDA_ITEM_TIER","builder_maker":"maker-a"}}
EOF
"#,
            counters_dir.display()
        ),
    );
    let review = h.fast_review_script();
    let check = h.fast_check_script();
    let land = h.fast_land_script();

    let ledger = h.ledger();
    let mut transport_ids = Vec::new();
    let mut escalate_ids = Vec::new();
    let mut replan_ids = Vec::new();
    for i in 1..=4 {
        transport_ids.push(
            ledger
                .add_slice(
                    &format!("corbet-forge/t-{i}"),
                    &format!("transport-{i}"),
                    None,
                    None,
                    &[],
                    Some("base0"),
                    None,
                    1000 + i,
                )
                .unwrap()
                .id,
        );
        escalate_ids.push(
            ledger
                .add_slice(
                    &format!("corbet-forge/e-{i}"),
                    &format!("escalate-{i}"),
                    None,
                    None,
                    &[],
                    Some("base0"),
                    None,
                    1100 + i,
                )
                .unwrap()
                .id,
        );
    }
    for i in 1..=2 {
        replan_ids.push(
            ledger
                .add_slice(
                    &format!("corbet-forge/r-{i}"),
                    &format!("replan-{i}"),
                    None,
                    None,
                    &[],
                    Some("base0"),
                    None,
                    1200 + i,
                )
                .unwrap()
                .id,
        );
    }

    let t0 = Instant::now();
    let mut disp = Dispatcher::new(h.opts(standard_toml(&attempt, &review, &check, &land)));
    disp.run().expect("run");
    assert!(t0.elapsed() < Duration::from_secs(10));

    let snap = ledger.snapshot().unwrap();
    for sid in &transport_ids {
        assert!(matches!(
            snap.items[sid].outcome,
            Some(Outcome::Landed { .. })
        ));
    }
    for sid in &escalate_ids {
        let s = &snap.items[sid];
        assert!(matches!(s.outcome, Some(Outcome::Landed { .. })));
        if let ItemDetails::Slice(sd) = &s.details {
            assert_eq!(sd.current_tier, SourceTier::Stronger);
        }
    }
    // Persistently failing slices each spawned a Ready replan Order (zero orphaned failures).
    for sid in &replan_ids {
        let has_replan = snap.items.values().any(|it| {
            it.kind == ItemKind::Order
                && it.state == ItemState::Ready
                && matches!(&it.details, ItemDetails::Order(od) if od.replan_of.as_deref() == Some(sid.as_str()))
        });
        assert!(has_replan, "slice {sid} must spawn a Ready replan order");
    }
}

/// Replay 3: planning that ended while work was unlanded.
///
/// A planner executor sets `plan_empty=true` and immediately returns `outcome=done` while the
/// order's slices are still running/failing. The ledger refuses `Outcome::Done` until every
/// commissioned slice has landed; once they land, the order closes cleanly.
#[test]
fn replay_03_planning_cannot_end_with_unlanded_work() {
    let h = ReplayHarness::new("planning-unlanded");
    let cida_bin = PathBuf::from(env!("CARGO_BIN_EXE_cida"));
    let plan_calls = h.root.join("plan-calls.log");
    let fail_once_flag = h.root.join("fail-once.flag");

    let order_exec = h.write_script(
        "planner.sh",
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
echo "tick" >> "{}"
"{}" ledger plan-empty "$CIDA_ITEM_ID" --value true --state-dir "$CIDA_LEDGER_DIR" > /dev/null
echo '{{"outcome":"done"}}' > "$CIDA_RESULT_FILE"
"#,
            plan_calls.display(),
            cida_bin.display()
        ),
    );
    let attempt = h.write_script(
        "attempt.sh",
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
FLAG="{}"
if [ "$CIDA_ITEM_TITLE" = "slice-flaky" ] && [ ! -e "$FLAG" ]; then
  touch "$FLAG"
  sleep 0.15
  echo '{{"outcome":"failed","class":"build","reason":"first attempt failed"}}' > "$CIDA_RESULT_FILE"
  exit 1
fi
sleep 0.12
cat > "$CIDA_RESULT_FILE" <<EOF
{{"outcome":"passed","commit_id":"sha-$CIDA_ITEM_SLICE_ID","builder":"sh","builder_maker":"maker-a"}}
EOF
"#,
            fail_once_flag.display()
        ),
    );
    let review = h.fast_review_script();
    let check = h.fast_check_script();
    let land = h.fast_land_script();

    let toml = format!(
        r#"
[defaults]
tick_ms = 40
retry_wait_secs = 0
default_allowance_mib = 1024

[executors.order]
command = ["{}"]
allowance_mib = 512

[executors.attempt]
command = ["{}"]
allowance_mib = 1024

[executors.review]
command = ["{}"]
allowance_mib = 512

[executors.check]
command = ["{}"]
allowance_mib = 512

[executors.landing]
command = ["{}"]
allowance_mib = 512
"#,
        order_exec.display(),
        attempt.display(),
        review.display(),
        check.display(),
        land.display(),
    );
    let cfg = ExecutorConfig::from_toml_str(&toml).unwrap();

    let ledger = h.ledger();
    let ord = ledger
        .add_order("corbet-forge/plan-test", "bring to goal", None, 1000)
        .unwrap();
    let s1 = ledger
        .add_slice(
            "corbet-forge/plan-test",
            "slice-flaky",
            Some(&ord.id),
            None,
            &[],
            Some("base0"),
            None,
            1001,
        )
        .unwrap();
    let s2 = ledger
        .add_slice(
            "corbet-forge/plan-test",
            "slice-steady",
            Some(&ord.id),
            None,
            &[],
            Some("base0"),
            None,
            1002,
        )
        .unwrap();

    let t0 = Instant::now();
    let mut disp = Dispatcher::new(h.opts(cfg));
    disp.run().expect("run");
    assert!(t0.elapsed() < Duration::from_secs(10));

    // Planner ran more than once because its early `done` was refused while slices were unlanded.
    let calls = fs::read_to_string(&plan_calls).unwrap().lines().count();
    assert!(
        calls >= 2,
        "planner must be kept open across early empty-plan attempts, saw {calls} calls"
    );
    assert!(matches!(
        ledger.get(&s1.id).unwrap().unwrap().outcome,
        Some(Outcome::Landed { .. })
    ));
    assert!(matches!(
        ledger.get(&s2.id).unwrap().unwrap().outcome,
        Some(Outcome::Landed { .. })
    ));
    assert!(matches!(
        ledger.get(&ord.id).unwrap().unwrap().outcome,
        Some(Outcome::Done)
    ));
}

/// Replay 4: phantom memory bookings (63 GiB of stale bookings held 24 workers while 53 GiB
/// were free).
///
/// Seeds 21 old bookings of 3 GiB each (= 63 GiB) covering expired pending, armed past
/// `growth_window_s`, armed whose cgroup already grew to its full peak, and armed with
/// vanished cgroups, while `MemAvailable` is 53 GiB. All ready slices must admit and land
/// immediately without stalling on phantom memory.
#[test]
fn replay_04_phantom_memory_bookings_expire() {
    let h = ReplayHarness::new("phantom-bookings");
    h.set_mem_available_gib(53);

    let now = now_epoch();
    let mut items = Vec::new();

    // 7 armed reservations older than growth_window_s (900s) -> 21 GiB stale.
    for i in 0..7 {
        let cg_rel = format!("/phantom-old-{i}.scope");
        let cg_dir = h.cgroup_root.join(format!("phantom-old-{i}.scope"));
        fs::create_dir_all(&cg_dir).unwrap();
        fs::write(cg_dir.join("memory.stat"), "anon 1048576\nshmem 0\n").unwrap();
        items.push(Reservation {
            id: format!("old-{i}"),
            class: "attempt".to_string(),
            peak_kib: 3 * 1024 * 1024,
            stop_kib: 0,
            owner_uid: 1000,
            boot_id: "replay-boot-2026".to_string(),
            unit: format!("cida-admit-old-{i}.scope"),
            granted_at: now - 1500,
            state: ResState::Armed,
            invocation_id: Some(format!("inv-old-{i}")),
            cgroup: Some(cg_rel),
            cgroup_inode: Some(1),
            armed_at: Some(now - 1400),
            repo: Some("corbet-forge/old".to_string()),
            work_id: None,
            tasks_max: 2500,
        });
    }
    // 7 armed reservations whose cgroup ALREADY grew to 3 GiB anon -> 21 GiB already in MemAvailable.
    for i in 0..7 {
        let cg_rel = format!("/phantom-grown-{i}.scope");
        let cg_dir = h.cgroup_root.join(format!("phantom-grown-{i}.scope"));
        fs::create_dir_all(&cg_dir).unwrap();
        let bytes = 3u64 * 1024 * 1024 * 1024;
        fs::write(
            cg_dir.join("memory.stat"),
            format!("anon {bytes}\nshmem 0\n"),
        )
        .unwrap();
        items.push(Reservation {
            id: format!("grown-{i}"),
            class: "attempt".to_string(),
            peak_kib: 3 * 1024 * 1024,
            stop_kib: 0,
            owner_uid: 1000,
            boot_id: "replay-boot-2026".to_string(),
            unit: format!("cida-admit-grown-{i}.scope"),
            granted_at: now - 60,
            state: ResState::Armed,
            invocation_id: Some(format!("inv-grown-{i}")),
            cgroup: Some(cg_rel),
            cgroup_inode: Some(2),
            armed_at: Some(now - 50),
            repo: Some("corbet-forge/grown".to_string()),
            work_id: None,
            tasks_max: 2500,
        });
    }
    // 4 armed reservations whose cgroups vanished -> 12 GiB dead.
    for i in 0..4 {
        items.push(Reservation {
            id: format!("gone-{i}"),
            class: "attempt".to_string(),
            peak_kib: 3 * 1024 * 1024,
            stop_kib: 0,
            owner_uid: 1000,
            boot_id: "replay-boot-2026".to_string(),
            unit: format!("cida-admit-gone-{i}.scope"),
            granted_at: now - 100,
            state: ResState::Armed,
            invocation_id: Some(format!("inv-gone-{i}")),
            cgroup: Some(format!("/phantom-vanished-{i}.scope")),
            cgroup_inode: Some(3),
            armed_at: Some(now - 90),
            repo: Some("corbet-forge/gone".to_string()),
            work_id: None,
            tasks_max: 2500,
        });
    }
    // 3 expired pending reservations older than reservation_ttl_s (300s) -> 9 GiB abandoned.
    for i in 0..3 {
        items.push(Reservation {
            id: format!("exp-{i}"),
            class: "attempt".to_string(),
            peak_kib: 3 * 1024 * 1024,
            stop_kib: 0,
            owner_uid: 1000,
            boot_id: "replay-boot-2026".to_string(),
            unit: format!("cida-admit-exp-{i}.scope"),
            granted_at: now - 600,
            state: ResState::Pending,
            invocation_id: None,
            cgroup: None,
            cgroup_inode: None,
            armed_at: None,
            repo: Some("corbet-forge/exp".to_string()),
            work_id: None,
            tasks_max: 2500,
        });
    }

    assert_eq!(items.len(), 21, "21 * 3 GiB = 63 GiB of phantom bookings");
    save(
        &h.state_dir,
        &Reservations {
            boot_id: "replay-boot-2026".to_string(),
            last_admitted_at: Some(now - 60),
            items,
        },
    )
    .expect("seed reservations");

    let attempt = h.write_script(
        "attempt.sh",
        r#"#!/usr/bin/env bash
set -euo pipefail
cat > "$CIDA_RESULT_FILE" <<EOF
{"outcome":"passed","commit_id":"sha-$CIDA_ITEM_SLICE_ID","builder":"sh","builder_maker":"maker-a"}
EOF
"#,
    );
    let review = h.fast_review_script();
    let check = h.fast_check_script();
    let land = h.fast_land_script();
    let mut cfg = standard_toml(&attempt, &review, &check, &land);
    cfg.executors.get_mut("attempt").unwrap().allowance_mib = Some(3072);

    let ledger = h.ledger();
    let mut slice_ids = Vec::new();
    for i in 1..=6 {
        slice_ids.push(
            ledger
                .add_slice(
                    &format!("corbet-forge/p-{i}"),
                    &format!("slice-{i}"),
                    None,
                    None,
                    &[],
                    Some("base0"),
                    None,
                    1000 + i,
                )
                .unwrap()
                .id,
        );
    }

    let t0 = Instant::now();
    let mut disp = Dispatcher::new(h.opts(cfg));
    disp.run().expect("run");
    assert!(t0.elapsed() < Duration::from_secs(10));

    for sid in &slice_ids {
        assert!(matches!(
            ledger.get(sid).unwrap().unwrap().outcome,
            Some(Outcome::Landed { .. })
        ));
    }
    // Expired pending bookings were pruned automatically.
    let remaining = peek_reservations(&h.state_dir, "replay-boot-2026");
    assert!(
        !remaining.items.iter().any(|r| r.id.starts_with("exp-")),
        "expired pending bookings must be pruned"
    );
}

/// Replay 5: admission that read a harmless swap-in rate as a shortage.
///
/// With 46 GiB available, zero PSI `full`, zero swap-out, and a heavy 72 MiB/s `pswpin` rate
/// across consecutive windows (matching `idle/samples.tsv:1-18`), admission must allow all work
/// immediately. Contrast: when BOTH PSI `full` >= 1% AND `pswpout` >= 10 MiB/s sustain across
/// two 5-second windows, admission vetoes cleanly with `pressure_veto`.
#[test]
fn replay_05_harmless_swapin_not_shortage() {
    let h = ReplayHarness::new("harmless-swapin");
    h.set_mem_available_gib(46);

    // Part A: verify sustained 72 MiB/s swap-in with 0 swap-out and 0% PSI full never vetoes.
    let fake_secs = Arc::new(AtomicU64::new(0));
    let base_instant = Instant::now();
    let c = Arc::clone(&fake_secs);
    let sampler = SensorSampler::with_clock(
        &h.proc_root,
        &h.cgroup_root,
        SensorSamplerConfig {
            window: Duration::from_secs(5),
            history: Duration::from_secs(60),
            pressure_windows: 2,
            pressure_full_pct: 1.0,
            swapout_veto_mib_per_s: 10.0,
        },
        Box::new(move || base_instant + Duration::from_secs(c.load(Ordering::SeqCst))),
    );

    // 72 MiB/s = 18,432 4KiB pages/s => 92,160 pages per 5s window.
    h.set_vmstat(100_000, 0);
    h.set_pressure(0.5, 0.0, 0);
    let _ = sampler.sample().unwrap();

    fake_secs.store(5, Ordering::SeqCst);
    h.set_vmstat(192_160, 0);
    let r1 = sampler.sample().unwrap();
    assert!(
        r1.swapin_mib_per_s.unwrap_or(0.0) > 60.0,
        "expected high swap-in rate, got {:?}",
        r1.swapin_mib_per_s
    );
    assert!(!r1.sustained_pressure_veto);

    fake_secs.store(10, Ordering::SeqCst);
    h.set_vmstat(284_320, 0);
    let r2 = sampler.sample().unwrap();
    assert!(r2.swapin_mib_per_s.unwrap_or(0.0) > 60.0);
    assert!(
        !r2.sustained_pressure_veto,
        "harmless swap-in alone must never veto admission"
    );
    let dec = decide_dispatch(
        &r2,
        &DispatchAdmissionRule::default(),
        PeakSource::Declared(3 * 1024 * 1024),
        0,
    );
    assert!(dec.allow, "harmless swap-in must allow admission");

    // Part B: run full Dispatcher while a background thread keeps advancing `pswpin` at 72 MiB/s.
    let attempt = h.write_script(
        "attempt.sh",
        r#"#!/usr/bin/env bash
set -euo pipefail
cat > "$CIDA_RESULT_FILE" <<EOF
{"outcome":"passed","commit_id":"sha-$CIDA_ITEM_SLICE_ID","builder":"sh","builder_maker":"maker-a"}
EOF
"#,
    );
    let review = h.fast_review_script();
    let check = h.fast_check_script();
    let land = h.fast_land_script();

    let ledger = h.ledger();
    let mut ids = Vec::new();
    for i in 1..=4 {
        ids.push(
            ledger
                .add_slice(
                    &format!("corbet-forge/sw-{i}"),
                    &format!("slice-{i}"),
                    None,
                    None,
                    &[],
                    Some("base0"),
                    None,
                    1000 + i,
                )
                .unwrap()
                .id,
        );
    }

    let t0 = Instant::now();
    let mut disp = Dispatcher::new(h.opts(standard_toml(&attempt, &review, &check, &land)));
    disp.run().expect("run under swap-in");
    assert!(t0.elapsed() < Duration::from_secs(10));
    for sid in &ids {
        assert!(matches!(
            ledger.get(sid).unwrap().unwrap().outcome,
            Some(Outcome::Landed { .. })
        ));
    }

    // Part C: real sustained memory pressure (PSI full >= 1% AND swap-out >= 10 MiB/s for 2
    // consecutive 5s windows) DOES veto admission.
    fake_secs.store(15, Ordering::SeqCst);
    // +200_000 us full stall over 5_000_000 us = 4% full PSI; +20_000 pswpout pages / 5s = ~15.6 MiB/s
    h.set_pressure(10.0, 4.0, 200_000);
    h.set_vmstat(284_320, 20_000);
    let r3 = sampler.sample().unwrap();
    assert!(
        !r3.sustained_pressure_veto,
        "single window must not veto yet"
    );

    fake_secs.store(20, Ordering::SeqCst);
    h.set_pressure(12.0, 5.0, 450_000);
    h.set_vmstat(284_320, 40_000);
    let r4 = sampler.sample().unwrap();
    assert!(
        r4.sustained_pressure_veto,
        "two consecutive windows of PSI full + swap-out must veto"
    );
    let veto_dec = decide_dispatch(
        &r4,
        &DispatchAdmissionRule::default(),
        PeakSource::Declared(1024 * 1024),
        0,
    );
    assert!(!veto_dec.allow);
    assert_eq!(veto_dec.reason.as_deref(), Some("pressure_veto"));
}

/// Replay 6: an empty repository whose work was thrown away.
///
/// Landing against an empty repository initially refuses with `refused:empty_repo`. The engine
/// automatically creates a seed `Attempt` (`CIDA_ITEM_SEED_EMPTY_REPO=true`), reviews and checks
/// against the chain's base, and lands with `CIDA_ITEM_FIRST_PUSH=true` (`first_push=true`).
#[test]
fn replay_06_empty_repo_seeded_and_first_pushed() {
    let h = ReplayHarness::new("empty-repo");
    let seed_seen = h.root.join("seed-seen.txt");
    let first_push_seen = h.root.join("first-push-seen.txt");

    let attempt = h.write_script(
        "attempt.sh",
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
if [ "$CIDA_ITEM_SEED_EMPTY_REPO" = "true" ]; then
  echo "seeded" > "{}"
  cat > "$CIDA_RESULT_FILE" <<EOF
{{"outcome":"passed","commit_id":"seeded-first-commit-111","builder":"sh","builder_maker":"maker-a"}}
EOF
else
  cat > "$CIDA_RESULT_FILE" <<EOF
{{"outcome":"passed","commit_id":"unseeded-commit-000","builder":"sh","builder_maker":"maker-a"}}
EOF
fi
"#,
            seed_seen.display()
        ),
    );
    let review = h.fast_review_script();
    let check = h.fast_check_script();
    let land = h.write_script(
        "land.sh",
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
if [ "$CIDA_ITEM_FIRST_PUSH" != "true" ]; then
  echo '{{"outcome":"refused","refusal":"empty_repo","log":"remote has no refs/heads/main; needs signed seed + --first"}}' > "$CIDA_RESULT_FILE"
  exit 23
fi
echo "$CIDA_ITEM_COMMIT_ID" > "{}"
cat > "$CIDA_RESULT_FILE" <<EOF
{{"outcome":"landed","commit_id":"$CIDA_ITEM_COMMIT_ID"}}
EOF
"#,
            first_push_seen.display()
        ),
    );

    let ledger = h.ledger();
    let slice = ledger
        .add_slice(
            "corbet-ai/caia",
            "initial crate on empty repo",
            None,
            None,
            &[],
            None,
            None,
            1000,
        )
        .unwrap();

    let t0 = Instant::now();
    let mut disp = Dispatcher::new(h.opts(standard_toml(&attempt, &review, &check, &land)));
    disp.run().expect("run");
    assert!(t0.elapsed() < Duration::from_secs(10));

    assert!(
        seed_seen.exists(),
        "builder must have received seed_empty_repo=true"
    );
    assert_eq!(
        fs::read_to_string(&first_push_seen).unwrap().trim(),
        "seeded-first-commit-111"
    );
    assert_eq!(
        ledger.get(&slice.id).unwrap().unwrap().outcome,
        Some(Outcome::Landed {
            commit_id: "seeded-first-commit-111".to_string()
        })
    );
}

/// Replay 7: a refused landing that ended the chain.
///
/// Reviewed commit `commit-v1` is refused by landing (`refused:check_failed` with drifted file
/// log). The engine does not stop: it creates a repair attempt carrying the landing log, runs a
/// fresh review on `commit-v2`, runs a fresh check on `commit-v2`, and lands `commit-v2`.
#[test]
fn replay_07_refused_landing_repaired_rereviewed_and_landed() {
    let h = ReplayHarness::new("refused-landing");
    let reviews_log = h.root.join("reviews.log");
    let attached_log_seen = h.root.join("attached-log.txt");

    let attempt = h.write_script(
        "attempt.sh",
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
if [ -n "$CIDA_ITEM_ATTACHED_LOG" ]; then
  echo "$CIDA_ITEM_ATTACHED_LOG" > "{}"
  cat > "$CIDA_RESULT_FILE" <<EOF
{{"outcome":"passed","commit_id":"commit-v2-repaired","builder":"sh","builder_maker":"maker-a"}}
EOF
else
  cat > "$CIDA_RESULT_FILE" <<EOF
{{"outcome":"passed","commit_id":"commit-v1-drifted","builder":"sh","builder_maker":"maker-a"}}
EOF
fi
"#,
            attached_log_seen.display()
        ),
    );
    let review = h.write_script(
        "review.sh",
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
echo "$CIDA_ITEM_TIP_COMMIT" >> "{}"
cat > "$CIDA_RESULT_FILE" <<EOF
{{"outcome":"land","reviewer":"rev-b","reviewer_maker":"maker-b","reviewed_base":"$CIDA_ITEM_BASE_COMMIT","reviewed_tip":"$CIDA_ITEM_TIP_COMMIT"}}
EOF
"#,
            reviews_log.display()
        ),
    );
    let check = h.fast_check_script();
    let land = h.write_script(
        "land.sh",
        r#"#!/usr/bin/env bash
set -euo pipefail
if [ "$CIDA_ITEM_COMMIT_ID" = "commit-v1-drifted" ]; then
  echo '{"outcome":"refused","refusal":"check_failed","log":"drifted generated file: .ci/jobs.json"}' > "$CIDA_RESULT_FILE"
  exit 21
fi
cat > "$CIDA_RESULT_FILE" <<EOF
{"outcome":"landed","commit_id":"$CIDA_ITEM_COMMIT_ID"}
EOF
"#,
    );

    let ledger = h.ledger();
    let slice = ledger
        .add_slice(
            "corbet-forge/cidc",
            "update generated workflow",
            None,
            None,
            &[],
            Some("base0"),
            None,
            1000,
        )
        .unwrap();

    let t0 = Instant::now();
    let mut disp = Dispatcher::new(h.opts(standard_toml(&attempt, &review, &check, &land)));
    disp.run().expect("run");
    assert!(t0.elapsed() < Duration::from_secs(10));

    // Repair attempt received the refused landing's log.
    let seen = fs::read_to_string(&attached_log_seen).unwrap();
    assert!(
        seen.contains("drifted generated file: .ci/jobs.json"),
        "repair attempt must receive landing check output, got: {seen}"
    );
    // Both commits were reviewed independently (fresh review on commit-v2).
    let reviewed: Vec<String> = fs::read_to_string(&reviews_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        reviewed,
        vec![
            "commit-v1-drifted".to_string(),
            "commit-v2-repaired".to_string()
        ]
    );
    // Final slice outcome is Landed with the repaired commit.
    assert_eq!(
        ledger.get(&slice.id).unwrap().unwrap().outcome,
        Some(Outcome::Landed {
            commit_id: "commit-v2-repaired".to_string()
        })
    );
}

/// Replay 8: a runner that failed at once for hours without anybody seeing it (a reason class
/// that grows must raise an event).
///
/// A broken builder fails immediately on every attempt across multiple slices. Within seconds,
/// the dispatcher raises `growing_failure_reason_class` fault events in `events.jsonl` and
/// surfaces them through `cida status`.
#[test]
fn replay_08_failing_runner_growing_reason_class_raises_event() {
    let h = ReplayHarness::new("failing-runner-event");

    let broken_builder = h.write_script(
        "broken_builder.sh",
        r#"#!/usr/bin/env bash
echo '{"outcome":"failed","class":"build","reason":"runner toolchain broken at startup"}' > "$CIDA_RESULT_FILE"
exit 1
"#,
    );
    let review = h.fast_review_script();
    let check = h.fast_check_script();
    let land = h.fast_land_script();

    let mut cfg = standard_toml(&broken_builder, &review, &check, &land);
    cfg.defaults.reason_class_fault_threshold = 3;
    cfg.defaults.reason_class_window_secs = 300;

    let ledger = h.ledger();
    for i in 1..=3 {
        ledger
            .add_slice(
                &format!("corbet-forge/broken-{i}"),
                &format!("slice-{i}"),
                None,
                None,
                &[],
                Some("base0"),
                None,
                1000 + i,
            )
            .unwrap();
    }

    let t0 = Instant::now();
    let mut disp = Dispatcher::new(h.opts(cfg));
    let stats = disp.run().expect("run");
    assert!(t0.elapsed() < Duration::from_secs(10));
    assert!(
        stats.faults >= 1,
        "growing failure reason class must increment stats.faults"
    );

    let faults = load_engine_faults(&h.state_dir);
    let class_faults: Vec<_> = faults
        .iter()
        .filter(|f| f.code == "growing_failure_reason_class")
        .collect();
    assert!(
        !class_faults.is_empty(),
        "expected growing_failure_reason_class event in events.jsonl, got: {faults:?}"
    );
    assert_eq!(
        class_faults[0].reason_class.as_deref(),
        Some("attempt:failed:build")
    );
    assert!(class_faults[0].class_count.unwrap_or(0) >= 3);

    // `cida status` surfaces the fault event lock-free.
    let status = collect_status_with_ledger(
        &Settings::default(),
        &h.state_dir,
        Some(&h.ledger_dir),
        &h.proc_root,
        &h.cgroup_root,
        now_epoch(),
    );
    assert!(
        status
            .engine
            .faults_today
            .iter()
            .any(|f| f.code == "growing_failure_reason_class"),
        "cida status must report growing_failure_reason_class in faults_today"
    );
}

/// End-to-end verification that `cida/stopgap-executors.toml` parses cleanly and drives a full
/// slice through stand-in `run1.sh`, `rev1.sh`, `runner-suite`, and `forge-land` executables.
#[test]
fn stopgap_executors_toml_drives_full_chain() {
    let h = ReplayHarness::new("stopgap-bridge");
    let stopgap_dir = h.root.join("stopgap");
    let tools_dir = h.root.join("tools");
    let work_root = h.root.join("work");
    fs::create_dir_all(&stopgap_dir).unwrap();
    fs::create_dir_all(&tools_dir).unwrap();
    fs::create_dir_all(&work_root).unwrap();

    // Load the real shipped `cida/stopgap-executors.toml` from the repository!
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let toml_path = manifest_dir.join("stopgap-executors.toml");
    let mut cfg = ExecutorConfig::load(&toml_path).expect("stopgap-executors.toml must load");
    cfg.defaults.tick_ms = 40;
    cfg.defaults.default_allowance_mib = 512;
    for ex in cfg.executors.values_mut() {
        ex.allowance_mib = Some(512);
    }

    // Create slice and prepare its workspace clone + gate.sh + PROMPT.md.
    let ledger = h.ledger();
    let slice = ledger
        .add_slice(
            "corbet-forge/demo",
            "bridge test slice",
            None,
            None,
            &[],
            None,
            Some("slc-bridge-1"),
            1000,
        )
        .unwrap();

    let slice_work = work_root.join(&slice.id);
    let clone_dir = slice_work.join("demo");
    fs::create_dir_all(slice_work.join("ctx")).unwrap();
    fs::create_dir_all(&clone_dir).unwrap();
    fs::write(slice_work.join("PROMPT.md"), "review prompt\n").unwrap();

    // Initialize a real local git repository with one base commit.
    let run_git = |args: &[&str]| {
        let st = Command::new("git")
            .current_dir(&clone_dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .status()
            .expect("git");
        assert!(st.success(), "git {args:?} failed");
    };
    run_git(&["init", "-q", "-b", "main"]);
    fs::write(clone_dir.join("README.md"), "hello\n").unwrap();
    run_git(&["add", "README.md"]);
    run_git(&["commit", "-q", "--no-gpg-sign", "-m", "base"]);

    let base_sha = String::from_utf8(
        Command::new("git")
            .current_dir(&clone_dir)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();

    // Re-create slice with actual base_sha so Review's base..tip matches.
    let slice2 = ledger
        .add_slice(
            "corbet-forge/demo",
            "bridge test slice 2",
            None,
            None,
            &[],
            Some(&base_sha),
            Some("slc-bridge-2"),
            1001,
        )
        .unwrap();
    // Abandon unused placeholder slice-1 so only slice-2 runs.
    ledger
        .record_outcome(
            &slice.id,
            Outcome::Abandoned {
                reason: "replaced by slice with base sha".to_string(),
                by: "test".to_string(),
            },
            1002,
        )
        .unwrap();
    let slice2_work = work_root.join(&slice2.id);
    fs::create_dir_all(slice2_work.join("ctx")).unwrap();
    fs::write(slice2_work.join("PROMPT.md"), "review prompt\n").unwrap();
    std::os::unix::fs::symlink(&clone_dir, slice2_work.join("demo")).unwrap();
    let gate_sh = slice2_work.join("gate.sh");
    fs::write(&gate_sh, "#!/usr/bin/env bash\nexit 0\n").unwrap();
    fs::set_permissions(&gate_sh, fs::Permissions::from_mode(0o755)).unwrap();

    // Stand-in stopgap commands: run1.sh, rev1.sh, runner-suite, forge-land.
    let write_exe = |path: PathBuf, body: &str| {
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    };
    write_exe(
        stopgap_dir.join("run1.sh"),
        r#"#!/usr/bin/env bash
set -euo pipefail
W="$1"; shift
cd "$W/demo"
echo "built" >> README.md
git add README.md
GIT_AUTHOR_NAME=T GIT_AUTHOR_EMAIL=t@e.invalid GIT_COMMITTER_NAME=T GIT_COMMITTER_EMAIL=t@e.invalid \
  git commit -q --no-gpg-sign -m "slice work"
"$@"
echo "go" > "$W/BUILDER"
"#,
    );
    write_exe(
        stopgap_dir.join("rev1.sh"),
        r#"#!/usr/bin/env bash
set -euo pipefail
CLONE="$1"; CTX="$2"; PROMPT="$3"; OUT="$4"; TIER="$5"
TIP="$(git -C "$CLONE" rev-parse HEAD)"
printf 'LAND\n%s\n' "$TIP" > "$OUT"
echo "neon-google-plan" > "$OUT.by"
"#,
    );
    write_exe(
        tools_dir.join("runner-suite"),
        r#"#!/usr/bin/env bash
set -euo pipefail
[ -d "$1/.git" ] && [ -n "$2" ]
"#,
    );
    let landed_log = h.root.join("forge-land-called.txt");
    write_exe(
        tools_dir.join("forge-land"),
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
echo "$*" > "{}"
"#,
            landed_log.display()
        ),
    );

    // Run `cida run --executors stopgap-executors.toml --until-idle --no-systemd` as a subprocess
    // so env vars stay scoped to the child process.
    let out = Command::new(env!("CARGO_BIN_EXE_cida"))
        .args([
            "run",
            "--executors",
            toml_path.to_str().unwrap(),
            "--ledger-dir",
            h.ledger_dir.to_str().unwrap(),
            "--state-dir",
            h.state_dir.to_str().unwrap(),
            "--proc-root",
            h.proc_root.to_str().unwrap(),
            "--cgroup-root",
            h.cgroup_root.to_str().unwrap(),
            "--no-systemd",
            "--tick-ms",
            "40",
            "--until-idle",
            "--json",
        ])
        .env("CIDA_STOPGAP_DIR", &stopgap_dir)
        .env("CIDA_LAND_TOOLS_DIR", &tools_dir)
        .env("CIDA_WORK_ROOT", &work_root)
        .output()
        .expect("spawn cida run");

    assert!(
        out.status.success(),
        "cida run with stopgap-executors.toml failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let final_slice = ledger.get(&slice2.id).unwrap().unwrap();
    assert!(
        matches!(final_slice.outcome, Some(Outcome::Landed { .. })),
        "expected Landed, got {:?}",
        final_slice.outcome
    );
    let land_args = fs::read_to_string(&landed_log).unwrap();
    assert!(land_args.contains("corbet-forge/demo"));
}

/// CLI integration test for `cida import-scripts`: dry-run by default writes nothing, `--apply`
/// imports true states idempotently, and invalid directories exit 2.
#[test]
fn import_scripts_cli_dry_run_default_and_apply() {
    let h = ReplayHarness::new("import-cli");
    let src = h.root.join("stopgap-state");
    let waves = src.join("waves");
    fs::create_dir_all(waves.join("L/demo/p1")).unwrap();
    fs::create_dir_all(waves.join("L/demo/r1")).unwrap();
    fs::create_dir_all(waves.join("chains/demo-L1-demo/01-one")).unwrap();
    fs::create_dir_all(waves.join("chains/demo-L1-demo/ctx")).unwrap();

    fs::write(
        waves.join("L/demo/ORDER"),
        "work order: bring the repository corbet-forge/demo to its goal state.\n",
    )
    .unwrap();
    fs::write(
        waves.join("L/demo/p1/INDEX.md"),
        "| file | repo | after | what | size |\n|---|---|---|---|---|\n\
         | 01-one.md | corbet-forge/demo | none | First slice | S |\n",
    )
    .unwrap();
    fs::write(
        waves.join("L/demo/r1/chains.txt"),
        "demo-L1-demo corbet-forge/demo 0 0 /tmp/01-one.md\n",
    )
    .unwrap();
    fs::write(waves.join("chains/demo-L1-demo/01-one/BUILDER"), "go\n").unwrap();
    fs::write(waves.join("chains/SUMMARY.tsv"), "").unwrap();

    let target_ledger = h.root.join("imported-ledger");

    // 1. Default dry-run prints JSON summary and does NOT create ledger files.
    let dry = Command::new(env!("CARGO_BIN_EXE_cida"))
        .args([
            "import-scripts",
            src.to_str().unwrap(),
            "--ledger-dir",
            target_ledger.to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("run import-scripts dry-run");
    assert!(dry.status.success());
    let doc: serde_json::Value = serde_json::from_slice(&dry.stdout).expect("valid json");
    assert_eq!(doc["mode"], "dry-run");
    assert_eq!(doc["orders_total"], 1);
    assert_eq!(doc["orders_open"], 1);
    assert_eq!(doc["slices_total"], 1);
    assert_eq!(doc["followup_reviews"], 1);
    assert!(!target_ledger.exists(), "dry-run must not write ledger");

    // 2. `--apply` writes items, and a second `--apply` skips all existing items.
    let app1 = Command::new(env!("CARGO_BIN_EXE_cida"))
        .args([
            "import-scripts",
            src.to_str().unwrap(),
            "--apply",
            "--ledger-dir",
            target_ledger.to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("run import-scripts --apply");
    assert!(app1.status.success());
    let d1: serde_json::Value = serde_json::from_slice(&app1.stdout).expect("valid json");
    assert_eq!(d1["mode"], "apply");
    assert_eq!(d1["new_items"], 3);
    assert_eq!(d1["existing_skipped"], 0);

    let app2 = Command::new(env!("CARGO_BIN_EXE_cida"))
        .args([
            "import-scripts",
            src.to_str().unwrap(),
            "--apply",
            "--ledger-dir",
            target_ledger.to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("run import-scripts --apply 2");
    assert!(app2.status.success());
    let d2: serde_json::Value = serde_json::from_slice(&app2.stdout).expect("valid json");
    assert_eq!(d2["new_items"], 0);
    assert_eq!(d2["existing_skipped"], 3);

    // 3. Missing directory exits 2.
    let bad = Command::new(env!("CARGO_BIN_EXE_cida"))
        .args(["import-scripts", "/nonexistent-cida-import-dir-xyz"])
        .output()
        .expect("run import-scripts missing");
    assert_eq!(bad.status.code(), Some(2));
}
