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
        "24 1 0x01 148 40256 1741276184 152451429050837\nname                            type data\nhits                            4    24580676692\nsize                            4    4294967296\nc_min                           4    1073741824\nc_max                           4    1023999999999\n",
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
