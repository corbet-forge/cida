//! CLI test: the built binary against fake /proc and cgroup roots via the hidden --proc-root/--cgroup-root flags.

#[test]
fn cli_binary_against_fake_roots_allow_and_refuse() {
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    static CLI_NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = CLI_NEXT.fetch_add(1, AtomicOrdering::SeqCst);
    let root = std::env::temp_dir().join(format!("cida-admit-cli-{}-{n}", std::process::id()));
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
    assert_eq!(doc["slots"], serde_json::json!(13));

    // Same fake tree, but pressure at the gate: refuse, exit 1.
    std::fs::write(
        proc.join("pressure/memory"),
        "some avg10=0.00 avg60=1.00 avg300=0.00 total=1\n",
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
    assert_eq!(doc["verdict"], serde_json::json!("refuse"));
    assert_eq!(doc["reasons"], serde_json::json!(["pressure"]));
    assert_eq!(doc["granted"], serde_json::json!(0));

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
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for f in [&systemd_run, &systemctl] {
            std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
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
        recorded.contains("--property=MemoryHigh=3221225472"),
        "{recorded}"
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

    // Refused start: pressure at the gate -> exit 3, systemd-run never called, nothing started.
    std::fs::write(proc.join("self/cgroup"), "0::/worker1\n").expect("w");
    std::fs::write(
        proc.join("pressure/memory"),
        "some avg10=0.00 avg60=1.00 avg300=0.00 total=1\n",
    )
    .expect("w");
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
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fail_run, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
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
    let started = std::time::Instant::now();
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
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for f in [&systemd_run, &systemctl] {
            std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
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
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&systemd_run_max, std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
    }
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
