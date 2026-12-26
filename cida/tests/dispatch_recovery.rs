//! What `cida run` must survive: restarts, kills, broken result files, an unreachable or damaged
//! ledger and jobs that report nonsense. Executors are small shell scripts in a temporary root.
#[path = "../../testsupport/folders.rs"]
mod testsupport;

#[path = "../src/test_exe.rs"]
mod test_exe;

use cida::admit::Settings;
use cida::dispatch::config::ExecutorConfig;
use cida::dispatch::{DispatchOptions, DispatchStats, Dispatcher};
use cida::ledger::model::*;
use cida::ledger::store::log_path;
use cida::ledger::{Abandonment, Ledger};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const CLASS: cida::ledger::model::SliceClass = cida::ledger::model::SliceClass {
    zone: cida::ledger::model::Zone::Private,
    work_kind: cida::ledger::model::WorkKind::AgenticCoding,
};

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
        ran.unwrap()
    })
}

/// Admission that stops a job over its declared size.
fn stopping() -> Settings {
    Settings {
        stop_over_reservation: true,
        ..Settings::default()
    }
}

static N: AtomicUsize = AtomicUsize::new(0);
struct H {
    root: PathBuf,
}
const PASS: &str = r#"echo "{\"outcome\":\"passed\",\"commit_id\":\"c-$CIDA_ITEM_ID\",\"builder_maker\":\"a\"}" > "$CIDA_RESULT_FILE""#;
const LAND: &str = r#"echo "{\"outcome\":\"land\",\"reviewer\":\"r\",\"reviewer_maker\":\"b\",\"reviewed_base\":\"$CIDA_ITEM_BASE_COMMIT\",\"reviewed_tip\":\"$CIDA_ITEM_TIP_COMMIT\"}" > "$CIDA_RESULT_FILE""#;
const FIX: &str = r#"echo "{\"outcome\":\"fix\",\"reviewer\":\"r\",\"reviewer_maker\":\"b\",\"feedback\":\"no\",\"reviewed_base\":\"$CIDA_ITEM_BASE_COMMIT\",\"reviewed_tip\":\"$CIDA_ITEM_TIP_COMMIT\"}" > "$CIDA_RESULT_FILE""#;
impl H {
    fn new(n: &str) -> H {
        let root = std::env::temp_dir().join(format!(
            "cida-recovery-{}-{n}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        testsupport::gone_with_the_test(&root);
        let _ = fs::remove_dir_all(&root);
        for d in [
            "ledger",
            "state",
            "proc/pressure",
            "proc/sys/kernel/random",
            "proc/self",
            "cg/x",
            "bin",
        ] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        let w = |p: &str, s: &str| fs::write(root.join(p), s).unwrap();
        w("proc/sys/kernel/random/boot_id", "boot-1\n");
        w("proc/self/cgroup", "0::/x\n");
        w("cg/x/memory.current", "1048576\n");
        w("cg/x/memory.max", "max\n");
        w(
            "proc/meminfo",
            "MemTotal: 67108864 kB\nMemAvailable: 50331648 kB\n",
        );
        w("proc/pressure/memory", "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n");
        w(
            "proc/vmstat",
            "pswpin 0\npswpout 0\nworkingset_refault_anon 0\n",
        );
        w(
            "proc/stat",
            "cpu  1 0 1 8 0 0 0 0 0 0\nctxt 1\nprocesses 1\nprocs_running 1\nprocs_blocked 0\n",
        );
        H { root }
    }
    fn p(&self, s: &str) -> PathBuf {
        self.root.join(s)
    }
    fn n(&self, f: &str) -> usize {
        fs::read_to_string(self.p(f))
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }
    fn cfg(&self, defaults: &str, ex: &[(&str, &str, u64)]) -> PathBuf {
        let mut t = format!("[defaults]\ntick_ms = 50\n{defaults}\n");
        for (k, body, timeout) in ex {
            let f = self.p(&format!("bin/{k}.sh"));
            fs::write(&f, format!("#!/usr/bin/env bash\nset -uo pipefail\nR={}\necho $CIDA_ITEM_ID >> $R/runs-{k}\n{body}\n", self.root.display())).unwrap();
            test_exe::make_executable(&f);
            let zones = if *k == "order" {
                "\"private\", \"unzoned\""
            } else {
                "\"private\""
            };
            t += &format!("[executors.{k}]\nzones = [{zones}]\ncommand = [\"{}\"]\ntimeout_secs = {timeout}\nallowance_mib = 256\n", f.display());
            if *k == "order" {
                // An order has no zone of its own.
                t = t.replace(
                    "[executors.order]\nzones = [\"private\"]",
                    "[executors.order]\nzones = [\"unzoned\"]",
                );
                t += "max_slices = 3\n";
            }
        }
        let c = self.p("ex.toml");
        fs::write(&c, t).unwrap();
        c
    }
    /// Give the last executor in `cfg` (the landing) a `landed` question.
    fn landed(&self, cfg: &Path, test: &str) {
        let f = self.p("bin/landed.sh");
        fs::write(
            &f,
            format!("#!/usr/bin/env bash\nR={}\n{test}\n", self.root.display()),
        )
        .unwrap();
        test_exe::make_executable(&f);
        let mut t = fs::read_to_string(cfg).unwrap();
        t += &format!("landed = [\"{}\"]\n", f.display());
        fs::write(cfg, t).unwrap();
    }
    /// Until idle.
    fn run(&self, cfg: &Path) -> DispatchStats {
        self.run_ticks(cfg, NET_TICKS)
    }
    /// Until idle, or for this many ticks.
    fn run_ticks(&self, cfg: &Path, ticks: u64) -> DispatchStats {
        self.try_run_state(cfg, ticks, "state").unwrap()
    }
    /// For a run that is never idle: until `done`.
    fn run_until(&self, cfg: &Path, done: impl Fn() -> bool + Sync) -> DispatchStats {
        run_to(&mut self.dispatcher(cfg, NET_TICKS, "state"), done)
    }
    fn try_run_state(&self, cfg: &Path, ticks: u64, state: &str) -> Result<DispatchStats, String> {
        self.dispatcher(cfg, ticks, state).run()
    }
    fn dispatcher(&self, cfg: &Path, ticks: u64, state: &str) -> Dispatcher {
        Dispatcher::new(DispatchOptions {
            config: ExecutorConfig::load(cfg).unwrap(),
            ledger_dir: self.p("ledger"),
            state_dir: self.p(state),
            proc_root: self.p("proc"),
            cgroup_root: self.p("cg"),
            systemd_run: "false".into(),
            systemctl: "false".into(),
            current_exe: PathBuf::from(env!("CARGO_BIN_EXE_cida")),
            use_systemd: false,
            admit_settings: Settings::default(),
            until_idle: true,
            max_ticks: Some(ticks),
            tick_override_ms: Some(50),
            holder_prefix: "t".into(),
            test_stall_ready: false,
        })
    }
    fn bin(&self, cfg: &Path, ticks: u64) -> Child {
        Command::new(env!("CARGO_BIN_EXE_cida"))
            .arg("run")
            .arg("--executors")
            .arg(cfg)
            .arg("--ledger-dir")
            .arg(self.p("ledger"))
            .arg("--state-dir")
            .arg(self.p("state"))
            .arg("--proc-root")
            .arg(self.p("proc"))
            .arg("--cgroup-root")
            .arg(self.p("cg"))
            .args([
                "--no-systemd",
                "--until-idle",
                "--max-ticks",
                &ticks.to_string(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }
    fn l(&self) -> Ledger {
        Ledger::open(self.p("ledger"))
    }
    fn slice(&self, repo: &str) -> WorkItem {
        self.l()
            .add_slice(repo, "t", None, None, &[], Some("b0"), None, CLASS, 1)
            .unwrap()
    }
    fn wait(&self, f: &str) {
        let t = Instant::now();
        while self.n(f) == 0 {
            assert!(t.elapsed() < Duration::from_secs(20), "no {f}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// The unit is stopped (SIGTERM, a normal restart) while a landing has pushed and is still waiting for its settlement.
#[test]
fn a_stop_between_push_and_record_does_not_rebuild() {
    let h = H::new("d01");
    let s = h.slice("o/r");
    // a forge: main moves only when the landing's base is main's tip; anything else is a conflict (exit 20)
    fs::write(h.p("main"), "b0\n").unwrap();
    let land = r#"echo "start $(date +%s.%N)" >> $R/land-times
if [ "$(tail -1 $R/main)" = "$CIDA_ITEM_BASE_COMMIT" ]; then echo "$CIDA_ITEM_COMMIT_ID" >> $R/main; sleep 3; echo "end $(date +%s.%N)" >> $R/land-times; exit 0; fi
exit 20"#;
    let c = h.cfg(
        "",
        &[
            ("attempt", PASS, 30),
            ("review", LAND, 30),
            ("check", "exit 0", 30),
            ("landing", land, 30),
        ],
    );
    h.landed(&c, r#"grep -qx "$CIDA_ITEM_COMMIT_ID" $R/main"#);
    let mut a = h.bin(&c, 2000);
    h.wait("land-times");
    std::thread::sleep(Duration::from_millis(200));
    assert!(Command::new("kill")
        .arg("-TERM")
        .arg(a.id().to_string())
        .status()
        .unwrap()
        .success());
    a.wait().unwrap();
    let st = h.run(&c);
    println!("main: {:?}", fs::read_to_string(h.p("main")).unwrap());
    println!(
        "landing runs {}, attempt runs {}, review runs {}, faults {}",
        h.n("runs-landing"),
        h.n("runs-attempt"),
        h.n("runs-review"),
        st.faults
    );
    println!(
        "times {:?}",
        fs::read_to_string(h.p("land-times"))
            .unwrap()
            .lines()
            .take(4)
            .collect::<Vec<_>>()
    );
    println!("slice {}", h.l().why(&s.id, 9).unwrap().summary);
    assert_eq!(
        h.n("runs-attempt"),
        1,
        "commit is on main, the engine keeps rebuilding it"
    );
}
#[test]
fn a_landing_with_a_broken_result_file_is_asked_for_and_not_repeated() {
    let h = H::new("d02");
    h.slice("o/r");
    let c = h.cfg("", &[("attempt", PASS, 30), ("review", LAND, 30), ("check", "exit 0", 30), ("landing", r#"echo push >> $R/pushed; [ $(wc -l < $R/pushed) = 1 ] && printf '{"outcome":"landed","comm' > "$CIDA_RESULT_FILE"; exit 0"#, 30)]);
    h.landed(&c, "test -s $R/pushed");
    h.run(&c);
    println!("pushes {} attempts {}", h.n("pushed"), h.n("runs-attempt"));
    assert_eq!((h.n("pushed"), h.n("runs-attempt")), (1, 1));
}
#[test]
fn the_planner_runs_again_only_when_its_slices_change() {
    let h = H::new("d03");
    let o = h.l().add_order("o/r", "t", None, 1).unwrap();
    h.l()
        .add_slice("o/r", "t", Some(&o.id), None, &[], None, None, CLASS, 1)
        .unwrap();
    let c = h.cfg(
        "",
        &[("order", "exit 0", 30), ("attempt", "sleep 3; exit 1", 30)],
    );
    let st = h.run_ticks(&c, 60);
    println!(
        "planner runs while one slice builds: {} in {} ticks of 50 ms, faults {}",
        h.n("runs-order"),
        st.ticks,
        st.faults
    );
    assert!((1..=2).contains(&h.n("runs-order")));
}
#[test]
fn an_unknown_outcome_word_is_a_failed_attempt_that_counts() {
    let h = H::new("d04");
    h.slice("o/r");
    let c = h.cfg(
        "",
        &[(
            "attempt",
            r#"echo '{"outcome":"clone_error"}' > "$CIDA_RESULT_FILE"; exit 1"#,
            30,
        )],
    );
    let st = h.run(&c);
    println!(
        "runs {} faults {} items {}",
        h.n("runs-attempt"),
        st.faults,
        h.l().snapshot().unwrap().items.len()
    );
    assert!(h.n("runs-attempt") <= 5);
}
#[test]
fn an_executor_that_ends_with_status_2_has_its_log_named() {
    let h = H::new("says-where");
    h.slice("o/r");
    let body = "echo 'clone: no such tool' >&2; exit 2";
    let c = h.cfg("", &[("attempt", body, 30)]);
    h.run(&c);
    let state = h.l().snapshot().unwrap();
    let logs: Vec<&str> = state
        .items
        .values()
        .filter_map(|i| match &i.outcome {
            Some(Outcome::Failed { reason, .. }) => Some(reason.as_str()),
            _ => None,
        })
        .map(|r| {
            r.strip_prefix("executor exited with status 2, see ")
                .unwrap_or_else(|| panic!("{r}"))
        })
        .collect();
    assert!(!logs.is_empty(), "{state:?}");
    for log in logs {
        let said = fs::read_to_string(log).unwrap();
        assert!(said.contains("no such tool"), "{log}: {said}");
    }
}

#[test]
fn transport_failures_are_retried_after_growing_waits() {
    let h = H::new("d05");
    h.slice("o/r");
    let c = h.cfg("", &[("attempt", "exit 75", 30)]);
    let t = Instant::now();
    let st = h.run_ticks(&c, 60);
    println!(
        "runs {} in {:?} faults {}",
        h.n("runs-attempt"),
        t.elapsed(),
        st.faults
    );
    assert!(h.n("runs-attempt") <= 5);
}
#[test]
fn a_damaged_ledger_is_loud() {
    let h = H::new("d07");
    for _ in 0..3 {
        h.slice("o/r");
    }
    let p = log_path(&h.p("ledger"));
    let mut raw = fs::read(&p).unwrap();
    raw[40] ^= 1;
    fs::write(&p, raw).unwrap();
    let c = h.cfg("", &[("attempt", PASS, 30)]);
    let out = Command::new(env!("CARGO_BIN_EXE_cida"))
        .arg("run")
        .arg("--executors")
        .arg(&c)
        .arg("--ledger-dir")
        .arg(h.p("ledger"))
        .arg("--state-dir")
        .arg(h.p("state"))
        .arg("--proc-root")
        .arg(h.p("proc"))
        .arg("--cgroup-root")
        .arg(h.p("cg"))
        .args(["--no-systemd", "--max-ticks", "40", "--json"])
        .output()
        .unwrap();
    println!(
        "rc {:?} out {:?} err {:?}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let s = Command::new(env!("CARGO_BIN_EXE_cida"))
        .arg("status")
        .arg("--ledger-dir")
        .arg(h.p("ledger"))
        .arg("--state-dir")
        .arg(h.p("state"))
        .arg("--proc-root")
        .arg(h.p("proc"))
        .arg("--cgroup-root")
        .arg(h.p("cg"))
        .output()
        .unwrap();
    println!(
        "status rc {:?}: {} {}",
        s.status.code(),
        String::from_utf8_lossy(&s.stdout),
        String::from_utf8_lossy(&s.stderr)
    );
    assert!(
        !out.status.success()
            || !out.stderr.is_empty()
            || !fs::read_to_string(h.p("state/events.jsonl"))
                .unwrap_or_default()
                .is_empty(),
        "dispatcher idles for ever in silence"
    );
}
#[test]
fn an_old_result_file_is_not_taken_as_a_verdict() {
    let h = H::new("d08");
    let s = h.slice("o/r");
    let l = h.l();
    let a = l.commission_attempt(&s.id, 1).unwrap();
    let r = l
        .record_outcome(
            &a.id,
            Outcome::Passed {
                builder_session: None,
                base_commit: None,
                commit_id: "c".into(),
                commit_ref: String::new(),
                builder: None,
                builder_maker: Some("a".into()),
                peak_kib: None,
            },
            1,
        )
        .unwrap()
        .created[0]
        .clone();
    let k = l
        .record_outcome(
            &r.id,
            Outcome::Land {
                reviewer_session: None,
                reviewer: "r".into(),
                reviewer_kind: Default::default(),
                reviewer_maker: "b".into(),
                reviewed_base: "b0".into(),
                reviewed_tip: "c".into(),
            },
            1,
        )
        .unwrap()
        .created[0]
        .clone();
    // left by an earlier process: run_seq restarts at 1 in every process, the file is never removed
    fs::create_dir_all(h.p("state/results")).unwrap();
    fs::write(
        h.p(&format!("state/results/{}.1.json", k.id)),
        r#"{"outcome":"green"}"#,
    )
    .unwrap();
    let c = h.cfg(
        "",
        &[
            ("attempt", "sleep 9", 30),
            ("check", "exit 1", 30),
            ("landing", "echo push >> $R/pushed", 30),
        ],
    );
    h.run_ticks(&c, 40);
    println!(
        "check {:?}; pushes {}",
        l.get(&k.id).unwrap().unwrap().outcome,
        h.n("pushed")
    );
    assert_eq!(
        h.n("pushed"),
        0,
        "red check recorded green from an old file and landed"
    );
}
#[test]
fn an_outcome_the_ledger_refuses_to_store_is_kept() {
    let h = H::new("d09");
    let s = h.slice("o/r");
    // the ledger refuses writes for 1 s from the moment of the first push (stands for a full disk)
    let land = r#"echo push >> $R/pushed
if [ $(wc -l < $R/pushed) = 1 ]; then chmod 444 $R/ledger/ledger.log; ( sleep 1; chmod 644 $R/ledger/ledger.log ) >/dev/null 2>&1 & fi
exit 0"#;
    let c = h.cfg(
        "lease_ttl_secs = 2\nlease_renew_secs = 1",
        &[
            ("attempt", PASS, 30),
            ("review", LAND, 30),
            ("check", "exit 0", 30),
            ("landing", land, 30),
        ],
    );
    h.landed(&c, "test -s $R/pushed");
    h.run(&c);
    println!(
        "pushes {} {}",
        h.n("pushed"),
        h.l().why(&s.id, 9).unwrap().summary
    );
    assert_eq!(h.n("pushed"), 1);
}
#[test]
fn the_hold_log_records_changes_only() {
    let h = H::new("d10");
    for _ in 0..10 {
        h.l().add_order("o/r", "t", None, 1).unwrap();
    }
    h.slice("o/r");
    let c = h.cfg("", &[("attempt", "sleep 2; exit 1", 30)]);
    let st = h.run_ticks(&c, 40);
    let b = fs::metadata(h.p("state/holds.jsonl")).unwrap().len();
    println!(
        "{} lines, {b} bytes in {} ticks for 10 open orders = {} MB a day at one tick a second",
        h.n("state/holds.jsonl"),
        st.ticks,
        b * 86400 / st.ticks / 1_000_000
    );
    assert!(h.n("state/holds.jsonl") <= 20);
}
#[test]
fn one_ledger_has_one_dispatcher() {
    let h = H::new("d11");
    let l = h.l();
    for i in 0..6 {
        let s = h.slice("o/r");
        let a = l.commission_attempt(&s.id, 1).unwrap();
        let t = format!("c{i}");
        let r = l
            .record_outcome(
                &a.id,
                Outcome::Passed {
                    builder_session: None,
                    base_commit: None,
                    commit_id: t.clone(),
                    commit_ref: String::new(),
                    builder: None,
                    builder_maker: Some("a".into()),
                    peak_kib: None,
                },
                1,
            )
            .unwrap()
            .created[0]
            .clone();
        let k = l
            .record_outcome(
                &r.id,
                Outcome::Land {
                    reviewer_session: None,
                    reviewer: "r".into(),
                    reviewer_kind: Default::default(),
                    reviewer_maker: "b".into(),
                    reviewed_base: "b0".into(),
                    reviewed_tip: t,
                },
                1,
            )
            .unwrap()
            .created[0]
            .clone();
        l.record_outcome(&k.id, Outcome::Green, 1).unwrap();
    }
    let c = h.cfg("", &[("landing", r#"mkdir $R/busy 2>/dev/null || echo overlap >> $R/overlaps; sleep 0.2; rmdir $R/busy 2>/dev/null; exit 0"#, 30)]);
    let r = std::thread::scope(|s| {
        let x = s.spawn(|| h.try_run_state(&c, NET_TICKS, "state"));
        let y = s.spawn(|| h.try_run_state(&c, NET_TICKS, "state2"));
        (x.join().unwrap(), y.join().unwrap())
    });
    println!(
        "{r:?} landing runs {} overlaps {}",
        h.n("runs-landing"),
        h.n("overlaps")
    );
    assert_eq!(h.n("runs-landing"), 6);
    let idle = |r: &Result<DispatchStats, String>| r.as_ref().map_or(true, |s| s.started == 0);
    assert_eq!(
        (idle(&r.0) || idle(&r.1), h.n("overlaps")),
        (true, 0),
        "both dispatchers work on one ledger"
    );
}
#[test]
fn a_landing_that_timed_out_after_publishing_is_not_repeated() {
    let h = H::new("d12");
    h.slice("o/r");
    let c = h.cfg(
        "",
        &[
            ("attempt", PASS, 30),
            ("review", LAND, 30),
            ("check", "exit 0", 30),
            ("landing", "echo push >> $R/pushed; exec sleep 60", 5),
        ],
    );
    h.landed(&c, "test -s $R/pushed");
    let st = h.run(&c);
    println!(
        "pushes {} timeouts {} faults {}",
        h.n("pushed"),
        st.timed_out,
        st.faults
    );
    assert_eq!(h.n("pushed"), 1);
}
#[test]
fn a_green_word_with_a_failing_exit_is_not_green() {
    let h = H::new("d13");
    h.slice("o/r");
    let c = h.cfg(
        "",
        &[
            ("attempt", PASS, 30),
            ("review", LAND, 30),
            (
                "check",
                r#"echo '{"outcome":"green"}' > "$CIDA_RESULT_FILE"; exit 137"#,
                30,
            ),
            ("landing", "echo push >> $R/pushed", 30),
        ],
    );
    h.run(&c);
    assert_eq!(
        h.n("pushed"),
        0,
        "check process died with 137 and still counted as green"
    );
}

fn kill(child: &mut Child, signal: &str) {
    assert!(Command::new("kill")
        .arg(signal)
        .arg(child.id().to_string())
        .status()
        .unwrap()
        .success());
    child.wait().unwrap();
}
const FULL: &str = r#"echo start >> $R/built; sleep 2; echo end >> $R/built
"#;
#[test]
fn a_killed_dispatcher_adopts_the_running_build_and_landing() {
    let h = H::new("kill");
    let s = h.slice("o/r");
    fs::write(h.p("main"), "b0\n").unwrap();
    let build = format!("{FULL}{PASS}");
    let land = r#"echo "$CIDA_ITEM_COMMIT_ID" >> $R/main; sleep 2"#;
    let c = h.cfg(
        "",
        &[
            ("attempt", &build, 30),
            ("review", LAND, 30),
            ("check", "exit 0", 30),
            ("landing", land, 30),
        ],
    );
    h.landed(&c, r#"grep -qx "$CIDA_ITEM_COMMIT_ID" $R/main"#);
    for marker in ["built", "runs-landing"] {
        let mut d = h.bin(&c, 4000);
        h.wait(marker);
        std::thread::sleep(Duration::from_millis(200));
        kill(&mut d, "-KILL");
    }
    h.run(&c);
    assert_eq!(
        (
            h.n("runs-attempt"),
            h.n("runs-review"),
            h.n("runs-landing"),
            h.n("built")
        ),
        (1, 1, 1, 2)
    );
    assert!(
        h.l().why(&s.id, 9).unwrap().summary.contains("landed"),
        "{}",
        h.l().why(&s.id, 9).unwrap().summary
    );
    assert_eq!(fs::read_dir(h.p("ledger/jobs")).unwrap().count(), 0);
}
#[test]
fn a_stopped_dispatcher_leaves_a_long_job_to_the_next_one() {
    let h = H::new("drain");
    h.slice("o/r");
    let build = format!("{FULL}{PASS}");
    let c = h.cfg(
        "stop_wait_secs = 0",
        &[("attempt", &build, 30), ("review", "sleep 9", 30)],
    );
    let mut d = h.bin(&c, 4000);
    h.wait("built");
    let asked = Instant::now();
    kill(&mut d, "-TERM");
    assert!(
        asked.elapsed() < Duration::from_millis(1500),
        "{:?}",
        asked.elapsed()
    );
    assert_eq!(h.n("built"), 1, "the job was waited for");
    let st = h.run_until(&c, || h.n("built") == 2 && h.n("runs-review") == 1);
    assert_eq!(
        (h.n("runs-attempt"), h.n("built"), h.n("runs-review")),
        (1, 2, 1),
        "{st:?}"
    );
    // the review still sleeps
    h.kill_jobs();
}
/// A lost terminal stops the dispatcher as TERM does: the job is waited for, nothing new starts.
#[test]
fn a_lost_terminal_waits_for_the_running_job() {
    let h = H::new("hangup");
    h.slice("o/r");
    let build = format!("{FULL}{PASS}");
    let c = h.cfg("", &[("attempt", &build, 30), ("review", LAND, 30)]);
    let mut d = h.bin(&c, 4000);
    h.wait("built");
    assert!(Command::new("kill")
        .arg("-HUP")
        .arg(d.id().to_string())
        .status()
        .unwrap()
        .success());
    let ended = d.wait().unwrap();
    assert!(ended.success(), "{ended:?}");
    assert_eq!((h.n("built"), h.n("runs-review")), (2, 0));
    let state = h.l().snapshot().unwrap();
    assert!(state
        .items
        .values()
        .any(|i| matches!(i.outcome, Some(Outcome::Passed { .. }))));
}

/// Started to outlive its terminal (`nohup`), it does.
#[test]
fn a_dispatcher_that_ignores_hangups_goes_on() {
    let h = H::new("nohup");
    h.slice("o/r");
    let build = format!("{FULL}{PASS}");
    let c = h.cfg("", &[("attempt", &build, 30), ("review", LAND, 30)]);
    let mut d = Command::new("bash")
        .args(["-c", "trap '' HUP; exec \"$@\"", "bash"])
        .args([
            env!("CARGO_BIN_EXE_cida"),
            "run",
            "--no-systemd",
            "--until-idle",
        ])
        .arg("--executors")
        .arg(&c)
        .arg("--ledger-dir")
        .arg(h.p("ledger"))
        .arg("--state-dir")
        .arg(h.p("state"))
        .arg("--proc-root")
        .arg(h.p("proc"))
        .arg("--cgroup-root")
        .arg(h.p("cg"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    h.wait("built");
    assert!(Command::new("kill")
        .arg("-HUP")
        .arg(d.id().to_string())
        .status()
        .unwrap()
        .success());
    assert!(d.wait().unwrap().success());
    assert_eq!(h.n("runs-review"), 1, "it stopped for the hangup");
}

#[test]
fn an_adopted_job_keeps_its_time_limit() {
    let h = H::new("adopt-timeout");
    h.slice("o/r");
    let c = h.cfg("stop_wait_secs = 0\nretry_wait_secs = 600", &[("attempt", "if [ $(wc -l < $R/runs-attempt) = 1 ]; then sleep 60; echo late >> $R/late; fi; exit 75", 5)]);
    let mut d = h.bin(&c, 4000);
    h.wait("runs-attempt");
    kill(&mut d, "-KILL");
    let started = Instant::now();
    let st = h.run_until(&c, || h.n("runs-attempt") == 2);
    // the adopted build is stopped at its limit, and only then is a second one started
    assert_eq!(
        (st.timed_out, h.n("runs-attempt"), h.n("late")),
        (1, 2, 0),
        "{st:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(45));
}
#[test]
fn a_commit_no_ref_keeps_is_not_passed() {
    let h = H::new("kept");
    h.slice("o/r");
    let c = h.cfg("", &[("attempt", PASS, 30)]);
    let mut t = fs::read_to_string(&c).unwrap();
    t += "kept = [\"false\"]\n";
    fs::write(&c, t).unwrap();
    h.run_until(&c, || {
        h.l().snapshot().unwrap().items.values().any(|i| {
            matches!(
                &i.outcome,
                Some(Outcome::Failed {
                    class: FailureClass::Transport,
                    ..
                })
            )
        })
    });
    let state = h.l().snapshot().unwrap();
    assert!(state.items.values().all(|i| i.kind != ItemKind::Review));
    assert!(state.items.values().any(|i| matches!(
        &i.outcome,
        Some(Outcome::Failed {
            class: FailureClass::Transport,
            ..
        })
    )));
    assert_eq!(h.n("runs-attempt"), 1, "a transport retry waits");
}
#[test]
fn a_check_that_cannot_run_is_not_red_and_ends_held() {
    let h = H::new("check-transport");
    h.slice("o/r");
    let c = h.cfg(
        "retry_wait_secs = 0",
        &[
            ("attempt", PASS, 30),
            ("review", LAND, 30),
            ("check", "exit 75", 30),
        ],
    );
    h.run(&c);
    assert_eq!((h.n("runs-check"), h.n("runs-attempt")), (6, 1));
    let state = h.l().snapshot().unwrap();
    let check = state
        .items
        .values()
        .find(|i| i.kind == ItemKind::Check)
        .unwrap();
    assert_eq!(check.state, ItemState::Held, "{check:?}");
    assert!(check.outcome.is_none());
}
#[test]
fn a_complete_order_closes_by_itself() {
    let h = H::new("close");
    let o = h.l().add_order("o/r", "t", None, 1).unwrap();
    let s = h
        .l()
        .add_slice(
            "o/r",
            "t",
            Some(&o.id),
            None,
            &[],
            Some("b0"),
            None,
            CLASS,
            1,
        )
        .unwrap();
    h.l().set_order_plan_empty(&o.id, true, 1).unwrap();
    let c = h.cfg(
        "",
        &[
            ("attempt", PASS, 30),
            ("review", LAND, 30),
            ("check", "exit 0", 30),
            ("landing", "exit 0", 30),
        ],
    );
    h.run(&c);
    assert!(matches!(
        h.l().get(&s.id).unwrap().unwrap().outcome,
        Some(Outcome::Landed { .. })
    ));
    assert_eq!(
        h.l().get(&o.id).unwrap().unwrap().outcome,
        Some(Outcome::Done)
    );
}
#[test]
fn a_reviewer_that_always_says_fix_ends_in_a_hold_and_an_event() {
    let h = H::new("d06");
    let s = h.slice("o/r");
    let c = h.cfg("", &[("attempt", PASS, 30), ("review", FIX, 30)]);
    let st = h.run(&c);
    println!(
        "attempts {} reviews {} faults {}",
        h.n("runs-attempt"),
        h.n("runs-review"),
        st.faults
    );
    // The first attempt and six repairs, then the slice waits for a person.
    assert_eq!(h.n("runs-attempt"), 7);
    assert_eq!(h.l().get(&s.id).unwrap().unwrap().state, ItemState::Held);
    assert!(st.faults > 0, "held in silence");
}

impl H {
    fn wait_lines(&self, f: &str, lines: usize) {
        let t = Instant::now();
        while self.n(f) < lines {
            assert!(
                t.elapsed() < Duration::from_secs(20),
                "no {lines} lines in {f}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    /// Kill every process of the journalled jobs, as a crash of the machine would.
    fn kill_jobs(&self) {
        for entry in fs::read_dir(self.p("ledger/jobs")).unwrap().flatten() {
            let record: serde_json::Value =
                serde_json::from_slice(&fs::read(entry.path()).unwrap()).unwrap();
            let pid = fs::read_to_string(record["pid_file"].as_str().unwrap()).unwrap();
            let stat = fs::read_to_string(format!("/proc/{}/stat", pid.trim())).unwrap();
            let group = stat
                .rsplit_once(')')
                .unwrap()
                .1
                .split_whitespace()
                .nth(2)
                .unwrap()
                .to_string();
            assert!(Command::new("kill")
                .args(["-KILL", "--", &format!("-{group}")])
                .status()
                .unwrap()
                .success());
        }
    }
    fn rounds(&self, slice: &str) -> u32 {
        match self.l().get(slice).unwrap().unwrap().details {
            ItemDetails::Slice(details) => details.repair_rounds,
            _ => panic!("{slice} is not a slice"),
        }
    }
}

/// A hold lets a run finish. A restart of the dispatcher must not turn it into a kill, or drop a
/// result that is already there.
#[test]
fn a_hold_then_a_restart_keeps_the_build_and_holds_only_what_follows() {
    for case in ["still running", "ended meanwhile", "lease taken back"] {
        let h = H::new("hold-restart");
        let s = h.slice("o/r");
        let build = format!("{FULL}{PASS}");
        let c = h.cfg("", &[("attempt", &build, 30), ("review", LAND, 30)]);
        let mut d = h.bin(&c, 4000);
        h.wait("built");
        let now = cida::ledger::current_epoch;
        h.l().hold(&s.id, "wait", None, None, now()).unwrap();
        kill(&mut d, "-KILL");
        match case {
            "ended meanwhile" => {
                h.wait_lines("built", 2);
                std::thread::sleep(Duration::from_millis(300));
            }
            "lease taken back" => {
                let report = h.l().reconcile(now()).unwrap();
                assert_eq!(report.reclaimed_dead_pid.len(), 1, "{report:?}");
            }
            _ => {}
        }
        h.run(&c);
        let state = h.l().snapshot().unwrap();
        let of = |kind: ItemKind| state.items.values().find(|i| i.kind == kind);
        assert_eq!(
            (h.n("runs-attempt"), h.n("built"), h.n("runs-review")),
            (1, 2, 0),
            "{case}"
        );
        assert!(
            matches!(
                of(ItemKind::Attempt).unwrap().outcome,
                Some(Outcome::Passed { .. })
            ),
            "{case}: {:?}",
            of(ItemKind::Attempt)
        );
        assert_eq!(
            of(ItemKind::Review).unwrap().state,
            ItemState::Held,
            "{case}"
        );
        h.l().unhold(&s.id, now()).unwrap();
        h.run(&c);
        assert_eq!(h.n("runs-review"), 1, "{case}");
    }
}

/// A run that leaves no result is a run all the same, also across restarts.
#[test]
fn runs_that_die_without_a_result_count_and_end_held() {
    let h = H::new("lost");
    let s = h.slice("o/r");
    let c = h.cfg("repair_rounds_max = 2", &[("attempt", "sleep 30", 60)]);
    for run in 1..=3 {
        let mut d = h.bin(&c, 4000);
        h.wait_lines("runs-attempt", run);
        kill(&mut d, "-KILL");
        h.kill_jobs();
    }
    h.run(&c);
    assert_eq!((h.n("runs-attempt"), h.rounds(&s.id)), (3, 2));
    let slice = h.l().get(&s.id).unwrap().unwrap();
    assert!(
        slice
            .hold
            .as_ref()
            .is_some_and(|x| x.cause == HoldCause::RepairBound),
        "{slice:?}"
    );
}

/// The record is written before the job is started: one without a started job counts nothing.
#[test]
fn a_job_that_was_never_started_counts_nothing() {
    let h = H::new("unstarted");
    let s = h.slice("o/r");
    let attempt = h.l().commission_attempt(&s.id, 1).unwrap();
    h.l()
        .acquire_lease(&attempt.id, "t:9", 0, 600, cida::ledger::current_epoch())
        .unwrap();
    fs::create_dir_all(h.p("ledger/jobs")).unwrap();
    let never = h.p("never");
    let record = serde_json::json!({
        "item_id": attempt.id, "holder": "t:9", "reservation_id": "none", "unit": "none",
        "scoped": false, "result_file": never, "peak_file": never, "exit_file": never,
        "pid_file": never, "started_epoch": 1,
    });
    fs::write(
        h.p(&format!("ledger/jobs/{}.json", attempt.id)),
        record.to_string(),
    )
    .unwrap();
    let c = h.cfg("", &[("attempt", PASS, 30)]);
    h.run(&c);
    assert_eq!((h.n("runs-attempt"), h.rounds(&s.id)), (1, 0));
}

/// Each added slice is a change that starts the planner again: the bound ends that.
#[test]
fn a_planner_that_adds_a_slice_at_every_run_comes_to_an_end() {
    let h = H::new("planner-bound");
    let o = h
        .l()
        .add_order("git.example.org/o/r", "t", None, 1)
        .unwrap();
    let add = format!(
        r#"{} ledger add-slice --repo "$CIDA_ITEM_REPO" --title s --order "$CIDA_ITEM_ID" --zone private --work-kind agentic-coding --state-dir "$CIDA_LEDGER_DIR" >/dev/null 2>&1 || echo refused >> $R/refused"#,
        env!("CARGO_BIN_EXE_cida")
    );
    let c = h.cfg("", &[("order", &add, 30)]);
    h.run(&c);
    assert_eq!((h.n("runs-order"), h.n("refused")), (4, 1));
    let state = h.l().snapshot().unwrap();
    let slices = state.items.values().filter(|i| i.kind == ItemKind::Slice);
    assert_eq!(slices.count(), 3);
    assert!(state.items[&o.id].state != ItemState::Terminal);
}

#[test]
fn an_executor_that_cannot_be_bounded_is_refused() {
    let h = H::new("config");
    for (kind, extra, wanted) in [
        ("slice", "", "executors.slice"),
        ("order", "", "max_slices"),
        ("attempt", "max_slices = 3\n", "max_slices"),
    ] {
        let c = h.p("refused.toml");
        fs::write(
            &c,
            format!("[executors.{kind}]\ncommand = [\"true\"]\n{extra}"),
        )
        .unwrap();
        let refused = ExecutorConfig::load(&c).unwrap_err().to_string();
        assert!(refused.contains(wanted), "{kind}: {refused}");
    }
}

impl H {
    /// Run with scopes, so that jobs are armed: a `systemd-run` that makes a fake cgroup of 1 GiB
    /// named after the unit, says the job is in it, and runs what follows `--`.
    fn run_scoped(&self, cfg: &Path) -> DispatchStats {
        // Enough of `systemctl` for `admit enter` to believe it: the unit has an invocation id.
        self.run_scoped_with(cfg, "")
    }
    /// The same, with `first` run before `systemctl` answers.
    fn run_scoped_with(&self, cfg: &Path, first: &str) -> DispatchStats {
        self.run_scoped_as(cfg, first, stopping())
    }
    /// The same, with these settings of admission.
    fn run_scoped_as(&self, cfg: &Path, first: &str, admit_settings: Settings) -> DispatchStats {
        self.scoped(cfg, first, admit_settings).run().unwrap()
    }
    fn scoped(&self, cfg: &Path, first: &str, admit_settings: Settings) -> Dispatcher {
        let launcher = self.p("bin/systemd-run");
        let script = r#"#!/usr/bin/env bash
R=ROOT
expand=1
for a in "$@"; do case $a in --unit=*) unit=${a#--unit=} ;; --expand-environment=no) expand= ;; --) break ;; esac; done
mkdir -p $R/cg/$unit
cp $R/cg/x/memory.current $R/cg/x/memory.max $R/cg/$unit/
printf 'anon 1073741824\nshmem 0\n' > $R/cg/$unit/memory.stat
printf '0::/%s\n' $unit > $R/proc/self/cgroup
while [ "$1" != -- ]; do shift; done
shift
# As systemd-run does with a scope's command unless told not to: `$$` is its escape for `$`.
[ -z "$expand" ] || set -- "${@//\$\$/\$}"
exec "$@"
"#;
        fs::write(
            &launcher,
            script.replace("ROOT", &self.root.display().to_string()),
        )
        .unwrap();
        test_exe::make_executable(&launcher);
        let manager = self.p("bin/systemctl");
        let answers = "case \"$2 $5\" in 'show InvocationID') echo 1 ;; 'show ControlGroup') echo \"/$3\" ;; 'show '*) echo ;; *) exit 1 ;; esac\n";
        fs::write(&manager, format!("#!/usr/bin/env bash\n{first}\n{answers}")).unwrap();
        test_exe::make_executable(&manager);
        Dispatcher::new(DispatchOptions {
            config: ExecutorConfig::load(cfg).unwrap(),
            ledger_dir: self.p("ledger"),
            state_dir: self.p("state"),
            proc_root: self.p("proc"),
            cgroup_root: self.p("cg"),
            systemd_run: launcher.display().to_string(),
            systemctl: manager.display().to_string(),
            current_exe: PathBuf::from(env!("CARGO_BIN_EXE_cida")),
            use_systemd: true,
            admit_settings,
            until_idle: true,
            max_ticks: Some(NET_TICKS),
            tick_override_ms: Some(50),
            holder_prefix: "t".into(),
            test_stall_ready: false,
        })
    }
    fn events(&self) -> String {
        fs::read_to_string(self.p("state/events.jsonl")).unwrap_or_default()
    }
}

/// Shell that reads pages back from swap, fast, for `$1` rounds of a tenth of a second.
const SWAPPING: &str = r#"swapping() { for i in $(seq 1 $1); do printf 'pswpin %s\npswpout 0\nworkingset_refault_anon %s\n' $((i * 100000)) $i > $R/proc/v; mv $R/proc/v $R/proc/vmstat; sleep 0.1; done; }
"#;

/// Over its declared size with swap busy, but memory to spare: noted, not stopped.
#[test]
fn a_job_over_its_size_is_left_alone_while_memory_has_room() {
    let h = H::new("size-room");
    h.slice("o/r");
    let build = format!("{SWAPPING}swapping 30\n{PASS}");
    let c = h.cfg(
        "pressure_window_secs = 1\npressure_windows = 1",
        &[("attempt", &build, 30)],
    );
    let st = h.run_scoped(&c);
    let state = h.l().snapshot().unwrap();
    assert!(
        state
            .items
            .values()
            .any(|i| matches!(i.outcome, Some(Outcome::Passed { .. }))),
        "{st:?} {}",
        h.events()
    );
    assert_eq!(h.events().matches("over_declared_size").count(), 1);
    assert_eq!(h.events().matches("stopped_over_size").count(), 0);
}

/// Over its size and memory short: its scope is stopped, and it was an attempt.
#[test]
fn a_job_over_its_size_is_stopped_when_memory_is_short() {
    let h = H::new("size-short");
    let s = h.slice("o/r");
    let build = format!(
        "{SWAPPING}printf 'MemTotal: 67108864 kB\\nMemAvailable: 1048576 kB\\n' > $R/proc/m; mv $R/proc/m $R/proc/meminfo\nswapping 200\necho survived >> $R/survived"
    );
    let c = h.cfg(
        "pressure_window_secs = 1\npressure_windows = 1\nretry_wait_secs = 600",
        &[("attempt", &build, 30)],
    );
    let st = run_to(&mut h.scoped(&c, "", stopping()), || {
        let state = h.l().snapshot().unwrap();
        state.items.values().any(|i| i.outcome.is_some())
    });
    let state = h.l().snapshot().unwrap();
    assert!(
        state.items.values().any(|i| matches!(
            &i.outcome,
            Some(Outcome::Failed { class: FailureClass::Transport, reason })
                if reason.contains("memory was short") && reason.contains("1024 MiB")
        )),
        "{st:?} {}",
        h.events()
    );
    assert_eq!((h.n("survived"), h.rounds(&s.id)), (0, 1));
    assert_eq!(h.events().matches("stopped_over_size").count(), 1);
}

/// A check is never stopped for its size, whatever the declaration lists as stoppable.
#[test]
fn a_check_over_its_size_is_not_stopped_when_memory_is_short() {
    let h = H::new("size-check");
    h.slice("o/r");
    let check = format!(
        "{SWAPPING}printf 'MemTotal: 67108864 kB\\nMemAvailable: 1048576 kB\\n' > $R/proc/m; mv $R/proc/m $R/proc/meminfo\nswapping 40\necho survived >> $R/survived"
    );
    let c = h.cfg(
        "pressure_window_secs = 1\npressure_windows = 1",
        &[
            ("attempt", PASS, 30),
            ("review", LAND, 30),
            ("check", &check, 30),
        ],
    );
    let settings = Settings {
        stop_over_reservation: true,
        stoppable_classes: ["attempt", "review", "check"].map(String::from).to_vec(),
        ..Settings::default()
    };
    let st = h.run_scoped_as(&c, "", settings);
    let state = h.l().snapshot().unwrap();
    assert!(
        state
            .items
            .values()
            .any(|i| matches!(i.outcome, Some(Outcome::Green))),
        "{st:?} {}",
        h.events()
    );
    assert_eq!(h.n("survived"), 1);
    assert_eq!(h.events().matches("stopped_over_size").count(), 0);
}

/// A `systemctl` that fails once when the job starts is asked again, and the job runs.
#[test]
fn a_systemctl_that_fails_once_does_not_become_a_verdict() {
    let h = H::new("systemctl-once");
    let s = h.slice("o/r");
    let c = h.cfg("", &[("attempt", PASS, 30)]);
    let asked = h.p("asked");
    let once = format!("[ -e {0} ] || {{ touch {0}; exit 1; }}", asked.display());
    let st = h.run_scoped_with(&c, &once);
    let state = h.l().snapshot().unwrap();
    assert!(asked.exists());
    assert!(
        state
            .items
            .values()
            .any(|i| matches!(i.outcome, Some(Outcome::Passed { .. }))),
        "{st:?} {}",
        h.events()
    );
    assert_eq!(h.rounds(&s.id), 0);
}

/// One that never answers leaves the job unstarted: no verdict, no round, a wait, one event.
#[test]
fn a_job_that_could_not_be_started_is_not_judged() {
    let h = H::new("systemctl-never");
    let s = h.slice("o/r");
    let build = format!("echo ran >> $R/ran\n{PASS}");
    let c = h.cfg(
        "retry_wait_secs = 600\ncheck_transport_limit = 1",
        &[("attempt", &build, 30)],
    );
    let never = "[ \"$2\" != show ] || exit 1";
    let st = run_to(&mut h.scoped(&c, never, stopping()), || {
        h.events().contains("not_started")
    });
    let state = h.l().snapshot().unwrap();
    assert!(
        state
            .items
            .values()
            .filter(|i| i.kind == ItemKind::Attempt)
            .all(|i| i.outcome.is_none()),
        "{st:?} {}",
        h.events()
    );
    assert_eq!((h.n("ran"), h.rounds(&s.id)), (0, 0));
    assert_eq!(
        h.events().matches("not_started").count(),
        1,
        "{}",
        h.events()
    );
}

/// A reviewed commit that is gone: looked for three times, then that slice alone waits for a
/// person, without a paid round, and the other landing of the repository goes on.
#[test]
fn a_lost_commit_holds_only_its_slice_after_a_few_tries() {
    let h = H::new("lost-commit");
    let lost = h.slice("o/r");
    let other = h.slice("o/r");
    let landing = format!(
        r#"if [ "$CIDA_ITEM_SLICE_ID" = {} ]; then echo x >> $R/lost; echo '{{"outcome":"refused","refusal":"lost","reason":"not kept"}}' > "$CIDA_RESULT_FILE"; else echo '{{"outcome":"landed","commit_id":"'"$CIDA_ITEM_COMMIT_ID"'"}}' > "$CIDA_RESULT_FILE"; fi"#,
        lost.id
    );
    let c = h.cfg(
        "retry_wait_secs = 0\ncheck_transport_limit = 3",
        &[
            ("attempt", PASS, 30),
            ("review", LAND, 30),
            ("check", "true", 30),
            ("landing", &landing, 30),
        ],
    );
    let st = h.run(&c);
    assert_eq!(h.n("lost"), 3, "{st:?}");
    let slice = h.l().get(&lost.id).unwrap().unwrap();
    assert_eq!(slice.state, ItemState::Held, "{st:?}");
    assert!(slice.hold.unwrap().reason.contains("not found 3 times"));
    assert_eq!(h.rounds(&lost.id), 0);
    let other = h.l().get(&other.id).unwrap().unwrap();
    assert!(
        matches!(other.outcome, Some(Outcome::Landed { .. })),
        "{:?}",
        other.outcome
    );
    assert_eq!(h.events().matches("commit_lost").count(), 1);
}

/// Abandoned while its build runs: the build is stopped, and the ledger says abandoned.
#[test]
fn a_build_of_a_slice_abandoned_meanwhile_is_stopped() {
    let h = H::new("drop-running");
    let s = h.slice("o/r");
    let build = format!(
        "{} ledger outcome {} --outcome abandoned --reason no --by owner >> $R/said\nsleep 30\necho finished >> $R/finished",
        env!("CARGO_BIN_EXE_cida"),
        s.id
    );
    let c = h.cfg("", &[("attempt", &build, 60)]);
    let started = Instant::now();
    h.run(&c);
    assert!(started.elapsed() < Duration::from_secs(25));
    assert_eq!(h.n("finished"), 0);
    let state = h.l().snapshot().unwrap();
    assert!(
        state
            .items
            .values()
            .all(|i| matches!(i.outcome, Some(Outcome::Abandoned { .. }))),
        "{:?}",
        state
            .items
            .values()
            .map(|i| (&i.id, i.state))
            .collect::<Vec<_>>()
    );
}

/// A hold placed while a build runs says that the build ends first.
#[test]
fn a_hold_names_what_still_runs() {
    let h = H::new("hold-running");
    let s = h.slice("o/r");
    let build = format!(
        "{} ledger hold {} --reason late > $R/said\n{PASS}",
        env!("CARGO_BIN_EXE_cida"),
        s.id
    );
    let c = h.cfg("", &[("attempt", &build, 30)]);
    h.run(&c);
    let said = fs::read_to_string(h.p("said")).unwrap();
    assert!(
        said.contains("is still running: it ends first") && said.contains("attempt att-"),
        "{said}"
    );
}

/// A builder that says the whole slice has to wait holds the slice, not only its own run.
#[test]
fn a_refusal_for_the_slice_holds_the_slice() {
    let h = H::new("held-slice");
    let s = h.slice("o/r");
    let build = r#"echo '{"outcome":"held","scope":"slice","reason":"a person wrote a commit"}' > "$CIDA_RESULT_FILE""#;
    let c = h.cfg("", &[("attempt", build, 30)]);
    h.run(&c);
    let slice = h.l().get(&s.id).unwrap().unwrap();
    assert_eq!(slice.state, ItemState::Held);
    assert_eq!(slice.hold.unwrap().reason, "a person wrote a commit");
    assert_eq!(h.events().matches("executor_refused").count(), 1);
}

/// Replayed three times, a slice lands next: the other one, ready meanwhile, waits for it even
/// while the first is back in review.
#[test]
fn after_three_replays_nothing_else_lands_first() {
    let h = H::new("replay-bound");
    let often = h.slice("o/r");
    let other = h.slice("o/r");
    let build = format!(
        r#"[ "$CIDA_ITEM_SLICE_ID" = {} ] && for i in $(seq 1200); do [ -e $R/thrice ] && break; sleep 0.05; done
{PASS}"#,
        other.id
    );
    let review = format!(
        r#"[ "$CIDA_ITEM_SLICE_ID" != {} ] || [ ! -e $R/thrice ] || sleep 3
{LAND}"#,
        often.id
    );
    let landing = format!(
        r#"if [ "$CIDA_ITEM_SLICE_ID" = {0} ]; then
  echo x >> $R/often; n=$(wc -l < $R/often)
  if [ $n -le 3 ]; then
    [ $n -lt 3 ] || touch $R/thrice
    echo '{{"outcome":"replayed","base_commit":"m'$n'","commit_id":"r'$n'","identical":"no"}}' > "$CIDA_RESULT_FILE"
    exit 0
  fi
fi
echo "$CIDA_ITEM_SLICE_ID" >> $R/landed
echo '{{"outcome":"landed","commit_id":"'"$CIDA_ITEM_COMMIT_ID"'"}}' > "$CIDA_RESULT_FILE""#,
        often.id
    );
    let c = h.cfg(
        "retry_wait_secs = 0",
        &[
            ("attempt", &build, 30),
            ("review", &review, 30),
            ("check", "true", 30),
            ("landing", &landing, 30),
        ],
    );
    let st = h.run(&c);
    let landed = fs::read_to_string(h.p("landed")).unwrap_or_default();
    assert_eq!(
        landed.lines().collect::<Vec<_>>(),
        [often.id.as_str(), other.id.as_str()],
        "{st:?}"
    );
    // A landing's script may say nothing; its log still says what came of it.
    let logs: String = fs::read_dir(h.p("state/logs"))
        .unwrap()
        .map(|e| fs::read_to_string(e.unwrap().path()).unwrap_or_default())
        .collect();
    for said in ["cida: replayed; next: ", "cida: landed; next: "] {
        assert!(logs.contains(said), "{said}: {logs}");
    }
}

/// Replayed three times and then left to a planner nobody configured, a slice holds nothing up:
/// the others of its repository land.
#[test]
fn a_replayed_slice_that_waits_for_a_planner_lets_the_others_land() {
    let h = H::new("replay-planner");
    let often = h.slice("o/r");
    let other = h.slice("o/r");
    // The other one is built only once the first has been replayed three times and then refused;
    // from then on every build of the first fails, until it is to be replanned.
    let build = format!(
        r#"if [ "$CIDA_ITEM_SLICE_ID" = {} ]; then [ ! -e $R/refused ] || exit 3
else for i in $(seq 1200); do [ -e $R/refused ] && break; sleep 0.05; done; fi
{PASS}"#,
        often.id
    );
    let landing = format!(
        r#"if [ "$CIDA_ITEM_SLICE_ID" = {} ]; then
  echo x >> $R/often; n=$(wc -l < $R/often)
  if [ $n -le 3 ]; then
    echo '{{"outcome":"replayed","base_commit":"m'$n'","commit_id":"r'$n'","identical":"no"}}' > "$CIDA_RESULT_FILE"
  else
    touch $R/refused; echo '{{"outcome":"refused","refusal":"conflict","reason":"c"}}' > "$CIDA_RESULT_FILE"
  fi
  exit 0
fi
echo "$CIDA_ITEM_SLICE_ID" >> $R/landed
echo '{{"outcome":"landed","commit_id":"'"$CIDA_ITEM_COMMIT_ID"'"}}' > "$CIDA_RESULT_FILE""#,
        often.id
    );
    let c = h.cfg(
        "retry_wait_secs = 0",
        &[
            ("attempt", &build, 30),
            ("review", LAND, 30),
            ("check", "true", 30),
            ("landing", &landing, 30),
        ],
    );
    let st = h.run(&c);
    let why = h.l().why(&often.id, 9).unwrap().summary;
    assert!(why.contains("order"), "{why}");
    assert_eq!(
        fs::read_to_string(h.p("landed")).unwrap_or_default().trim(),
        other.id,
        "{why} {st:?}"
    );
}

/// The later of two slices on the same paths starts from the main that holds the earlier one.
#[test]
fn a_slice_on_the_same_paths_starts_after_the_other_has_landed() {
    let h = H::new("paths");
    let on_src = || {
        h.l()
            .add_slice_on(
                "o/r",
                "t",
                None,
                None,
                &[],
                Some("b0"),
                None,
                CLASS,
                &["src".to_string()],
                None,
                1,
            )
            .unwrap()
    };
    let (first, second) = (on_src(), on_src());
    let note = |what: &str| format!("echo \"$CIDA_ITEM_SLICE_ID {what}\" >> $R/order\n");
    let build = format!("{}sleep 0.3\n{PASS}", note("build"));
    let land = note("land");
    let c = h.cfg(
        "",
        &[
            ("attempt", &build, 30),
            ("review", LAND, 30),
            ("check", "exit 0", 30),
            ("landing", &land, 30),
        ],
    );
    h.run(&c);
    let order = fs::read_to_string(h.p("order")).unwrap();
    assert_eq!(
        order.lines().collect::<Vec<_>>(),
        [
            format!("{} build", first.id),
            format!("{} land", first.id),
            format!("{} build", second.id),
            format!("{} land", second.id),
        ]
    );
}

/// The dispatcher is down while a landing publishes, and the slice or its order is abandoned
/// meanwhile: the commit is on the target all the same, and the next dispatcher says so.
#[test]
fn a_landing_that_published_while_it_was_given_up_is_recorded_as_landed() {
    let cases = [
        ("slice abandoned", false),
        ("order abandoned", false),
        ("job died too", false),
        ("reconciled meanwhile", false),
        ("target unreadable at first", true),
    ];
    for (case, unreadable) in cases {
        let h = H::new("given-up");
        let order = h.l().add_order("o/r", "t", None, 1).unwrap();
        let s = h
            .l()
            .add_slice(
                "o/r",
                "t",
                Some(&order.id),
                None,
                &[],
                Some("b0"),
                None,
                CLASS,
                1,
            )
            .unwrap();
        let sleep = if case == "job died too" { 30 } else { 1 };
        let land = format!("echo x >> $R/pushed\nsleep {sleep}");
        let c = h.cfg(
            "",
            &[
                ("attempt", PASS, 30),
                ("review", LAND, 30),
                ("check", "exit 0", 30),
                ("landing", &land, 60),
            ],
        );
        // The first question of the second dispatcher may find the target unreadable.
        let fail = if unreadable {
            "[ ! -f $R/pushed ] || [ -f $R/asked ] || { touch $R/asked; exit 3; }\n"
        } else {
            ""
        };
        h.landed(&c, &format!("{fail}test -f $R/pushed"));
        let mut d = h.bin(&c, 4000);
        h.wait("pushed");
        kill(&mut d, "-KILL");
        let now = cida::ledger::current_epoch;
        let whom = if case == "order abandoned" {
            &order.id
        } else {
            &s.id
        };
        let abandoned = Outcome::Abandoned {
            reason: "no longer wanted".into(),
            by: "owner".into(),
        };
        h.l().record_outcome(whom, abandoned, now()).unwrap();
        match case {
            "job died too" => h.kill_jobs(),
            "reconciled meanwhile" => {
                h.l().reconcile(now()).unwrap();
            }
            _ => {}
        }
        h.run(&c);
        let slice = h.l().get(&s.id).unwrap().unwrap();
        assert!(
            matches!(slice.outcome, Some(Outcome::Landed { .. })),
            "{case}: {slice:?}"
        );
        assert_eq!(h.n("runs-landing"), 1, "{case}");
    }
}

/// A planner that fails, or dies with the machine, is run once more; then its order is held.
#[test]
fn a_planner_that_comes_to_nothing_twice_waits_for_a_person() {
    for case in ["fails", "dies with the machine"] {
        let h = H::new("planner-lost");
        let o = h.l().add_order("o/r", "t", None, 1).unwrap();
        let body = if case == "fails" {
            "exit 1"
        } else {
            "sleep 30"
        };
        let c = h.cfg("retry_wait_secs = 0", &[("order", body, 60)]);
        if case == "dies with the machine" {
            for run in 1..=2 {
                let mut d = h.bin(&c, 4000);
                h.wait_lines("runs-order", run);
                kill(&mut d, "-KILL");
                h.kill_jobs();
            }
        }
        h.run(&c);
        let order = h.l().get(&o.id).unwrap().unwrap();
        assert_eq!(
            (h.n("runs-order"), order.state),
            (2, ItemState::Held),
            "{case}: {order:?}"
        );
    }
}

/// The landing learns which red commit its slice repairs; any other slice says none.
#[test]
fn a_landing_is_told_the_red_commit_its_slice_repairs() {
    let h = H::new("repair-env");
    let red = "a".repeat(40);
    let add = |repo: &str, repairs: Option<&str>| {
        h.l()
            .add_slice_on(
                repo,
                "t",
                None,
                None,
                &[],
                Some("b0"),
                None,
                CLASS,
                &[],
                repairs,
                1,
            )
            .unwrap()
    };
    let (repair, plain) = (add("o/r", Some(&red)), add("o/s", None));
    let land = "echo \"$CIDA_ITEM_SLICE_ID:$CIDA_ITEM_REPAIRS\" >> $R/told";
    let c = h.cfg(
        "",
        &[
            ("attempt", PASS, 30),
            ("review", LAND, 30),
            ("check", "exit 0", 30),
            ("landing", land, 30),
        ],
    );
    h.run(&c);
    let told = fs::read_to_string(h.p("told")).unwrap();
    let mut told: Vec<&str> = told.lines().collect();
    told.sort_unstable();
    assert_eq!(
        told,
        [format!("{}:{red}", repair.id), format!("{}:", plain.id)]
    );
}

/// What a scope is started with reaches it as written: `systemd-run` expands `$` in the command of a
/// scope unless told not to, and the wrapper's pid file held "$" instead of its number.
#[test]
fn a_scoped_job_writes_its_own_pid_and_runs_once() {
    let h = H::new("scope-pid");
    h.slice("o/r");
    let c = h.cfg("", &[("attempt", PASS, 30), ("review", LAND, 30)]);
    let st = h.run_scoped(&c);
    let pids: Vec<String> = fs::read_dir(h.p("state/results"))
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "pid"))
        .map(|e| fs::read_to_string(e.path()).unwrap())
        .collect();
    assert_eq!(pids.len(), 2, "{pids:?} {st:?}");
    assert!(
        pids.iter().all(|p| p.trim().parse::<u32>().is_ok()),
        "{pids:?} {st:?}"
    );
    assert_eq!((h.n("runs-attempt"), h.n("runs-review")), (1, 1));
}

/// Whether the process still runs; a zombie does not.
fn process_runs(pid: &str) -> bool {
    fs::read_to_string(format!("/proc/{}/stat", pid.trim())).is_ok_and(|stat| {
        stat.rsplit(") ")
            .next()
            .is_some_and(|rest| !rest.starts_with('Z'))
    })
}

/// A job that starts a process of its own, says so, and waits.
const HANGS: &str = r#"sleep 300 & echo $! > $R/child; echo x >> $R/started; wait"#;

/// Given up while its build runs, and the dispatcher killed in between: nothing is written as ended
/// while the job runs; the next dispatcher ends the whole tree, then writes the end.
#[test]
fn an_abandoned_slice_ends_its_job_before_it_is_written_as_ended() {
    let h = H::new("abandon-kill");
    let s = h.slice("o/r");
    let c = h.cfg("", &[("attempt", HANGS, 600), ("review", LAND, 30)]);
    let mut first = h.bin(&c, 100_000);
    h.wait("started");
    first.kill().unwrap();
    first.wait().unwrap();

    let cli = Command::new(env!("CARGO_BIN_EXE_cida"))
        .args(["ledger", "outcome", &s.id, "--outcome", "abandoned"])
        .args(["--reason", "not wanted", "--by", "owner", "--state-dir"])
        .arg(h.p("ledger"))
        .output()
        .unwrap();
    assert!(cli.status.success(), "{cli:?}");
    assert!(
        String::from_utf8_lossy(&cli.stdout).contains("ends"),
        "{cli:?}"
    );
    let child = fs::read_to_string(h.p("child")).unwrap();
    let noted = h.l().get(&s.id).unwrap().unwrap();
    assert_ne!(noted.state, ItemState::Terminal);
    assert!(noted.abandoning.is_some() && process_runs(&child));

    let st = h.run(&c);
    let slice = h.l().get(&s.id).unwrap().unwrap();
    assert!(
        matches!(slice.outcome, Some(Outcome::Abandoned { .. })),
        "{slice:?} {st:?}"
    );
    assert!(!process_runs(&child), "the job's own process still runs");
    assert_eq!((h.n("runs-attempt"), h.n("runs-review")), (1, 0));
    let ledger = h.l();
    for item in ledger.snapshot().unwrap().items.values() {
        assert_eq!(item.state, ItemState::Terminal, "{item:?}");
    }
}

/// Gives the slice up as soon as `seen` exists.
fn abandon_when(h: &H, seen: &str, id: &str) -> std::thread::JoinHandle<Abandonment> {
    let (ledger, seen, id) = (h.p("ledger"), h.p(seen), id.to_string());
    std::thread::spawn(move || {
        for _ in 0..1500 {
            if seen.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ledger::open(ledger)
            .request_abandon(&id, "not wanted", "owner", 2)
            .unwrap()
    })
}

const TO_THE_LANDING: [(&str, &str, u64); 3] = [
    ("attempt", PASS, 30),
    ("review", LAND, 30),
    ("check", "true", 30),
];

fn landing_cfg(h: &H, landing: &str) -> PathBuf {
    let mut executors = TO_THE_LANDING.to_vec();
    executors.push(("landing", landing, 600));
    h.cfg("", &executors)
}

/// Given up while its landing pushes: the forge goes on taking the push when the client is gone,
/// so the landing is left to end. The forge here is a `receive-pack` in a session of its own,
/// with a hook that takes two seconds.
#[test]
fn a_landing_that_is_pushing_is_not_stopped() {
    let h = H::new("abandon-push");
    let s = h.slice("o/r");
    let root = h.root.display().to_string();
    let sh = |script: String| {
        let ok = Command::new("bash")
            .args(["-ec", &script])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap();
        assert!(ok.success(), "{script}");
    };
    sh(format!(
        "git init -q --bare {root}/forge.git; git init -q -b main {root}/work; \
         git -C {root}/work -c user.name=t -c user.email=t@example.invalid \
         commit -q --no-gpg-sign --allow-empty -m one"
    ));
    let hook = h.p("forge.git/hooks/pre-receive");
    fs::write(&hook, format!("#!/bin/sh\ntouch {root}/inhook\nsleep 2\n")).unwrap();
    test_exe::make_executable(&hook);
    let landing = r#"GIT_CONFIG_GLOBAL=/dev/null git -C $R/work -c protocol.ext.allow=always push -q "ext::setsid git-receive-pack $R/forge.git" HEAD:refs/heads/main && echo "{\"outcome\":\"landed\",\"commit_id\":\"$CIDA_ITEM_COMMIT_ID\"}" > "$CIDA_RESULT_FILE""#;
    let c = landing_cfg(&h, landing);
    h.landed(
        &c,
        "git -C $R/forge.git rev-parse -q --verify main >/dev/null",
    );
    let abandon = abandon_when(&h, "inhook", &s.id);
    let st = h.run(&c);
    assert!(matches!(abandon.join().unwrap(), Abandonment::Noted(_)));
    // The hook has had its time, whatever became of the client.
    std::thread::sleep(Duration::from_secs(3));
    sh(format!(
        "git -C {root}/forge.git rev-parse -q --verify main"
    ));
    let slice = h.l().get(&s.id).unwrap().unwrap();
    assert!(
        matches!(slice.outcome, Some(Outcome::Landed { .. })),
        "{slice:?} {st:?}"
    );
    assert_eq!(h.events().matches("landed_after_abandon").count(), 1);
}

/// A landing that says when it begins to publish is stopped before that and left alone after.
#[test]
fn a_landing_that_marks_its_push_is_stopped_only_before_it() {
    let before = r#": > "$CIDA_PUBLISH_GATE.armed"; sleep 300 & echo $! > $R/child; echo x >> $R/started; wait"#;
    let after = r#": > "$CIDA_PUBLISH_GATE.armed"; (set -C; echo publish > "$CIDA_PUBLISH_GATE") || exit 1; echo x >> $R/started; sleep 2; touch $R/published; echo "{\"outcome\":\"landed\",\"commit_id\":\"$CIDA_ITEM_COMMIT_ID\"}" > "$CIDA_RESULT_FILE""#;
    for (name, landing, published) in [("gate-before", before, false), ("gate-after", after, true)]
    {
        let h = H::new(name);
        let s = h.slice("o/r");
        let c = landing_cfg(&h, landing);
        h.landed(&c, "[ -e $R/published ]");
        let abandon = abandon_when(&h, "started", &s.id);
        let st = h.run(&c);
        abandon.join().unwrap();
        let slice = h.l().get(&s.id).unwrap().unwrap();
        match &slice.outcome {
            Some(Outcome::Landed { .. }) if published => {}
            Some(Outcome::Abandoned { .. }) if !published => {
                assert!(!process_runs(&fs::read_to_string(h.p("child")).unwrap()));
            }
            other => panic!("{name}: {other:?} {st:?}"),
        }
        assert_eq!(h.n("runs-landing"), 1, "{name}");
    }
}

/// A landing that is still open when its slice is given up, its client gone, say: the forge is
/// asked before the slice is written as ended.
#[test]
fn an_open_landing_is_asked_about_before_its_slice_is_written_as_ended() {
    for published in [true, false] {
        let h = H::new("abandon-open");
        let s = h.slice("o/r");
        let c = h.cfg("", &TO_THE_LANDING);
        h.run(&c);
        let ledger = h.l();
        let open = |kind: ItemKind| {
            let state = h.l().snapshot().unwrap();
            state.items.values().any(|i| i.kind == kind)
        };
        assert!(open(ItemKind::Landing), "no landing waits");
        let noted = ledger
            .request_abandon(&s.id, "not wanted", "owner", 2)
            .unwrap();
        assert!(matches!(noted, Abandonment::Noted(_)), "{noted:?}");
        let c = landing_cfg(&h, "exit 1");
        h.landed(&c, if published { "true" } else { "false" });
        let st = h.run(&c);
        let slice = h.l().get(&s.id).unwrap().unwrap();
        match &slice.outcome {
            Some(Outcome::Landed { .. }) if published => {}
            Some(Outcome::Abandoned { .. }) if !published => {}
            other => panic!("published={published}: {other:?} {st:?}"),
        }
        assert_eq!(h.n("runs-landing"), 0);
    }
}

/// Held, then given up while its build runs: a run that ends when idle does not leave it "held".
#[test]
fn a_run_is_not_idle_while_something_given_up_is_open() {
    let h = H::new("abandon-idle");
    let s = h.slice("o/r");
    let c = h.cfg("", &[("attempt", HANGS, 600)]);
    let (ledger, started, id) = (h.p("ledger"), h.p("started"), s.id.clone());
    let abandon = std::thread::spawn(move || {
        for _ in 0..1500 {
            if started.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let ledger = Ledger::open(ledger);
        ledger.hold(&id, "stop", Some("owner"), None, 2).unwrap();
        ledger
            .request_abandon(&id, "not wanted", "owner", 2)
            .unwrap()
    });
    let status = Command::new(env!("CARGO_BIN_EXE_cida"))
        .args(["run", "--until-idle", "--no-systemd", "--executors"])
        .arg(&c)
        .arg("--ledger-dir")
        .arg(h.p("ledger"))
        .arg("--state-dir")
        .arg(h.p("state"))
        .arg("--proc-root")
        .arg(h.p("proc"))
        .arg("--cgroup-root")
        .arg(h.p("cg"))
        .status()
        .unwrap();
    abandon.join().unwrap();
    assert!(status.success());
    let slice = h.l().get(&s.id).unwrap().unwrap();
    assert!(
        matches!(slice.outcome, Some(Outcome::Abandoned { .. })),
        "{slice:?}"
    );
}

/// Held while its build runs, and the dispatcher killed in between: the job finishes, its result is
/// recorded and nothing new starts.
#[test]
fn a_held_slice_lets_its_job_finish_and_starts_nothing_new() {
    let h = H::new("hold-kill");
    let s = h.slice("o/r");
    let build = format!("echo x >> $R/started; while [ ! -e $R/go ]; do sleep 0.05; done\n{PASS}");
    let c = h.cfg("", &[("attempt", &build, 600), ("review", LAND, 30)]);
    let mut first = h.bin(&c, 100_000);
    h.wait("started");
    first.kill().unwrap();
    first.wait().unwrap();
    h.l().hold(&s.id, "wait", Some("owner"), None, 2).unwrap();
    fs::write(h.p("go"), "").unwrap();

    let st = h.run(&c);
    let ledger = h.l();
    let state = ledger.snapshot().unwrap();
    let of = |kind: ItemKind| state.items.values().filter(move |i| i.kind == kind);
    assert!(
        of(ItemKind::Attempt).all(|a| matches!(a.outcome, Some(Outcome::Passed { .. }))),
        "{state:?} {st:?}"
    );
    assert!(of(ItemKind::Review).all(|r| r.state == ItemState::Held));
    assert_eq!(of(ItemKind::Review).count(), 1);
    assert_eq!((h.n("runs-attempt"), h.n("runs-review")), (1, 0));
}
