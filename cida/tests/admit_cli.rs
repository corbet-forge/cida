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
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$REC_LOG\"\nunit=\"\"\nfor a in \"$@\"; do case \"$a\" in --unit=*) unit=${a#--unit=};; esac; done\ncg=\"/user.slice/user-1000.slice/$unit\"\ndir=\"$FAKE_CG_ROOT$cg\"\nmkdir -p \"$dir\"\nprintf 'anon 1048576\\nshmem 0\\n' > \"$dir/memory.stat\"\nprintf '1048576\\n' > \"$dir/memory.current\"\nprintf '2097152\\n' > \"$dir/memory.peak\"\n: > \"$dir/memory.events\"\nprintf '0::%s\\n' \"$cg\" > \"$FAKE_PROC_ROOT/self/cgroup\"\nwhile [ $# -gt 0 ]; do case \"$1\" in -*=*) shift;; -*p) shift 2;; --unit=*) shift;; --description=*) shift;; -p) shift 2;; --*) shift;; *) break;; esac; done\nexec \"$@\"\n",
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
