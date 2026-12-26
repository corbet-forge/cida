//! CLI test: the built binary against fake /proc and cgroup roots via the hidden --proc-root/--cgroup-root flags.

#[path = "../../testsupport/folders.rs"]
mod testsupport;

#[path = "../src/test_exe.rs"]
mod test_exe;

#[test]
fn cli_binary_against_fake_roots_allow_and_refuse() {
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    static CLI_NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = CLI_NEXT.fetch_add(1, AtomicOrdering::SeqCst);
    let root = std::env::temp_dir().join(format!("cida-admit-cli-{}-{n}", std::process::id()));
    testsupport::gone_with_the_test(&root);
    let _ = std::fs::remove_dir_all(&root);
    let proc = root.join("proc");
    let cgroup = root.join("cgroup");
    let state = root.join("state");
    std::fs::create_dir_all(proc.join("pressure")).expect("mkdir");
    std::fs::create_dir_all(proc.join("spl/kstat/zfs")).expect("mkdir");
    std::fs::create_dir_all(proc.join("self")).expect("mkdir");
    std::fs::create_dir_all(cgroup.join("worker1")).expect("mkdir");
    std::fs::create_dir_all(&state).expect("mkdir");
    std::fs::write(
        proc.join("meminfo"),
        "MemTotal: 65536000 kB\nMemAvailable: 56623104 kB\n",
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
    std::fs::write(proc.join("vmstat"), "workingset_refault_file 100\n").expect("w");
    std::fs::write(proc.join("self/cgroup"), "0::/worker1\n").expect("w");
    std::fs::write(cgroup.join("worker1/memory.current"), "1288192\n").expect("w");
    std::fs::write(cgroup.join("worker1/memory.max"), "max\n").expect("w");

    let bin = env!("CARGO_BIN_EXE_cida");
    let run = |extra: &[&str]| {
        std::process::Command::new(bin)
            .args([
                "admit",
                "--class",
                "builder",
                "--peak-mib",
                "3072",
                "--want",
                "3",
                "--refault-window-ms",
                "0",
                "--json",
                "--proc-root",
            ])
            .arg(&proc)
            .arg("--cgroup-root")
            .arg(&cgroup)
            .arg("--state-dir")
            .arg(&state)
            .args(extra)
            .output()
            .expect("run cida")
    };
    let out = run(&[]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("stdout is one JSON object");
    assert_eq!(doc["verdict"], serde_json::json!("allow"));
    assert_eq!(doc["granted"], serde_json::json!(3));
    assert_eq!(doc["peak_source"], serde_json::json!("declared"));
    assert_eq!(doc["peak_kib"], serde_json::json!(3072 * 1024));
    assert_eq!(doc["mem_available_kib"], serde_json::json!(56623104));
    assert_eq!(doc["slots"], serde_json::json!(18));

    // Same fake tree, but PSI `some` at/above the old gates and file refaults
    // high: measurements only now — swap is quiet, so admission allows.
    std::fs::write(
        proc.join("pressure/memory"),
        "some avg10=9.00 avg60=9.00 avg300=0.00 total=1\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
    )
    .expect("w");
    std::fs::write(
        proc.join("vmstat"),
        "workingset_refault_file 100\nworkingset_refault_anon 100\npswpout 900000\npswpin 100\n",
    )
    .expect("w");
    let out = run(&[]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(doc["verdict"], serde_json::json!("allow"), "{doc}");
    assert_eq!(doc["reasons"], serde_json::json!([]));

    // Unmeasured swap-in at a zero window with PSI `full` stalling at/above
    // its gate: swap quietness is unknown, so admission refuses as `swapin`
    // (exit 1) instead of waving the worker through on no reading. The
    // refusal must be explainable from the document alone.
    std::fs::write(
        proc.join("pressure/memory"),
        "some avg10=9.00 avg60=9.00 avg300=0.00 total=1\nfull avg10=9.00 avg60=9.00 avg300=0.00 total=0\n",
    )
    .expect("w");
    let out = run(&[]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(doc["verdict"], serde_json::json!("refuse"), "{doc}");
    assert_eq!(doc["reasons"], serde_json::json!(["swapin"]), "{doc}");
    assert_eq!(doc["swapin"], serde_json::json!("not available"), "{doc}");
    assert_eq!(doc["swapin_per_s"], serde_json::Value::Null, "{doc}");
    assert_eq!(doc["pressure_full_avg10"], serde_json::json!(9.0), "{doc}");

    // And unreadable MemAvailable fails closed with exit 1.
    std::fs::remove_file(proc.join("meminfo")).expect("rm");
    let out = run(&[]);
    assert_eq!(out.status.code(), Some(1));
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(doc["verdict"], serde_json::json!("refuse"));
    assert!(doc["reasons"][0]
        .as_str()
        .expect("reason")
        .starts_with("unreadable:"));

    // Text mode, one line.
    std::fs::write(proc.join("meminfo"), "MemAvailable: 56623104 kB\n").expect("w");
    std::fs::write(
        proc.join("pressure/memory"),
        "some avg10=0.00 avg60=0.08 avg300=0.00 total=1\n",
    )
    .expect("w");
    let out = std::process::Command::new(bin)
        .args([
            "admit",
            "--class",
            "builder",
            "--peak-mib",
            "3072",
            "--want",
            "3",
            "--refault-window-ms",
            "0",
        ])
        .arg("--proc-root")
        .arg(&proc)
        .arg("--cgroup-root")
        .arg(&cgroup)
        .arg("--state-dir")
        .arg(&state)
        .output()
        .expect("run cida");
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.starts_with("allow 3 of 3 (class builder, peak 3.0 GiB declared): budget"),
        "{text}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// Slice 2 end-to-end (binary, fakes only): `admit run` creates its own scope through a fake
/// `systemd-run` script (which records its arguments, pretends the scope's cgroup exists,
/// points the fake `/proc/self/cgroup` at it, and execs the `enter` command for real) and a
/// fake `systemctl`. The real `enter` arms the reservation, runs the command, records the
/// peak and removes the reservation.
#[test]
fn cli_run_creates_own_scope_and_records_peak() {
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    static CLI_NEXT2: AtomicUsize = AtomicUsize::new(0);
    let n = CLI_NEXT2.fetch_add(1, AtomicOrdering::SeqCst);
    let root =
        std::env::temp_dir().join(format!("cida-admit-cli-slice2-{}-{n}", std::process::id()));
    testsupport::gone_with_the_test(&root);
    let _ = std::fs::remove_dir_all(&root);
    let proc = root.join("proc");
    let cgroup = root.join("cgroup");
    let state = root.join("state");
    std::fs::create_dir_all(proc.join("pressure")).expect("mkdir");
    std::fs::create_dir_all(proc.join("self")).expect("mkdir");
    std::fs::create_dir_all(proc.join("sys/kernel/random")).expect("mkdir");
    std::fs::create_dir_all(cgroup.join("worker1")).expect("mkdir");
    std::fs::create_dir_all(&state).expect("mkdir");
    std::fs::write(proc.join("sys/kernel/random/boot_id"), "boot-cli-test\n").expect("w");
    std::fs::write(
        proc.join("meminfo"),
        "MemTotal: 65536000 kB\nMemAvailable: 56623104 kB\n",
    )
    .expect("w");
    std::fs::write(
        proc.join("pressure/memory"),
        "some avg10=0.00 avg60=0.08 avg300=0.00 total=1\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
    )
    .expect("w");
    std::fs::write(proc.join("vmstat"), "workingset_refault_file 100\n").expect("w");
    std::fs::write(proc.join("self/cgroup"), "0::/worker1\n").expect("w");
    std::fs::write(cgroup.join("worker1/memory.current"), "1288192\n").expect("w");
    std::fs::write(cgroup.join("worker1/memory.max"), "max\n").expect("w");

    let rec_log = root.join("systemd-run.log");
    let ctl_log = root.join("systemctl.log");
    let systemd_run = root.join("systemd-run-fake.sh");
    std::fs::write(
        &systemd_run,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$REC_LOG\"\nunit=\"\"\nfor a in \"$@\"; do case \"$a\" in --unit=*) unit=${a#--unit=};; esac; done\ncg=\"/user.slice/user-1000.slice/$unit\"\ndir=\"$FAKE_CG_ROOT$cg\"\nmkdir -p \"$dir\"\nprintf 'anon 1048576\\nshmem 0\\n' > \"$dir/memory.stat\"\nprintf '1048576\\n' > \"$dir/memory.current\"\nprintf '2097152\\n' > \"$dir/memory.peak\"\nprintf '2500\\n' > \"$dir/pids.max\"\nprintf '3\\n' > \"$dir/pids.current\"\nprintf 'max 0\\n' > \"$dir/pids.events\"\n: > \"$dir/memory.events\"\nprintf '0::%s\\n' \"$cg\" > \"$FAKE_PROC_ROOT/self/cgroup\"\nwhile [ $# -gt 0 ]; do case \"$1\" in -*=*) shift;; -*p) shift 2;; --unit=*) shift;; --description=*) shift;; -p) shift 2;; --*) shift;; *) break;; esac; done\nexec \"$@\"\n",
    )
    .expect("w");
    let systemctl = root.join("systemctl-fake.sh");
    std::fs::write(
        &systemctl,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$CTL_LOG\"\nfor a in \"$@\"; do if [ \"$a\" = \"kill\" ]; then exit 0; fi; done\nprop=\"\"; unit=\"\"; prev=\"\"\nfor a in \"$@\"; do if [ \"$prev\" = \"-p\" ]; then prop=\"$a\"; fi; case \"$a\" in cida-admit-*.scope) unit=\"$a\";; esac; prev=\"$a\"; done\nid=${unit#cida-admit-}; id=${id%.scope}\ncase \"$prop\" in\nInvocationID) echo inv-fake-1;;\nControlGroup) echo \"/user.slice/user-1000.slice/$unit\";;\nDescription) echo \"cida admit $id (builder)\";;\nActiveState) echo active;;\nesac\n",
    )
    .expect("w");
    for f in [&systemd_run, &systemctl] {
        test_exe::make_executable(f);
    }

    let bin = env!("CARGO_BIN_EXE_cida");
    let run_admit = |extra: &[&str], command: &[&str], systemd_run_path: &std::path::Path| {
        let mut cmd = std::process::Command::new(bin);
        cmd.args([
            "admit",
            "run",
            "--class",
            "builder",
            "--peak-mib",
            "2048",
            "--refault-window-ms",
            "0",
        ])
        .args(extra)
        .arg("--proc-root")
        .arg(&proc)
        .arg("--cgroup-root")
        .arg(&cgroup)
        .arg("--state-dir")
        .arg(&state)
        .arg("--systemd-run")
        .arg(systemd_run_path)
        .arg("--systemctl")
        .arg(&systemctl)
        .arg("--")
        .args(command)
        .env("REC_LOG", &rec_log)
        .env("CTL_LOG", &ctl_log)
        .env("FAKE_CG_ROOT", &cgroup)
        .env("FAKE_PROC_ROOT", &proc)
        .output()
        .expect("run cida admit run")
    };

    // Happy path: scope created, command runs (exit 7 propagates), peak recorded, reservation gone.
    let out = run_admit(&[], &["/bin/sh", "-c", "exit 7"], &systemd_run);
    assert_eq!(
        out.status.code(),
        Some(7),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let recorded = std::fs::read_to_string(&rec_log).expect("systemd-run recorded");
    assert!(recorded.contains("--scope"), "{recorded}");
    assert!(recorded.contains("--collect"), "{recorded}");
    assert!(
        !recorded.contains("--property=MemoryHigh="),
        "default mode must not set MemoryHigh: {recorded}"
    );
    assert!(recorded.contains("--property=TasksMax=2500"), "{recorded}");
    assert!(!recorded.contains("--pid"), "{recorded}");
    let unit_arg = recorded
        .split_whitespace()
        .find(|a| a.starts_with("--unit=cida-admit-"))
        .expect("unit arg");
    let unit = unit_arg.strip_prefix("--unit=").expect("unit");
    assert!(
        unit.starts_with("cida-admit-") && unit.ends_with(".scope"),
        "{unit}"
    );
    let id = unit
        .strip_prefix("cida-admit-")
        .unwrap()
        .strip_suffix(".scope")
        .unwrap();
    assert_eq!(id.len(), 32, "{id}");
    assert!(
        recorded.contains(&format!("cida admit enter --id {id}")),
        "{recorded}"
    );
    // no reservation is left behind
    let list = std::process::Command::new(bin)
        .args(["admit", "list", "--json"])
        .arg("--proc-root")
        .arg(&proc)
        .arg("--cgroup-root")
        .arg(&cgroup)
        .arg("--state-dir")
        .arg(&state)
        .output()
        .expect("list");
    assert_eq!(list.status.code(), Some(0));
    let doc: serde_json::Value = serde_json::from_slice(&list.stdout).expect("list json");
    assert_eq!(doc["reservations"], serde_json::json!([]), "{doc}");
    // the recorded peak (2097152 bytes = 2048 KiB) is in peaks.json
    let _ctl = std::fs::read_to_string(&ctl_log).unwrap_or_default();
    let peaks_text = std::fs::read_to_string(state.join("peaks.json")).expect("peaks.json");
    let peaks: serde_json::Value = serde_json::from_str(&peaks_text).expect("peaks json");
    assert_eq!(
        peaks["classes"]["builder"]["peaks_kib"],
        serde_json::json!([2048]),
        "{peaks_text}"
    );

    // Opt-in path: --stop-over-reservation passes --property=MemoryHigh=.
    std::fs::write(proc.join("self/cgroup"), "0::/worker1\n").expect("w");
    std::fs::remove_file(&rec_log).ok();
    let out = run_admit(
        &["--stop-over-reservation"],
        &["/bin/sh", "-c", "exit 0"],
        &systemd_run,
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let recorded_opt = std::fs::read_to_string(&rec_log).expect("systemd-run recorded opt-in");
    assert!(
        recorded_opt.contains("--property=MemoryHigh=3221225472"),
        "{recorded_opt}"
    );

    // Refused start: no space for one peak (memory) -> exit 3, nothing started.
    std::fs::write(proc.join("self/cgroup"), "0::/worker1\n").expect("w");
    std::fs::write(
        proc.join("pressure/memory"),
        "some avg10=9.00 avg60=9.00 avg300=0.00 total=1\n",
    )
    .expect("w");
    std::fs::write(proc.join("meminfo"), "MemAvailable: 1024 kB\n").expect("w");
    std::fs::remove_file(&rec_log).ok();
    let out = run_admit(&[], &["/bin/true"], &systemd_run);
    assert_eq!(
        out.status.code(),
        Some(3),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !rec_log.exists(),
        "a refused start must not call systemd-run"
    );

    std::fs::write(
        proc.join("meminfo"),
        "MemTotal: 65536000 kB\nMemAvailable: 56623104 kB\n",
    )
    .expect("w");

    // Missing systemd-run: fail closed, exit 1, no reservation left.
    std::fs::write(
        proc.join("pressure/memory"),
        "some avg10=0.00 avg60=0.08 avg300=0.00 total=1\n",
    )
    .expect("w");
    let missing = root.join("no-such-systemd-run");
    let out = run_admit(&[], &["/bin/true"], &missing);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let res_text = std::fs::read_to_string(state.join("reservations.json")).unwrap_or_default();
    let res: serde_json::Value = serde_json::from_str(&res_text).unwrap_or(serde_json::json!({}));
    assert_eq!(res["reservations"], serde_json::json!([]), "{res_text}");

    // stdout belongs to the wrapped command: the decision text goes to stderr only.
    let out = run_admit(
        &[],
        &["/bin/sh", "-c", "echo from-the-worker"],
        &systemd_run,
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "from-the-worker\n",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("scope: cida-admit-"));

    // X5(c): a systemd-run that exits 1 without running enter never armed the
    // reservation (still pending) -> exit 5, no reservation left.
    let fail_run = root.join("systemd-run-exit1.sh");
    std::fs::write(&fail_run, "#!/bin/sh\nexit 1\n").expect("w");
    test_exe::make_executable(&fail_run);
    let out = run_admit(&[], &["/bin/true"], &fail_run);
    assert_eq!(
        out.status.code(),
        Some(5),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("the scope could not be started (systemd-run exited 1)"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let list = std::process::Command::new(bin)
        .args(["admit", "list", "--json"])
        .arg("--proc-root")
        .arg(&proc)
        .arg("--cgroup-root")
        .arg(&cgroup)
        .arg("--state-dir")
        .arg(&state)
        .output()
        .expect("list");
    let doc: serde_json::Value = serde_json::from_slice(&list.stdout).expect("list json");
    assert_eq!(doc["reservations"], serde_json::json!([]), "{doc}");

    // The normal fake execs enter, whose command exits 7 -> 7 through the real path.
    let out = run_admit(&[], &["/bin/sh", "-c", "exit 7"], &systemd_run);
    assert_eq!(
        out.status.code(),
        Some(7),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Slice 01 CLI: `--config` data thresholds, per-(kind, repo) peaks learned by
/// `admit record --repo`, and blocking `admit --wait` unblocking when a
/// reservation clears (real inotify on the state dir).
#[test]
fn cli_config_repo_peaks_and_blocking_wait() {
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    static CLI_NEXT3: AtomicUsize = AtomicUsize::new(0);
    let n = CLI_NEXT3.fetch_add(1, AtomicOrdering::SeqCst);
    let root = std::env::temp_dir().join(format!("cida-admit-cli-s01-{}-{n}", std::process::id()));
    testsupport::gone_with_the_test(&root);
    let _ = std::fs::remove_dir_all(&root);
    let proc = root.join("proc");
    let cgroup = root.join("cgroup");
    let state = root.join("state");
    std::fs::create_dir_all(proc.join("pressure")).expect("mkdir");
    std::fs::create_dir_all(proc.join("self")).expect("mkdir");
    std::fs::create_dir_all(proc.join("sys/kernel/random")).expect("mkdir");
    std::fs::create_dir_all(cgroup.join("worker1")).expect("mkdir");
    std::fs::create_dir_all(&state).expect("mkdir");
    std::fs::write(proc.join("sys/kernel/random/boot_id"), "boot-s01-test\n").expect("w");
    std::fs::write(
        proc.join("meminfo"),
        "MemTotal: 65536000 kB\nMemAvailable: 56623104 kB\n",
    )
    .expect("w");
    std::fs::write(
        proc.join("pressure/memory"),
        "some avg10=0.00 avg60=0.08 avg300=0.00 total=1\n",
    )
    .expect("w");
    std::fs::write(proc.join("vmstat"), "workingset_refault_file 100\n").expect("w");
    std::fs::write(proc.join("self/cgroup"), "0::/worker1\n").expect("w");
    std::fs::write(cgroup.join("worker1/memory.current"), "1288192\n").expect("w");
    std::fs::write(cgroup.join("worker1/memory.max"), "max\n").expect("w");

    let bin = env!("CARGO_BIN_EXE_cida");
    let base = |cmd: &mut std::process::Command| {
        cmd.arg("--proc-root")
            .arg(&proc)
            .arg("--cgroup-root")
            .arg(&cgroup)
            .arg("--state-dir")
            .arg(&state);
    };

    // --config supplies a reserve and a class default; unknown keys fail closed.
    let cfg = root.join("admit.json");
    std::fs::write(&cfg, "{\"reserve_mib\": 2048, \"class_defaults_mib\": {\"compile\": 1024}, \"wait_retry_ms\": 50}\n").expect("w");
    let mut cmd = std::process::Command::new(bin);
    cmd.args([
        "admit",
        "--class",
        "compile",
        "--want",
        "1",
        "--refault-window-ms",
        "0",
        "--json",
        "--config",
    ])
    .arg(&cfg);
    base(&mut cmd);
    let out = cmd.output().expect("run");
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(doc["verdict"], serde_json::json!("allow"), "{doc}");
    assert_eq!(doc["peak_source"], serde_json::json!("default"));
    assert_eq!(doc["peak_kib"], serde_json::json!(1024 * 1024));
    assert_eq!(doc["settings"]["reserve_mib"], serde_json::json!(2048));
    assert_eq!(
        doc["settings"]["class_defaults_mib"]["compile"],
        serde_json::json!(1024)
    );

    // A config with an unknown key is a usage error naming the key.
    let bad_cfg = root.join("bad.json");
    std::fs::write(&bad_cfg, "{\"reserve_mib_typo\": 1}\n").expect("w");
    let mut cmd = std::process::Command::new(bin);
    cmd.args(["admit", "--class", "compile", "--config"])
        .arg(&bad_cfg);
    base(&mut cmd);
    let out = cmd.output().expect("run");
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("unknown config key"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // record --repo learns a per-(kind, repo) peak; admit --repo uses it.
    let mut cmd = std::process::Command::new(bin);
    cmd.args([
        "admit",
        "record",
        "--class",
        "compile",
        "--peak-mib",
        "2048",
        "--repo",
        "example/repo",
    ]);
    base(&mut cmd);
    let out = cmd.output().expect("record");
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let peaks_text = std::fs::read_to_string(state.join("peaks.json")).expect("peaks");
    assert!(peaks_text.contains("repo_classes"), "{peaks_text}");
    assert!(peaks_text.contains("example/repo"), "{peaks_text}");

    let mut cmd = std::process::Command::new(bin);
    cmd.args([
        "admit",
        "--class",
        "compile",
        "--repo",
        "example/repo",
        "--work-id",
        "work-9",
        "--want",
        "1",
        "--refault-window-ms",
        "0",
        "--json",
    ]);
    base(&mut cmd);
    let out = cmd.output().expect("run");
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(doc["peak_source"], serde_json::json!("measured"));
    assert_eq!(doc["peak_kib"], serde_json::json!(2048 * 1024 * 120 / 100));
    assert_eq!(doc["repo"], serde_json::json!("example/repo"));
    assert_eq!(doc["work_id"], serde_json::json!("work-9"));

    // --wait: hold the budget with a pending 8 GiB reservation over a 4 GiB frame,
    // then clear it from another thread; inotify on the state dir wakes the waiter.
    let boot = std::fs::read_to_string(proc.join("sys/kernel/random/boot_id"))
        .expect("boot")
        .trim()
        .to_string();
    let hold_id = {
        let hold_path = state.join("reservations.json");
        let doc = serde_json::json!({
            "version": 2, "boot_id": boot, "last_admitted_at": serde_json::Value::Null,
            "reservations": [{
                "id": "hold-s01", "class": "compile", "peak_kib": 8 * 1024 * 1024,
                "stop_kib": 0, "owner_uid": 1000, "boot_id": boot,
                "unit": "cida-admit-hold-s01.scope", "granted_at": 0,
                "state": "pending", "invocation_id": serde_json::Value::Null,
                "cgroup": serde_json::Value::Null, "cgroup_inode": serde_json::Value::Null,
                "armed_at": serde_json::Value::Null, "repo": serde_json::Value::Null,
                "work_id": serde_json::Value::Null, "tasks_max": 0
            }]
        });
        std::fs::write(&hold_path, format!("{doc}\n")).expect("hold");
        "hold-s01".to_string()
    };
    std::fs::write(proc.join("meminfo"), "MemAvailable: 2097152 kB\n").expect("w"); // 2 GiB
    let bin2 = bin.to_string();
    let proc2 = proc.clone();
    let state2 = state.clone();
    let cgroup2 = cgroup.clone();
    // Taken before the clearer starts, so that the lower bound below does not depend on how soon
    // this thread runs again.
    let started = std::time::Instant::now();
    let handle = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(400));
        let _ = hold_id;
        // Clear reservations the same way `release` does: empty the file.
        let boot_now =
            std::fs::read_to_string(proc2.join("sys/kernel/random/boot_id")).unwrap_or_default();
        let boot_now = boot_now.trim();
        let doc = serde_json::json!({
            "version": 2, "boot_id": boot_now, "last_admitted_at": serde_json::Value::Null,
            "reservations": []
        });
        let _ = std::fs::write(state2.join("reservations.json"), format!("{doc}\n"));
        let _ = (bin2, cgroup2);
    });
    let mut cmd = std::process::Command::new(bin);
    cmd.args([
        "admit",
        "--class",
        "compile",
        "--peak-mib",
        "512",
        "--want",
        "1",
        "--reserve-mib",
        "0",
        "--refault-window-ms",
        "0",
        "--json",
        "--wait",
        "--wait-timeout-s",
        "10",
    ]);
    base(&mut cmd);
    let out = cmd.output().expect("wait run");
    handle.join().expect("clearer");
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(doc["verdict"], serde_json::json!("allow"), "{doc}");
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(300),
        "the wait blocked until the reservation cleared ({:?})",
        started.elapsed()
    );

    // --wait --wait-timeout-s 1 with the budget still held: clean refusal, exit 1.
    std::fs::write(proc.join("meminfo"), "MemAvailable: 1024 kB\n").expect("w");
    let mut cmd = std::process::Command::new(bin);
    cmd.args([
        "admit",
        "--class",
        "compile",
        "--peak-mib",
        "512",
        "--want",
        "1",
        "--reserve-mib",
        "0",
        "--refault-window-ms",
        "0",
        "--json",
        "--wait",
        "--wait-timeout-s",
        "1",
        "--wait-retry-ms",
        "50",
    ]);
    base(&mut cmd);
    let out = cmd.output().expect("timeout run");
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(doc["verdict"], serde_json::json!("refuse"));

    let _ = std::fs::remove_dir_all(&root);
}

/// Slice 02: `TasksMax` is passed by default / `--tasks-max`, omitted at 0;
/// `repo`/`work_id`/`tasks_max` persist while running (via `admit list --json`, run
/// from inside the worker so the reservation is still armed) and the finished
/// `memory.peak` lands under both class and repo in `peaks.json`.
#[test]
fn cli_run_tasksmax_repo_and_list_metrics() {
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    static CLI_NEXT4: AtomicUsize = AtomicUsize::new(0);
    let n = CLI_NEXT4.fetch_add(1, AtomicOrdering::SeqCst);
    let root = std::env::temp_dir().join(format!("cida-admit-cli-s02-{}-{n}", std::process::id()));
    testsupport::gone_with_the_test(&root);
    let _ = std::fs::remove_dir_all(&root);
    let proc = root.join("proc");
    let cgroup = root.join("cgroup");
    let state = root.join("state");
    std::fs::create_dir_all(proc.join("pressure")).expect("mkdir");
    std::fs::create_dir_all(proc.join("self")).expect("mkdir");
    std::fs::create_dir_all(proc.join("sys/kernel/random")).expect("mkdir");
    std::fs::create_dir_all(cgroup.join("worker1")).expect("mkdir");
    std::fs::create_dir_all(&state).expect("mkdir");
    std::fs::write(proc.join("sys/kernel/random/boot_id"), "boot-s02-test\n").expect("w");
    std::fs::write(
        proc.join("meminfo"),
        "MemTotal: 65536000 kB\nMemAvailable: 56623104 kB\n",
    )
    .expect("w");
    std::fs::write(
        proc.join("pressure/memory"),
        "some avg10=0.00 avg60=0.08 avg300=0.00 total=1\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
    )
    .expect("w");
    std::fs::write(proc.join("vmstat"), "workingset_refault_file 100\n").expect("w");
    std::fs::write(proc.join("self/cgroup"), "0::/worker1\n").expect("w");
    std::fs::write(cgroup.join("worker1/memory.current"), "1288192\n").expect("w");
    std::fs::write(cgroup.join("worker1/memory.max"), "max\n").expect("w");

    let rec_log = root.join("systemd-run.log");
    let ctl_log = root.join("systemctl.log");
    let list_out = root.join("list.json");
    let systemd_run = root.join("systemd-run-fake.sh");
    std::fs::write(
        &systemd_run,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$REC_LOG\"\nunit=\"\"\ntasks=\"\"\nfor a in \"$@\"; do case \"$a\" in --unit=*) unit=${a#--unit=};; --property=TasksMax=*) tasks=${a#--property=TasksMax=};; esac; done\ncg=\"/user.slice/user-1000.slice/$unit\"\ndir=\"$FAKE_CG_ROOT$cg\"\nmkdir -p \"$dir\"\nprintf 'anon 1048576\\nshmem 0\\n' > \"$dir/memory.stat\"\nprintf '1048576\\n' > \"$dir/memory.current\"\nprintf '2097152\\n' > \"$dir/memory.peak\"\nif [ -n \"$tasks\" ]; then printf '%s\\n' \"$tasks\" > \"$dir/pids.max\"; else printf 'max\\n' > \"$dir/pids.max\"; fi\nprintf '3\\n' > \"$dir/pids.current\"\nprintf 'max 0\\n' > \"$dir/pids.events\"\n: > \"$dir/memory.events\"\nprintf '0::%s\\n' \"$cg\" > \"$FAKE_PROC_ROOT/self/cgroup\"\nwhile [ $# -gt 0 ]; do case \"$1\" in -*=*) shift;; -*p) shift 2;; --unit=*) shift;; --description=*) shift;; -p) shift 2;; --*) shift;; *) break;; esac; done\nexec \"$@\"\n",
    )
    .expect("w");
    let systemctl = root.join("systemctl-fake.sh");
    std::fs::write(
        &systemctl,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$CTL_LOG\"\nfor a in \"$@\"; do if [ \"$a\" = \"kill\" ]; then exit 0; fi; done\nprop=\"\"; unit=\"\"; prev=\"\"\nfor a in \"$@\"; do if [ \"$prev\" = \"-p\" ]; then prop=\"$a\"; fi; case \"$a\" in cida-admit-*.scope) unit=\"$a\";; esac; prev=\"$a\"; done\nid=${unit#cida-admit-}; id=${id%.scope}\ncase \"$prop\" in\nInvocationID) echo inv-fake-1;;\nControlGroup) echo \"/user.slice/user-1000.slice/$unit\";;\nDescription) echo \"cida admit $id (compile)\";;\nActiveState) echo active;;\nesac\n",
    )
    .expect("w");
    for f in [&systemd_run, &systemctl] {
        test_exe::make_executable(f);
    }

    let bin = env!("CARGO_BIN_EXE_cida");
    let bin_s = bin.to_string();
    let proc_s = proc.to_string_lossy().into_owned();
    let cgroup_s = cgroup.to_string_lossy().into_owned();
    let state_s = state.to_string_lossy().into_owned();
    let worker = format!(
        "{bin_s} admit list --json --proc-root {proc_s} --cgroup-root {cgroup_s} --state-dir {state_s} > {}",
        list_out.display()
    );
    let run_admit = |extra: &[&str]| {
        std::process::Command::new(bin)
            .args([
                "admit",
                "run",
                "--class",
                "compile",
                "--peak-mib",
                "2048",
                "--refault-window-ms",
                "0",
            ])
            .args(extra)
            .arg("--proc-root")
            .arg(&proc)
            .arg("--cgroup-root")
            .arg(&cgroup)
            .arg("--state-dir")
            .arg(&state)
            .arg("--systemd-run")
            .arg(&systemd_run)
            .arg("--systemctl")
            .arg(&systemctl)
            .arg("--")
            .args(["/bin/sh", "-c", &worker])
            .env("REC_LOG", &rec_log)
            .env("CTL_LOG", &ctl_log)
            .env("FAKE_CG_ROOT", &cgroup)
            .env("FAKE_PROC_ROOT", &proc)
            .output()
            .expect("run cida admit run")
    };

    // --tasks-max 42 with repo/work-id: property passed, meta persists while running,
    // list --json surfaces pids/memory, peaks recorded under class AND repo.
    let _ = std::fs::remove_file(&rec_log);
    let _ = std::fs::remove_file(&list_out);
    let out = run_admit(&[
        "--repo",
        "example/repo",
        "--work-id",
        "step-7",
        "--tasks-max",
        "42",
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let recorded = std::fs::read_to_string(&rec_log).expect("systemd-run recorded");
    assert!(recorded.contains("--property=TasksMax=42"), "{recorded}");
    let list_text = std::fs::read_to_string(&list_out).expect("list output");
    let list_doc: serde_json::Value = serde_json::from_str(&list_text).expect("list json");
    let row = &list_doc["reservations"][0];
    assert_eq!(
        row["repo"],
        serde_json::json!("example/repo"),
        "{list_text}"
    );
    assert_eq!(row["work_id"], serde_json::json!("step-7"), "{list_text}");
    assert_eq!(row["tasks_max"], serde_json::json!(42), "{list_text}");
    assert_eq!(row["pids_current"], serde_json::json!(3), "{list_text}");
    assert_eq!(row["pids_max"], serde_json::json!(42), "{list_text}");
    assert_eq!(
        row["memory_current_kib"],
        serde_json::json!(1024),
        "{list_text}"
    );
    assert_eq!(
        row["memory_peak_kib"],
        serde_json::json!(2048),
        "{list_text}"
    );
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains("pids.max is not applied"),
        "applied pids.max must not warn: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let peaks_text = std::fs::read_to_string(state.join("peaks.json")).expect("peaks");
    let peaks: serde_json::Value = serde_json::from_str(&peaks_text).expect("peaks json");
    assert_eq!(
        peaks["classes"]["compile"]["peaks_kib"],
        serde_json::json!([2048]),
        "{peaks_text}"
    );
    assert_eq!(
        peaks["repo_classes"]["example/repo"]["compile"]["peaks_kib"],
        serde_json::json!([2048]),
        "{peaks_text}"
    );

    // default tasks_max (2500)
    let _ = std::fs::remove_file(&rec_log);
    let out = run_admit(&[]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let recorded = std::fs::read_to_string(&rec_log).expect("systemd-run recorded");
    assert!(recorded.contains("--property=TasksMax=2500"), "{recorded}");

    // --tasks-max 0: omitted (no ceiling)
    let _ = std::fs::remove_file(&rec_log);
    let out = run_admit(&["--tasks-max", "0"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let recorded = std::fs::read_to_string(&rec_log).expect("systemd-run recorded");
    assert!(!recorded.contains("TasksMax"), "{recorded}");

    // pids.max not delegated ("max") despite --tasks-max 42: enter warns on stderr
    // and keeps tasks_max on the reservation (seen mid-run via list --json).
    let systemd_run_max = root.join("systemd-run-fake-max.sh");
    std::fs::write(
        &systemd_run_max,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$REC_LOG\"\nunit=\"\"\nfor a in \"$@\"; do case \"$a\" in --unit=*) unit=${a#--unit=};; esac; done\ncg=\"/user.slice/user-1000.slice/$unit\"\ndir=\"$FAKE_CG_ROOT$cg\"\nmkdir -p \"$dir\"\nprintf 'anon 1048576\\nshmem 0\\n' > \"$dir/memory.stat\"\nprintf '1048576\\n' > \"$dir/memory.current\"\nprintf '2097152\\n' > \"$dir/memory.peak\"\nprintf 'max\\n' > \"$dir/pids.max\"\nprintf '3\\n' > \"$dir/pids.current\"\nprintf 'max 0\\n' > \"$dir/pids.events\"\n: > \"$dir/memory.events\"\nprintf '0::%s\\n' \"$cg\" > \"$FAKE_PROC_ROOT/self/cgroup\"\nwhile [ $# -gt 0 ]; do case \"$1\" in -*=*) shift;; -*p) shift 2;; --unit=*) shift;; --description=*) shift;; -p) shift 2;; --*) shift;; *) break;; esac; done\nexec \"$@\"\n",
    )
    .expect("w");
    test_exe::make_executable(&systemd_run_max);
    let _ = std::fs::remove_file(&list_out);
    let out = std::process::Command::new(bin)
        .args([
            "admit",
            "run",
            "--class",
            "compile",
            "--peak-mib",
            "2048",
            "--refault-window-ms",
            "0",
            "--repo",
            "example/repo",
            "--tasks-max",
            "42",
        ])
        .arg("--proc-root")
        .arg(&proc)
        .arg("--cgroup-root")
        .arg(&cgroup)
        .arg("--state-dir")
        .arg(&state)
        .arg("--systemd-run")
        .arg(&systemd_run_max)
        .arg("--systemctl")
        .arg(&systemctl)
        .arg("--")
        .args(["/bin/sh", "-c", &worker])
        .env("REC_LOG", &rec_log)
        .env("CTL_LOG", &ctl_log)
        .env("FAKE_CG_ROOT", &cgroup)
        .env("FAKE_PROC_ROOT", &proc)
        .output()
        .expect("run cida admit run");
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("pids.max is not applied"),
        "enter must warn when pids.max is max: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let list_text = std::fs::read_to_string(&list_out).expect("list output");
    let list_doc: serde_json::Value = serde_json::from_str(&list_text).expect("list json");
    assert_eq!(
        list_doc["reservations"][0]["tasks_max"],
        serde_json::json!(42),
        "tasks_max kept despite warning: {list_text}"
    );
    assert_eq!(
        list_doc["reservations"][0]["pids_max"],
        serde_json::Value::Null,
        "{list_text}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// `admit enter --config <p>` must be accepted: `enter_main` pre-scans the head
/// args for `--config` (so `load_with_env` sees it) and the flag loop needs its
/// own arm, or every direct `enter --config` fails as an unknown argument.
/// Reachable failure here: no pending reservation for the id, so `enter`
/// refuses with exit 4 (never the exit-2 usage error) and the command never runs.
#[test]
fn cli_enter_accepts_config_flag() {
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    static CLI_NEXT_ENTER: AtomicUsize = AtomicUsize::new(0);
    let n = CLI_NEXT_ENTER.fetch_add(1, AtomicOrdering::SeqCst);
    let root = std::env::temp_dir().join(format!(
        "cida-admit-enter-config-{}-{n}",
        std::process::id()
    ));
    testsupport::gone_with_the_test(&root);
    let _ = std::fs::remove_dir_all(&root);
    let state = root.join("state");
    std::fs::create_dir_all(&state).expect("mkdir");
    let cfg = root.join("admit.json");
    std::fs::write(&cfg, "{}\n").expect("w");
    let bin = env!("CARGO_BIN_EXE_cida");
    let out = std::process::Command::new(bin)
        .args(["admit", "enter", "--id", &"e".repeat(32), "--state-dir"])
        .arg(&state)
        .arg("--config")
        .arg(&cfg)
        .args(["--", "/bin/sh", "-c", "exit 0"])
        .env_remove("CIDA_ADMIT_CONFIG")
        .output()
        .expect("run cida admit enter");
    assert_eq!(
        out.status.code(),
        Some(4),
        "enter --config must be parsed (exit 4 refuse), not a usage error: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("unknown argument"),
        "stderr must not call --config unknown: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// Slice 03: `cida guard` requeue-once marks end to end (binary, fakes only).
/// A stopped `--work-id` is refused blindly by `admit` and `admit run` (even
/// with `--wait`); `--from-requeue` consumes the single retry, whose clean exit
/// clears the mark; a second stop blocks the work until `guard clear`.
/// `guard requeued --json` lists the marks; `guard --once --no-psi` runs a
/// single evaluation pass without touching PSI.
#[test]
fn cli_guard_requeue_marks_end_to_end() {
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    static CLI_NEXT5: AtomicUsize = AtomicUsize::new(0);
    let n = CLI_NEXT5.fetch_add(1, AtomicOrdering::SeqCst);
    let root = std::env::temp_dir().join(format!("cida-admit-cli-s03-{}-{n}", std::process::id()));
    testsupport::gone_with_the_test(&root);
    let _ = std::fs::remove_dir_all(&root);
    let proc = root.join("proc");
    let cgroup = root.join("cgroup");
    let state = root.join("state");
    std::fs::create_dir_all(proc.join("pressure")).expect("mkdir");
    std::fs::create_dir_all(proc.join("self")).expect("mkdir");
    std::fs::create_dir_all(proc.join("sys/kernel/random")).expect("mkdir");
    std::fs::create_dir_all(cgroup.join("worker1")).expect("mkdir");
    std::fs::create_dir_all(&state).expect("mkdir");
    std::fs::write(proc.join("sys/kernel/random/boot_id"), "boot-s03-test\n").expect("w");
    std::fs::write(
        proc.join("meminfo"),
        "MemTotal: 65536000 kB\nMemAvailable: 56623104 kB\n",
    )
    .expect("w");
    std::fs::write(
        proc.join("pressure/memory"),
        "some avg10=0.00 avg60=0.08 avg300=0.00 total=1\n",
    )
    .expect("w");
    std::fs::write(proc.join("vmstat"), "workingset_refault_file 100\n").expect("w");
    std::fs::write(proc.join("self/cgroup"), "0::/worker1\n").expect("w");
    std::fs::write(cgroup.join("worker1/memory.current"), "1288192\n").expect("w");
    std::fs::write(cgroup.join("worker1/memory.max"), "max\n").expect("w");

    // Fake systemd-run / systemctl, as in the slice-02 CLI test.
    let systemd_run = root.join("systemd-run-fake.sh");
    std::fs::write(
        &systemd_run,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$REC_LOG\"\nunit=\"\"\nfor a in \"$@\"; do case \"$a\" in --unit=*) unit=${a#--unit=};; esac; done\ncg=\"/user.slice/user-1000.slice/$unit\"\ndir=\"$FAKE_CG_ROOT$cg\"\nmkdir -p \"$dir\"\nprintf 'anon 1048576\\nshmem 0\\n' > \"$dir/memory.stat\"\nprintf '1048576\\n' > \"$dir/memory.current\"\nprintf '2097152\\n' > \"$dir/memory.peak\"\nprintf '2500\\n' > \"$dir/pids.max\"\nprintf '3\\n' > \"$dir/pids.current\"\nprintf 'max 0\\n' > \"$dir/pids.events\"\n: > \"$dir/memory.events\"\nprintf '0::%s\\n' \"$cg\" > \"$FAKE_PROC_ROOT/self/cgroup\"\nwhile [ $# -gt 0 ]; do case \"$1\" in -*=*) shift;; -*p) shift 2;; --unit=*) shift;; --description=*) shift;; -p) shift 2;; --*) shift;; *) break;; esac; done\nexec \"$@\"\n",
    )
    .expect("w");
    let systemctl = root.join("systemctl-fake.sh");
    std::fs::write(
        &systemctl,
        "#!/bin/sh\nfor a in \"$@\"; do if [ \"$a\" = \"kill\" ]; then exit 0; fi; done\nprop=\"\"; unit=\"\"; prev=\"\"\nfor a in \"$@\"; do if [ \"$prev\" = \"-p\" ]; then prop=\"$a\"; fi; case \"$a\" in cida-admit-*.scope) unit=\"$a\";; esac; prev=\"$a\"; done\nid=${unit#cida-admit-}; id=${id%.scope}\ncase \"$prop\" in\nInvocationID) echo inv-fake-1;;\nControlGroup) echo \"/user.slice/user-1000.slice/$unit\";;\nDescription) echo \"cida admit $id (builder)\";;\nActiveState) echo active;;\nesac\n",
    )
    .expect("w");
    for f in [&systemd_run, &systemctl] {
        test_exe::make_executable(f);
    }
    let rec_log = root.join("systemd-run.log");

    let bin = env!("CARGO_BIN_EXE_cida");
    let run_bin = |args: &[&str]| {
        let mut cmd = std::process::Command::new(bin);
        cmd.args(args)
            .arg("--proc-root")
            .arg(&proc)
            .arg("--cgroup-root")
            .arg(&cgroup)
            .arg("--state-dir")
            .arg(&state);
        cmd.output().expect("run cida")
    };
    let admit_run = |extra: &[&str], command: &[&str]| {
        let mut cmd = std::process::Command::new(bin);
        cmd.args([
            "admit",
            "run",
            "--class",
            "builder",
            "--peak-mib",
            "2048",
            "--refault-window-ms",
            "0",
        ])
        .args(extra)
        .arg("--proc-root")
        .arg(&proc)
        .arg("--cgroup-root")
        .arg(&cgroup)
        .arg("--state-dir")
        .arg(&state)
        .arg("--systemd-run")
        .arg(&systemd_run)
        .arg("--systemctl")
        .arg(&systemctl)
        .arg("--")
        .args(command)
        .env("REC_LOG", &rec_log)
        .env("FAKE_CG_ROOT", &cgroup)
        .env("FAKE_PROC_ROOT", &proc);
        cmd.output().expect("run cida admit run")
    };
    let seed_mark = |status: &str, stop_count: u64| {
        let doc = serde_json::json!({
            "version": 1,
            "entries": [{
                "work_id": "step-9", "class": "builder", "repo": serde_json::Value::Null,
                "status": status, "stop_count": stop_count,
                "last_why": "pids_ceiling", "last_detail": "pids.events max 1",
                "last_stopped_at": "2026-12-21T00:00:00Z", "last_memory_kib": 4096,
                "last_pids_current": 999
            }]
        });
        std::fs::write(state.join("requeue.json"), format!("{doc}\n")).expect("seed mark");
    };
    let mark_status = |work_id: &str| -> Option<String> {
        let text = std::fs::read_to_string(state.join("requeue.json")).ok()?;
        let doc: serde_json::Value = serde_json::from_str(&text).ok()?;
        doc["entries"]
            .as_array()?
            .iter()
            .find(|e| e["work_id"] == serde_json::json!(work_id))
            .map(|e| e["status"].as_str().unwrap_or_default().to_string())
    };

    // Stop #1 mark (requeued): blind admit and admit run refuse at once.
    seed_mark("requeued", 1);
    let _ = std::fs::remove_file(&rec_log);
    let out = run_bin(&[
        "admit",
        "--class",
        "builder",
        "--peak-mib",
        "2048",
        "--work-id",
        "step-9",
        "--refault-window-ms",
        "0",
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(doc["reasons"], serde_json::json!(["stop-marked"]), "{doc}");
    // --wait must not block on a stop-mark: still an immediate refusal.
    let started = std::time::Instant::now();
    let out = run_bin(&[
        "admit",
        "--class",
        "builder",
        "--peak-mib",
        "2048",
        "--work-id",
        "step-9",
        "--refault-window-ms",
        "50",
        "--reserve-mib",
        "0",
        "--wait",
        "--wait-timeout-s",
        "30",
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "stop-marked must refuse at once, never wait: {:?}",
        started.elapsed()
    );
    // admit run blind: exit 3, systemd-run never called.
    let out = admit_run(&["--work-id", "step-9"], &["/bin/true"]);
    assert_eq!(
        out.status.code(),
        Some(3),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("stop-marked")
            || String::from_utf8_lossy(&out.stderr).contains("stop-marked"),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !rec_log.exists(),
        "a stop-marked start must not call systemd-run"
    );

    // guard requeued lists the mark.
    let out = run_bin(&["guard", "requeued", "--json"]);
    assert_eq!(out.status.code(), Some(0));
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(doc["entries"][0]["work_id"], serde_json::json!("step-9"));
    assert_eq!(doc["entries"][0]["status"], serde_json::json!("requeued"));
    assert_eq!(doc["entries"][0]["stop_count"], serde_json::json!(1));

    // --from-requeue consumes the single retry; clean exit 0 clears the mark.
    let out = admit_run(
        &["--work-id", "step-9", "--from-requeue"],
        &["/bin/sh", "-c", "exit 0"],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(rec_log.exists(), "the retry must start its scope");
    assert_eq!(mark_status("step-9"), None, "clean exit clears the mark");
    // And the work-id is admitted blindly again.
    let out = run_bin(&[
        "admit",
        "--class",
        "builder",
        "--peak-mib",
        "2048",
        "--work-id",
        "step-9",
        "--refault-window-ms",
        "0",
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Consume without clean exit: status retrying (mid-run observable via list of marks).
    // Seed requeued again, run --from-requeue with exit 7: mark stays retrying.
    seed_mark("requeued", 1);
    let out = admit_run(
        &["--work-id", "step-9", "--from-requeue"],
        &["/bin/sh", "-c", "exit 7"],
    );
    assert_eq!(out.status.code(), Some(7));
    assert_eq!(mark_status("step-9").as_deref(), Some("retrying"));

    // Stop #2 blocks: refused even with --from-requeue, until guard clear.
    seed_mark("blocked", 2);
    let out = admit_run(&["--work-id", "step-9", "--from-requeue"], &["/bin/true"]);
    assert_eq!(
        out.status.code(),
        Some(3),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let out = run_bin(&["guard", "clear", "step-9"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(mark_status("step-9"), None);
    let out = run_bin(&["guard", "clear", "step-9"]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "clearing an absent mark exits 1"
    );
    let out = run_bin(&["guard", "clear"]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "clear without a work-id is usage"
    );
    let out = run_bin(&["guard", "requeued", "--json"]);
    assert_eq!(out.status.code(), Some(0));
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(doc["entries"], serde_json::json!([]));

    // guard --once --no-psi: one evaluation pass, exit 0, no PSI touched.
    let out = run_bin(&["guard", "--once", "--no-psi", "--dry-run"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // admit run --json on a stop-mark: exit 3 (not 1), refusal on stderr.
    seed_mark("requeued", 1);
    let out = admit_run(&["--work-id", "step-9", "--json"], &["/bin/true"]);
    assert_eq!(
        out.status.code(),
        Some(3),
        "admit run --json stop-marked must exit 3: stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("stop-marked"),
        "admit run stop-marked refusal must be on stderr: stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("stop-marked"),
        "admit run stop-marked refusal must not be on stdout"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Fix1: `admit run --wait --json` prints exactly one JSON verdict (the final
/// one), not one per retry; `admit run --json` admissions/refusals keep the
/// single-verdict-to-stderr shape.
#[test]
fn cli_admit_run_wait_json_single_verdict() {
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    static CLI_NEXT6: AtomicUsize = AtomicUsize::new(0);
    let n = CLI_NEXT6.fetch_add(1, AtomicOrdering::SeqCst);
    let root = std::env::temp_dir().join(format!("cida-admit-cli-fix1-{}-{n}", std::process::id()));
    testsupport::gone_with_the_test(&root);
    let _ = std::fs::remove_dir_all(&root);
    let proc = root.join("proc");
    let cgroup = root.join("cgroup");
    let state = root.join("state");
    std::fs::create_dir_all(proc.join("pressure")).expect("mkdir");
    std::fs::create_dir_all(proc.join("self")).expect("mkdir");
    std::fs::create_dir_all(proc.join("sys/kernel/random")).expect("mkdir");
    std::fs::create_dir_all(cgroup.join("worker1")).expect("mkdir");
    std::fs::create_dir_all(&state).expect("mkdir");
    std::fs::write(proc.join("sys/kernel/random/boot_id"), "boot-fix1-test\n").expect("w");
    std::fs::write(
        proc.join("meminfo"),
        "MemTotal: 65536000 kB\nMemAvailable: 1048576 kB\n",
    )
    .expect("w");
    std::fs::write(
        proc.join("pressure/memory"),
        "some avg10=0.00 avg60=0.08 avg300=0.00 total=1\n",
    )
    .expect("w");
    std::fs::write(proc.join("vmstat"), "workingset_refault_file 100\n").expect("w");
    std::fs::write(proc.join("self/cgroup"), "0::/worker1\n").expect("w");
    std::fs::write(cgroup.join("worker1/memory.current"), "1288192\n").expect("w");
    std::fs::write(cgroup.join("worker1/memory.max"), "max\n").expect("w");

    let systemd_run = root.join("systemd-run-fake.sh");
    std::fs::write(
        &systemd_run,
        "#!/bin/sh\nunit=\"\"\nfor a in \"$@\"; do case \"$a\" in --unit=*) unit=${a#--unit=};; esac; done\ncg=\"/user.slice/user-1000.slice/$unit\"\ndir=\"$FAKE_CG_ROOT$cg\"\nmkdir -p \"$dir\"\nprintf 'anon 1048576\\nshmem 0\\n' > \"$dir/memory.stat\"\nprintf '1048576\\n' > \"$dir/memory.current\"\nprintf '2097152\\n' > \"$dir/memory.peak\"\nprintf '2500\\n' > \"$dir/pids.max\"\nprintf '3\\n' > \"$dir/pids.current\"\nprintf 'max 0\\n' > \"$dir/pids.events\"\n: > \"$dir/memory.events\"\nprintf '0::%s\\n' \"$cg\" > \"$FAKE_PROC_ROOT/self/cgroup\"\nwhile [ $# -gt 0 ]; do case \"$1\" in -*=*) shift;; -*p) shift 2;; --unit=*) shift;; --description=*) shift;; -p) shift 2;; --*) shift;; *) break;; esac; done\nexec \"$@\"\n",
    )
    .expect("w");
    let systemctl = root.join("systemctl-fake.sh");
    std::fs::write(
        &systemctl,
        "#!/bin/sh\nfor a in \"$@\"; do if [ \"$a\" = \"kill\" ]; then exit 0; fi; done\nprop=\"\"; unit=\"\"; prev=\"\"\nfor a in \"$@\"; do if [ \"$prev\" = \"-p\" ]; then prop=\"$a\"; fi; case \"$a\" in cida-admit-*.scope) unit=\"$a\";; esac; prev=\"$a\"; done\nid=${unit#cida-admit-}; id=${id%.scope}\ncase \"$prop\" in\nInvocationID) echo inv-fake-1;;\nControlGroup) echo \"/user.slice/user-1000.slice/$unit\";;\nDescription) echo \"cida admit $id (builder)\";;\nActiveState) echo active;;\nesac\n",
    )
    .expect("w");
    for f in [&systemd_run, &systemctl] {
        test_exe::make_executable(f);
    }

    // Hold the budget with a pending reservation, cleared after 600 ms.
    let boot = "boot-fix1-test".to_string();
    let doc = serde_json::json!({
        "version": 2, "boot_id": boot, "last_admitted_at": serde_json::Value::Null,
        "reservations": [{
            "id": "hold-fix1", "class": "builder", "peak_kib": 8 * 1024 * 1024,
            "stop_kib": 0, "owner_uid": 1000, "boot_id": boot,
            "unit": "cida-admit-hold-fix1.scope", "granted_at": std::time::UNIX_EPOCH.elapsed().expect("clock").as_secs(),
            "state": "pending", "invocation_id": serde_json::Value::Null,
            "cgroup": serde_json::Value::Null, "cgroup_inode": serde_json::Value::Null,
            "armed_at": serde_json::Value::Null, "repo": serde_json::Value::Null,
            "work_id": serde_json::Value::Null, "tasks_max": 0
        }]
    });
    std::fs::write(state.join("reservations.json"), format!("{doc}\n")).expect("hold");

    // Released as any other holder releases it, under the lock: writing the file over could
    // wipe the reservation `admit run` had just made for itself.
    let state2 = state.clone();
    let proc2 = proc.clone();
    let handle = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(600));
        let status = std::process::Command::new(env!("CARGO_BIN_EXE_cida"))
            .args(["admit", "release", "--id", "hold-fix1", "--state-dir"])
            .arg(&state2)
            .arg("--proc-root")
            .arg(&proc2)
            .status()
            .expect("release");
        assert!(status.success(), "release: {status}");
    });

    let bin = env!("CARGO_BIN_EXE_cida");
    let mut cmd = std::process::Command::new(bin);
    cmd.args([
        "admit",
        "run",
        "--class",
        "builder",
        "--peak-mib",
        "512",
        "--reserve-mib",
        "0",
        "--refault-window-ms",
        "0",
        "--json",
        "--wait",
        "--wait-timeout-s",
        "10",
        "--wait-retry-ms",
        "100",
    ])
    .arg("--proc-root")
    .arg(&proc)
    .arg("--cgroup-root")
    .arg(&cgroup)
    .arg("--state-dir")
    .arg(&state)
    .arg("--systemd-run")
    .arg(&systemd_run)
    .arg("--systemctl")
    .arg(&systemctl)
    .arg("--")
    .args(["/bin/sh", "-c", "exit 0"])
    .env("FAKE_CG_ROOT", &cgroup)
    .env("FAKE_PROC_ROOT", &proc);
    let out = cmd.output().expect("admit run --wait --json");
    handle.join().expect("clearer");
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let json_lines: Vec<&str> = stderr
        .lines()
        .filter(|l| l.trim_start().starts_with('{'))
        .collect();
    assert_eq!(
        json_lines.len(),
        1,
        "exactly one JSON verdict expected, got {}: {stderr}",
        json_lines.len()
    );
    let doc: serde_json::Value = serde_json::from_str(json_lines[0]).expect("json verdict");
    assert_eq!(doc["verdict"], serde_json::json!("allow"), "{doc}");

    let _ = std::fs::remove_dir_all(&root);
}

/// Run `run` with a `<proc>/vmstat` that reads `first` once and `second` from then on, so that the
/// two samples of the probe see the two readings however late its process starts. The first reading
/// comes through a pipe; while the reader has it open, the second takes its place.
fn with_two_vmstat_readings<T>(
    proc: &std::path::Path,
    first: &'static str,
    second: &str,
    run: impl FnOnce() -> T,
) -> T {
    let vmstat = proc.join("vmstat");
    let next = proc.join("vmstat.next");
    std::fs::write(&next, second).expect("second reading");
    let _ = std::fs::remove_file(&vmstat);
    let made = std::process::Command::new("mkfifo")
        .arg(&vmstat)
        .status()
        .expect("mkfifo");
    assert!(made.success(), "mkfifo: {made}");
    let path = vmstat.clone();
    let writer = std::thread::spawn(move || {
        use std::io::Write as _;
        let mut pipe = std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("a reader of vmstat");
        std::fs::rename(&next, &path).expect("second reading in place");
        pipe.write_all(first.as_bytes()).expect("first reading");
    });
    let out = run();
    // If nothing ever read it, a reader of our own lets the writer finish instead of hanging.
    let unread = (!writer.is_finished()).then(|| {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&vmstat)
    });
    writer.join().expect("writer");
    drop(unread);
    out
}

/// Slice 02: active swap refuses with the `swapin` reason through the real
/// binary. The probe takes two vmstat readings `refault_window_ms` apart, and
/// `pswpin`/`workingset_refault_anon` advance between them:
/// swap-in at/above the gate together with anon refaults refuses as `swapin`,
/// while quiet swap admits however pressured the machine looks.
#[test]
fn cli_active_swap_refuses_swapin_reason() {
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    static CLI_NEXT_SWAPIN: AtomicUsize = AtomicUsize::new(0);
    let n = CLI_NEXT_SWAPIN.fetch_add(1, AtomicOrdering::SeqCst);
    let root =
        std::env::temp_dir().join(format!("cida-admit-cli-swapin-{}-{n}", std::process::id()));
    testsupport::gone_with_the_test(&root);
    let _ = std::fs::remove_dir_all(&root);
    let proc = root.join("proc");
    let cgroup = root.join("cgroup");
    let state = root.join("state");
    std::fs::create_dir_all(proc.join("pressure")).expect("mkdir");
    std::fs::create_dir_all(proc.join("self")).expect("mkdir");
    std::fs::create_dir_all(proc.join("sys/kernel/random")).expect("mkdir");
    std::fs::create_dir_all(cgroup.join("worker1")).expect("mkdir");
    std::fs::create_dir_all(&state).expect("mkdir");
    std::fs::write(proc.join("sys/kernel/random/boot_id"), "boot-swapin-test\n").expect("w");
    std::fs::write(proc.join("meminfo"), "MemAvailable: 56623104 kB\n").expect("w");
    std::fs::write(
        proc.join("pressure/memory"),
        "some avg10=9.00 avg60=9.00 avg300=0.00 total=1\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
    )
    .expect("w");
    std::fs::write(proc.join("self/cgroup"), "0::/worker1\n").expect("w");
    std::fs::write(cgroup.join("worker1/memory.current"), "1288192\n").expect("w");
    std::fs::write(cgroup.join("worker1/memory.max"), "max\n").expect("w");

    let bin = env!("CARGO_BIN_EXE_cida");
    let run = |extra: &[&str]| {
        std::process::Command::new(bin)
            .args([
                "admit",
                "--class",
                "builder",
                "--peak-mib",
                "3072",
                "--want",
                "1",
                "--refault-window-ms",
                "600",
                "--json",
            ])
            .args(extra)
            .arg("--proc-root")
            .arg(&proc)
            .arg("--cgroup-root")
            .arg(&cgroup)
            .arg("--state-dir")
            .arg(&state)
            .output()
            .expect("run cida")
    };

    // Quiet swap (counters barely move) under max `some` pressure: admitted.
    let out = with_two_vmstat_readings(
        &proc,
        "workingset_refault_file 100\nworkingset_refault_anon 100\npswpout 100\npswpin 100\n",
        "workingset_refault_file 200\nworkingset_refault_anon 110\npswpout 200\npswpin 110\n",
        || run(&[]),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "quiet swap must admit: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(doc["verdict"], serde_json::json!("allow"), "{doc}");

    // Active swap: pswpin advances 6000 pages over the 0.6 s window (10000/s,
    // above the 2560/s gate) with anon refaults advancing too: refuse `swapin`.
    let out = with_two_vmstat_readings(
        &proc,
        "workingset_refault_file 100\nworkingset_refault_anon 100\npswpout 100\npswpin 100\n",
        "workingset_refault_file 200\nworkingset_refault_anon 10600\npswpout 200\npswpin 6100\n",
        || run(&[]),
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "active swap must refuse: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(doc["verdict"], serde_json::json!("refuse"), "{doc}");
    assert_eq!(doc["reasons"], serde_json::json!(["swapin"]));
    assert_eq!(doc["granted"], serde_json::json!(0));
    assert!(
        doc["swapin_per_s"].as_f64().expect("swapin rate") >= 2560.0,
        "{doc}"
    );

    // No space refuses as `memory` (exit 1) even with quiet swap.
    std::fs::write(proc.join("meminfo"), "MemAvailable: 1024 kB\n").expect("w");
    let out = run(&["--refault-window-ms", "0"]);
    assert_eq!(out.status.code(), Some(1));
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(doc["verdict"], serde_json::json!("refuse"), "{doc}");
    assert_eq!(doc["reasons"], serde_json::json!(["memory"]));

    let _ = std::fs::remove_dir_all(&root);
}

// Slice 02: `cida guard` / `cida admit watch` run single-instance. A held
// `guard.lock` makes a second long-running guard exit 1 naming the lock
// before anything is armed or signalled; `--once` (with or without
// `--dry-run`) and the lock-free readers (`status`, `admit list`) stay usable
// while the lock is held. After the holder lets go, a fresh guard starts and
// recovers the seeded pause from `stops.jsonl` (slice 01 composition).
#[test]
fn cli_guard_single_instance_lock() {
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    static CLI_NEXT7: AtomicUsize = AtomicUsize::new(0);
    let n = CLI_NEXT7.fetch_add(1, AtomicOrdering::SeqCst);
    let root = std::env::temp_dir().join(format!(
        "cida-admit-cli-guardlock-{}-{n}",
        std::process::id()
    ));
    testsupport::gone_with_the_test(&root);
    let _ = std::fs::remove_dir_all(&root);
    let proc = root.join("proc");
    let cgroup = root.join("cgroup");
    let state = root.join("state");
    std::fs::create_dir_all(proc.join("pressure")).expect("mkdir");
    std::fs::create_dir_all(proc.join("self")).expect("mkdir");
    std::fs::create_dir_all(proc.join("sys/kernel/random")).expect("mkdir");
    std::fs::create_dir_all(proc.join("spl/kstat/zfs")).expect("mkdir");
    std::fs::create_dir_all(cgroup.join("worker1")).expect("mkdir");
    std::fs::create_dir_all(&state).expect("mkdir");
    std::fs::write(proc.join("sys/kernel/random/boot_id"), "boot-s02-test\n").expect("w");
    std::fs::write(
        proc.join("meminfo"),
        "MemTotal: 65536000 kB\nMemAvailable: 56623104 kB\n",
    )
    .expect("w");
    std::fs::write(
        proc.join("pressure/memory"),
        "some avg10=0.00 avg60=0.08 avg300=0.00 total=1\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
    )
    .expect("w");
    std::fs::write(proc.join("vmstat"), "pswpin 0\nworkingset_refault_anon 0\n").expect("w");
    std::fs::write(
        proc.join("spl/kstat/zfs/arcstats"),
        "24 1 0x01 148 40256 1741276184 152451429050837\nname type data\nhits 4 0\nsize 4 4294967296\nc_min 4 1073741824\nc_max 4 999999999999\n",
    )
    .expect("w");
    std::fs::write(proc.join("self/cgroup"), "0::/worker1\n").expect("w");
    std::fs::write(cgroup.join("worker1/memory.current"), "1288192\n").expect("w");
    std::fs::write(cgroup.join("worker1/memory.max"), "max\n").expect("w");

    // Fake systemctl for the resume leg: records every kill, answers `show`.
    let ctl_log = root.join("systemctl.log");
    let systemctl = root.join("systemctl-fake.sh");
    std::fs::write(
        &systemctl,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$CTL_LOG\"\nfor a in \"$@\"; do if [ \"$a\" = \"kill\" ]; then exit 0; fi; done\nprop=\"\"; unit=\"\"; prev=\"\"\nfor a in \"$@\"; do if [ \"$prev\" = \"-p\" ]; then prop=\"$a\"; fi; case \"$a\" in cida-admit-*.scope) unit=\"$a\";; esac; prev=\"$a\"; done\nid=${unit#cida-admit-}; id=${id%.scope}\ncase \"$prop\" in\nInvocationID) echo inv-fake-1;;\nControlGroup) echo \"/user.slice/user-1000.slice/$unit\";;\nDescription) echo \"cida admit $id (builder)\";;\nActiveState) echo active;;\nesac\n",
    )
    .expect("w");
    test_exe::make_executable(&systemctl);

    // One armed builder reservation whose cgroup exists with its inode recorded,
    // paused from before a restart (slice 01 fixture shape).
    let id = "a".repeat(32);
    let unit = format!("cida-admit-{id}.scope");
    let cg_rel = format!("user.slice/user-1000.slice/{unit}");
    let cg_dir = cgroup.join(&cg_rel);
    std::fs::create_dir_all(&cg_dir).expect("mkdir cg");
    std::fs::write(cg_dir.join("memory.stat"), "anon 1048576\nshmem 0\n").expect("w");
    std::fs::write(cg_dir.join("memory.current"), "1048576\n").expect("w");
    std::fs::write(cg_dir.join("memory.peak"), "1048576\n").expect("w");
    std::fs::write(cg_dir.join("memory.events"), "").expect("w");
    std::fs::write(cg_dir.join("pids.events"), "max 0\n").expect("w");
    std::fs::write(cg_dir.join("pids.current"), "3\n").expect("w");
    std::fs::write(cg_dir.join("pids.max"), "2500\n").expect("w");
    #[cfg(unix)]
    let inode = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(&cg_dir).expect("meta").ino()
    };
    #[cfg(not(unix))]
    let inode = 1u64;
    let owner_uid = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(proc.join("self"))
                .map(|m| m.uid())
                .unwrap_or(0)
        }
        #[cfg(not(unix))]
        {
            0u32
        }
    };
    let reservations = serde_json::json!({
        "version": 2,
        "boot_id": "boot-s02-test",
        "reservations": [{
            "id": id, "class": "builder", "peak_kib": 2097152, "stop_kib": 3145728,
            "owner_uid": owner_uid, "boot_id": "boot-s02-test", "unit": unit,
            "granted_at": 1000,
            "state": "armed", "invocation_id": "inv-fake-1",
            "cgroup": format!("/{cg_rel}"), "cgroup_inode": inode,
            "armed_at": 1000, "repo": serde_json::Value::Null,
            "work_id": "step-one", "tasks_max": 0
        }],
        "last_admitted_at": serde_json::Value::Null
    });
    std::fs::write(state.join("reservations.json"), format!("{reservations}\n"))
        .expect("seed reservations");
    let pause = serde_json::json!({
        "ts": "2026-12-21T00:00:00Z", "id": id, "unit": unit, "class": "builder",
        "repo": serde_json::Value::Null, "work_id": "step-one",
        "why": "paused_active_swap", "detail": "seeded for the single-instance test",
        "memory_kib": 777000, "memory_current_kib": serde_json::Value::Null,
        "memory_peak_kib": serde_json::Value::Null, "reserved_kib": 2097152,
        "pids_current": serde_json::Value::Null, "pids_max": 0,
        "requeued": false, "restart_blocked": false
    });
    std::fs::write(state.join("stops.jsonl"), format!("{pause}\n")).expect("seed pause");

    let bin = env!("CARGO_BIN_EXE_cida");
    // Run a cida invocation to completion, bounded: a long-running guard
    // under test must fail fast (exit 1) rather than block this test forever,
    // so a regression that lets it loop is killed and reported, never hung.
    fn run_bounded(bin: &str, cmd: &mut std::process::Command) -> std::process::Output {
        let mut child = cmd
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn cida");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            match child.try_wait().expect("try_wait") {
                Some(_) => {
                    return child.wait_with_output().expect("wait_with_output");
                }
                None => {
                    if std::time::Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        panic!(
                            "cida {bin} did not exit within 20 s (a second guard must fail fast, not loop)"
                        );
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
        }
    }
    let run = |args: &[&str]| {
        let mut cmd = std::process::Command::new(bin);
        cmd.args(args)
            .arg("--proc-root")
            .arg(&proc)
            .arg("--cgroup-root")
            .arg(&cgroup)
            .arg("--state-dir")
            .arg(&state)
            .arg("--systemctl")
            .arg(&systemctl)
            .env("CTL_LOG", &ctl_log);
        run_bounded(bin, &mut cmd)
    };
    let lock_path = state.join("guard.lock");
    let stops_before = std::fs::read_to_string(state.join("stops.jsonl")).expect("stops");

    // Hold the lifetime lock from this test process: a second long-running
    // guard (and `admit watch`) must fail fast with the named line, signalless.
    let holder = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .expect("open guard.lock");
    holder.lock().expect("hold guard.lock");
    let _ = std::fs::remove_file(&ctl_log);

    let out = run(&["guard", "--no-psi"]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "second long-running guard must exit 1: stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("another guard instance is already running")
            && stderr.contains(&lock_path.display().to_string()),
        "the refusal names the lock: {stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(state.join("stops.jsonl")).expect("stops"),
        stops_before,
        "a refused guard appends no event (nothing was armed)"
    );
    assert!(
        !ctl_log.exists()
            || !std::fs::read_to_string(&ctl_log)
                .expect("ctl log")
                .contains("kill"),
        "a refused guard signals nothing"
    );

    let out = run(&["admit", "watch"]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "second long-running admit watch must exit 1: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("another guard instance is already running")
            && stderr.contains(&lock_path.display().to_string()),
        "admit watch names the same lock: {stderr}"
    );

    // `--once` (with or without `--dry-run`) takes no lock and still runs its
    // one pass while the lock is held.
    let out = run(&["guard", "--once", "--no-psi", "--dry-run"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "guard --once under a held lock still completes: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Lock-free readers stay usable under the held lock.
    let out = run(&["status", "--json"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "status under a held guard lock: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("status json");
    assert_eq!(doc["workers"][0]["id"], serde_json::json!(id));
    assert_eq!(doc["workers"][0]["paused"], serde_json::json!(true));
    let out = run(&["admit", "list", "--json"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "admit list under a held guard lock: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("list json");
    assert_eq!(doc["reservations"][0]["id"], serde_json::json!(id));

    // The live (non-dry) `--once` pass under the held lock also completes; it
    // resumes the recovered pause here, so it runs after the status check
    // above (which must still show the worker paused).
    let out = run(&["guard", "--once", "--no-psi"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "guard --once (live) under a held lock still completes: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // The live `--once` pass above (still under the held lock) recovered the
    // seeded pause and resumed it exactly once on the quiet pass (slice 01
    // behaviour, unaffected by the lock the pass never took).
    let ctl = std::fs::read_to_string(&ctl_log).unwrap_or_default();
    assert_eq!(
        ctl.matches("SIGCONT").count(),
        1,
        "exactly one resume SIGCONT: {ctl}"
    );
    assert!(ctl.contains(&unit), "the resume named the unit: {ctl}");
    let events = std::fs::read_to_string(state.join("stops.jsonl")).expect("stops");
    assert!(
        events.contains("resumed_swap_quiet"),
        "the recovered pause was resumed: {events}"
    );

    // Release the lock: a fresh long-running guard acquires it at
    // once and starts. A long-running guard loops forever, so prove it
    // started by observing that it is still running after a grace period
    // (a refusal would have exited 1 at once), then kill it. Released by name: closing is not
    // enough while a child that another test is starting holds a copy of the open file.
    holder.unlock().expect("release");
    drop(holder);
    let bin = env!("CARGO_BIN_EXE_cida");
    let mut cmd = std::process::Command::new(bin);
    cmd.args(["guard", "--no-psi", "--dry-run"])
        .arg("--proc-root")
        .arg(&proc)
        .arg("--cgroup-root")
        .arg(&cgroup)
        .arg("--state-dir")
        .arg(&state)
        .arg("--systemctl")
        .arg(&systemctl)
        .env("CTL_LOG", &ctl_log)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().expect("spawn long-running guard");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut exited = false;
    loop {
        match child.try_wait().expect("try_wait guard") {
            Some(_status) => {
                exited = true;
                break;
            }
            None => {
                if std::time::Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
    }
    if exited {
        let out = child.wait_with_output().expect("guard output");
        panic!(
            "a fresh long-running guard after lock release must start and loop, not exit {}: stdout: {} stderr: {}",
            out.status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "signal".to_string()),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    // Still running after the grace period: the lock was re-acquired.
    let _ = child.kill();
    let _ = child.wait();

    let out = run(&["guard", "--once", "--no-psi"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "guard --once after release also runs: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cli_guard_dry_run_lock_refuses_second_but_creates_no_state_dir() {
    // A long-running --dry-run guard takes the lifetime lock (two dry-run
    // guards are as useless as two real ones): with the lock held it must
    // exit 1 naming the lock. And on a missing state dir it must refuse
    // (setup_loop's dry-run rule) without creating the directory.
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    static CLI_NEXT8: AtomicUsize = AtomicUsize::new(0);
    let n = CLI_NEXT8.fetch_add(1, AtomicOrdering::SeqCst);
    let root = std::env::temp_dir().join(format!(
        "cida-admit-cli-guarddry-{}-{n}",
        std::process::id()
    ));
    testsupport::gone_with_the_test(&root);
    let _ = std::fs::remove_dir_all(&root);
    let proc = root.join("proc");
    let cgroup = root.join("cgroup");
    let state = root.join("state");
    std::fs::create_dir_all(proc.join("pressure")).expect("mkdir");
    std::fs::create_dir_all(proc.join("self")).expect("mkdir");
    std::fs::create_dir_all(proc.join("sys/kernel/random")).expect("mkdir");
    std::fs::create_dir_all(proc.join("spl/kstat/zfs")).expect("mkdir");
    std::fs::create_dir_all(cgroup.join("worker1")).expect("mkdir");
    std::fs::create_dir_all(&state).expect("mkdir");
    std::fs::write(proc.join("sys/kernel/random/boot_id"), "boot-dry-test\n").expect("w");
    std::fs::write(
        proc.join("meminfo"),
        "MemTotal: 65536000 kB\nMemAvailable: 56623104 kB\n",
    )
    .expect("w");
    std::fs::write(
        proc.join("pressure/memory"),
        "some avg10=0.00 avg60=0.08 avg300=0.00 total=1\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
    )
    .expect("w");
    std::fs::write(proc.join("vmstat"), "pswpin 0\nworkingset_refault_anon 0\n").expect("w");
    std::fs::write(
        proc.join("spl/kstat/zfs/arcstats"),
        "24 1 0x01 148 40256 1741276184 152451429050837\nname type data\nhits 4 0\nsize 4 4294967296\nc_min 4 1073741824\nc_max 4 999999999999\n",
    )
    .expect("w");
    std::fs::write(proc.join("self/cgroup"), "0::/worker1\n").expect("w");
    std::fs::write(cgroup.join("worker1/memory.current"), "1288192\n").expect("w");
    std::fs::write(cgroup.join("worker1/memory.max"), "max\n").expect("w");

    let bin = env!("CARGO_BIN_EXE_cida");
    let run = |args: &[&str], state_dir: &std::path::Path| {
        let mut cmd = std::process::Command::new(bin);
        cmd.args(args)
            .arg("--proc-root")
            .arg(&proc)
            .arg("--cgroup-root")
            .arg(&cgroup)
            .arg("--state-dir")
            .arg(state_dir);
        cmd.output().expect("run cida")
    };

    // Lock held: a long-running --dry-run guard must refuse with the lock line.
    let lock_path = state.join("guard.lock");
    let holder = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .expect("open guard.lock");
    holder.lock().expect("hold guard.lock");
    let out = run(&["guard", "--dry-run", "--no-psi"], &state);
    assert_eq!(
        out.status.code(),
        Some(1),
        "a second long-running --dry-run guard must exit 1: stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("another guard instance is already running")
            && stderr.contains(&lock_path.display().to_string()),
        "the dry-run refusal names the lock: {stderr}"
    );
    drop(holder);

    // Missing state dir under long-running --dry-run: refuse, create nothing.
    let missing = root.join("missing-state");
    assert!(!missing.exists());
    let out = run(&["guard", "--dry-run", "--no-psi"], &missing);
    assert_eq!(
        out.status.code(),
        Some(1),
        "dry-run over a missing state dir must refuse: stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("does not exist") && stderr.contains("dry-run creates nothing"),
        "the refusal is the missing-dir message, not a lock error: {stderr}"
    );
    assert!(
        !missing.exists(),
        "dry-run must not create the state directory"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cli_admit_watch_once_and_psi_flag_parity() {
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    static CLI_NEXT9: AtomicUsize = AtomicUsize::new(0);
    let n = CLI_NEXT9.fetch_add(1, AtomicOrdering::SeqCst);
    let root = std::env::temp_dir().join(format!(
        "cida-admit-cli-watchparity-{}-{n}",
        std::process::id()
    ));
    testsupport::gone_with_the_test(&root);
    let _ = std::fs::remove_dir_all(&root);
    let proc = root.join("proc");
    let cgroup = root.join("cgroup");
    let state = root.join("state");
    std::fs::create_dir_all(proc.join("pressure")).expect("mkdir");
    std::fs::create_dir_all(proc.join("self")).expect("mkdir");
    std::fs::create_dir_all(proc.join("sys/kernel/random")).expect("mkdir");
    std::fs::create_dir_all(cgroup.join("worker1")).expect("mkdir");
    std::fs::create_dir_all(&state).expect("mkdir");
    std::fs::write(proc.join("sys/kernel/random/boot_id"), "boot-watch-cli\n").expect("w");
    std::fs::write(
        proc.join("meminfo"),
        "MemTotal: 65536000 kB\nMemAvailable: 56623104 kB\n",
    )
    .expect("w");
    let pressure_contents =
        "some avg10=0.00 avg60=0.00 avg300=0.00 total=1\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n";
    std::fs::write(proc.join("pressure/memory"), pressure_contents).expect("w");
    std::fs::write(proc.join("vmstat"), "pswpin 0\nworkingset_refault_anon 0\n").expect("w");
    std::fs::write(proc.join("self/cgroup"), "0::/worker1\n").expect("w");

    let bin = env!("CARGO_BIN_EXE_cida");
    let run = |args: &[&str]| {
        std::process::Command::new(bin)
            .args(args)
            .arg("--proc-root")
            .arg(&proc)
            .arg("--cgroup-root")
            .arg(&cgroup)
            .arg("--state-dir")
            .arg(&state)
            .output()
            .expect("run cida")
    };

    // Gate mode rejects --no-psi and --psi with exit 2.
    for flag in ["--no-psi", "--psi"] {
        let out = run(&["admit", "--class", "builder", flag]);
        assert_eq!(
            out.status.code(),
            Some(2),
            "gate mode must reject {flag}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // `admit watch --once` never opens pressure/memory write-only and exits 0.
    let out = run(&["admit", "watch", "--once"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "admit watch --once must exit 0: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(proc.join("pressure/memory")).expect("read"),
        pressure_contents,
        "--once must leave pressure/memory untouched"
    );

    // `admit watch --once --psi` also exempts --once from PSI arming.
    let out = run(&["admit", "watch", "--once", "--psi"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "admit watch --once --psi must exit 0: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // `admit watch --no-psi --dry-run` on a missing state dir refuses (exit 1)
    // without touching pressure/memory, confirming flag parsing parity.
    let missing = root.join("missing");
    let out = std::process::Command::new(bin)
        .args(["admit", "watch", "--no-psi", "--dry-run"])
        .arg("--proc-root")
        .arg(&proc)
        .arg("--cgroup-root")
        .arg(&cgroup)
        .arg("--state-dir")
        .arg(&missing)
        .output()
        .expect("run cida");
    assert_eq!(
        out.status.code(),
        Some(1),
        "admit watch --no-psi --dry-run missing dir exits 1: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("does not exist"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let _ = std::fs::remove_dir_all(&root);
}
