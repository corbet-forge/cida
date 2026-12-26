//! CLI test: `cida nix` admission shim against fake /proc and cgroup roots via the hidden
//! --proc-root/--cgroup-root flags, with a fixture `nix` script standing in for the real one.

//! CLI test: `cida nix` (and the same binary under the name `nix`) against fake /proc and
//! cgroup roots via the hidden --proc-root/--cgroup-root flags, with a fixture `nix` script
//! standing in for the real binary at the end of PATH.

#[path = "../../testsupport/folders.rs"]
mod testsupport;

#[path = "../src/test_exe.rs"]
mod test_exe;

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

static NIX_NEXT: AtomicUsize = AtomicUsize::new(0);

struct World {
    root: PathBuf,
    proc: PathBuf,
    cgroup: PathBuf,
    state: PathBuf,
    real_dir: PathBuf,
    fixture: PathBuf,
    log: PathBuf,
}

impl World {
    fn new(tag: &str, mem_available_kib: u64) -> World {
        let n = NIX_NEXT.fetch_add(1, AtomicOrdering::SeqCst);
        let root =
            std::env::temp_dir().join(format!("cida-nix-cli-{tag}-{}-{n}", std::process::id()));
        testsupport::gone_with_the_test(&root);
        let _ = std::fs::remove_dir_all(&root);
        let proc = root.join("proc");
        let cgroup = root.join("cgroup");
        let state = root.join("state");
        let real_dir = root.join("realbin");
        for d in [
            proc.join("pressure"),
            proc.join("self"),
            cgroup.join("worker1"),
            state.clone(),
            real_dir.clone(),
        ] {
            std::fs::create_dir_all(&d).expect("mkdir");
        }
        std::fs::write(
            proc.join("meminfo"),
            format!("MemTotal: 65536000 kB\nMemAvailable: {mem_available_kib} kB\n"),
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
        std::fs::write(cgroup.join("worker1/memory.high"), "max\n").expect("w");
        let log = root.join("fixture.log");
        let fixture = real_dir.join("nix");
        std::fs::write(
            &fixture,
            "#!/bin/sh\n\
             printf 'argc=%s\\n' \"$#\" >> \"$FIXTURE_LOG\"\n\
             i=1\n\
             for a in \"$@\"; do printf 'arg%s=%s\\n' \"$i\" \"$a\" >> \"$FIXTURE_LOG\"; i=$((i+1)); done\n\
             printf 'booked=%s\\n' \"${CID_NIX_BOOKED-unset}\" >> \"$FIXTURE_LOG\"\n\
             printf 'tag=%s\\n' \"${FIXTURE_TAG-unset}\" >> \"$FIXTURE_LOG\"\n\
             echo fixture-ran\n\
             exit \"${FIXTURE_EXIT:-0}\"\n",
        )
        .expect("w fixture");
        test_exe::make_executable(&fixture);
        World {
            root,
            proc,
            cgroup,
            state,
            real_dir,
            fixture,
            log,
        }
    }

    /// `program` with a memory gate of this world's own: never the machine's shared directory or state.
    fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
        let shared = self.root.join("shared");
        std::fs::create_dir_all(&shared).expect("mkdir shared");
        let mut command = std::process::Command::new(program);
        command
            .env("CIDA_ADMIT_SHARED_DIR", shared)
            .env_remove("CIDA_ADMIT_SHARED_DIR_FILE")
            .env("CIDA_ADMIT_STATE", &self.state)
            .env_remove("CIDA_ADMIT_HELD");
        command
    }

    fn shim_link(&self) -> PathBuf {
        let shim_dir = self.root.join("shimbin");
        std::fs::create_dir_all(&shim_dir).expect("mkdir shim");
        let link = shim_dir.join("nix");
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_cida"), &link).expect("symlink cida as nix");
        link
    }

    fn path_env(&self) -> String {
        format!(
            "{}:{}:/usr/bin:/bin",
            self.root.join("shimbin").display(),
            self.real_dir.display()
        )
    }

    fn log_text(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

const BIG: u64 = 64 * 1024 * 1024; // 64 GiB available: everything books
const SMALL: u64 = 1024 * 1024; // 1 GiB available: booking sizes refuse

#[test]
fn cida_nix_dry_run_classifies_and_books_nothing() {
    let w = World::new("dry", BIG);
    let bin = env!("CARGO_BIN_EXE_cida");
    let cases: &[(&[&str], &str, &str)] = &[
        (&["flake", "check"], "nix-flake-check", "30720"),
        (&["build", ".#x"], "nix", "4096"),
        (&["eval", ".#x"], "nix", "4096"),
        (&["--version"], "none", "0"),
        (&["fmt"], "none", "0"),
        (&["flake", "metadata"], "none", "0"),
        (&["rebuild"], "none", "0"),
        (&["evaluated"], "none", "0"),
    ];
    for (args, class, mib) in cases {
        let out = w
            .command(bin)
            .args(["nix", "--dry-run", "--real-nix"])
            .arg(&w.fixture)
            .args(["--proc-root"])
            .arg(&w.proc)
            .arg("--cgroup-root")
            .arg(&w.cgroup)
            .arg("--state-dir")
            .arg(&w.state)
            .arg("--refault-window-ms")
            .arg("0")
            .arg("--")
            .args(*args)
            .output()
            .expect("run cida nix --dry-run");
        assert_eq!(
            out.status.code(),
            Some(0),
            "args {args:?} stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains(&format!("class={class}")), "{args:?}: {text}");
        assert!(text.contains(&format!("mib={mib}")), "{args:?}: {text}");
        assert!(
            text.contains(&format!("real-nix={}", w.fixture.display())),
            "{args:?}: {text}"
        );
        assert!(
            text.contains(&format!("argv={}", args.join(" "))),
            "{args:?}: {text}"
        );
        assert!(!w.log.exists(), "dry-run must not exec the fixture");
    }

    // No real nix anywhere on PATH: exit 2 in `cida nix --dry-run`.
    let empty = w.root.join("emptybin");
    std::fs::create_dir_all(&empty).expect("mkdir empty");
    let out = w
        .command(bin)
        .args(["nix", "--dry-run", "--"])
        .args(["--version"])
        .env("PATH", &empty)
        .env_remove("CIDA_REAL_NIX")
        .output()
        .expect("run");
    assert_eq!(
        out.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("real nix not found"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn cida_nix_allow_books_and_execs_with_env() {
    let w = World::new("allow", BIG);
    let bin = env!("CARGO_BIN_EXE_cida");
    let _ = w.shim_link();
    let out = w
        .command(bin)
        .args(["nix", "--refault-window-ms", "0", "--proc-root"])
        .arg(&w.proc)
        .arg("--cgroup-root")
        .arg(&w.cgroup)
        .arg("--state-dir")
        .arg(&w.state)
        .args(["--", "flake", "check"])
        .env("PATH", w.path_env())
        .env("FIXTURE_LOG", &w.log)
        .output()
        .expect("run cida nix");
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "fixture-ran");
    let log = w.log_text();
    assert!(log.contains("argc=2"), "{log}");
    assert!(log.contains("arg1=flake"), "{log}");
    assert!(log.contains("arg2=check"), "{log}");
    assert!(log.contains("booked=1"), "{log}");
    // The user's own environment is forwarded untouched.
    assert!(log.contains("tag=unset"), "{log}");
}

#[test]
fn cida_nix_refusal_warns_and_runs_unbooked() {
    let w = World::new("refuse", SMALL);
    let bin = env!("CARGO_BIN_EXE_cida");
    let _ = w.shim_link();
    let out = w
        .command(bin)
        .args(["nix", "--refault-window-ms", "0", "--proc-root"])
        .arg(&w.proc)
        .arg("--cgroup-root")
        .arg(&w.cgroup)
        .arg("--state-dir")
        .arg(&w.state)
        .args(["--", "flake", "check"])
        .env("PATH", w.path_env())
        .env("FIXTURE_LOG", &w.log)
        .env("FIXTURE_TAG", "keepme")
        .output()
        .expect("run cida nix");
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("cida nix: admission refused (memory); running flake check unbooked"),
        "{stderr}"
    );
    let log = w.log_text();
    assert!(log.contains("booked=unset"), "{log}");
    assert!(log.contains("tag=keepme"), "{log}");
}

#[test]
fn cida_nix_wait_timeout_refuses_then_runs_unbooked() {
    let w = World::new("wait", SMALL);
    let bin = env!("CARGO_BIN_EXE_cida");
    let _ = w.shim_link();
    let started = std::time::Instant::now();
    let out = w
        .command(bin)
        .args([
            "nix",
            "--wait",
            "--wait-timeout-s",
            "1",
            "--wait-retry-ms",
            "100",
            "--refault-window-ms",
            "0",
            "--proc-root",
        ])
        .arg(&w.proc)
        .arg("--cgroup-root")
        .arg(&w.cgroup)
        .arg("--state-dir")
        .arg(&w.state)
        .args(["--", "build", ".#x"])
        .env("PATH", w.path_env())
        .env("FIXTURE_LOG", &w.log)
        .output()
        .expect("run cida nix --wait");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "must stay bounded"
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("cida nix: admission refused (memory); running build .#x unbooked"),
        "{stderr}"
    );
    assert!(w.log_text().contains("booked=unset"), "{}", w.log_text());
}

#[test]
fn cida_nix_reentry_skips_booking_and_forwards_byte_identical() {
    let w = World::new("reentry", SMALL);
    let bin = env!("CARGO_BIN_EXE_cida");
    let _ = w.shim_link();
    // Even with an unreadable memory snapshot the booked child must sail through:
    // breaking meminfo proves the admit gate is never consulted.
    std::fs::remove_file(w.proc.join("meminfo")).expect("rm");
    let out = w
        .command(bin)
        .args(["nix", "--", "flake", "check", "--extra", "a b"])
        .env("PATH", w.path_env())
        .env("CID_NIX_BOOKED", "1")
        .env("FIXTURE_LOG", &w.log)
        .env("FIXTURE_TAG", "keepme")
        .output()
        .expect("run cida nix re-entry");
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let log = w.log_text();
    assert!(log.contains("argc=4"), "{log}");
    assert!(log.contains("arg1=flake"), "{log}");
    assert!(log.contains("arg2=check"), "{log}");
    assert!(log.contains("arg3=--extra"), "{log}");
    assert!(log.contains("arg4=a b"), "{log}");
    assert!(log.contains("booked=1"), "{log}");
    assert!(log.contains("tag=keepme"), "{log}");
    assert!(
        String::from_utf8_lossy(&out.stderr).is_empty(),
        "no refusal line: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn shim_mode_propagates_exit_code_and_missing_real_nix_is_127() {
    let w = World::new("shim", BIG);
    let shim = w.shim_link();
    // --version books nothing and reaches the fixture; its exit 7 is the shim's.
    let out = w
        .command(&shim)
        .args(["--version"])
        .env("PATH", w.path_env())
        .env("FIXTURE_LOG", &w.log)
        .env("FIXTURE_EXIT", "7")
        .output()
        .expect("run shim nix");
    assert_eq!(
        out.status.code(),
        Some(7),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "fixture-ran");
    let log = w.log_text();
    assert!(log.contains("arg1=--version"), "{log}");
    assert!(log.contains("booked=unset"), "{log}");

    // A shim whose PATH holds no real nix (only its own directory, excluded):
    // exit 127 with one clear line. Hidden roots keep the test off the host /proc.
    let out = w
        .command(&shim)
        .args(["--proc-root"])
        .arg(&w.proc)
        .arg("--cgroup-root")
        .arg(&w.cgroup)
        .arg("--state-dir")
        .arg(&w.state)
        .arg("--refault-window-ms")
        .arg("0")
        .arg("--")
        .arg("--version")
        .env("PATH", w.root.join("shimbin"))
        .env_remove("CIDA_REAL_NIX")
        .env_remove("CID_NIX_BOOKED")
        .output()
        .expect("run shim without real nix");
    assert_eq!(
        out.status.code(),
        Some(127),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.matches('\n').count(), 1, "{stderr}");
    assert!(stderr.contains("cida nix: real nix not found"), "{stderr}");
}

#[test]
fn a_nix_classes_peak_is_neither_recorded_nor_booked_from_a_record() {
    let w = World::new("recorded", BIG);
    let bin = env!("CARGO_BIN_EXE_cida");
    let booked = |args: &[&str]| {
        let out = w
            .command(bin)
            .args(["nix", "--dry-run", "--real-nix"])
            .arg(&w.fixture)
            .arg("--proc-root")
            .arg(&w.proc)
            .arg("--cgroup-root")
            .arg(&w.cgroup)
            .arg("--state-dir")
            .arg(&w.state)
            .arg("--")
            .args(args)
            .output()
            .expect("run cida nix --dry-run");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    // What a scope around the client measures leaves out the daemon's builds: it is not taken.
    for class in ["nix", "nix-flake-check"] {
        let out = w
            .command(bin)
            .args(["admit", "record", "--class", class])
            .args(["--peak-mib", "1000", "--state-dir"])
            .arg(&w.state)
            .output()
            .expect("record");
        assert!(!out.status.success(), "{class} was recorded");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(said.contains("nix daemon"), "{said}");
    }
    // Nor is such a figure from an earlier record used.
    std::fs::create_dir_all(&w.state).expect("state");
    std::fs::write(
        w.state.join("peaks.json"),
        r#"{"classes": {"nix-flake-check": {"peaks_kib": [1024000], "updated": ""}}}"#,
    )
    .expect("old record");
    let check = booked(&["flake", "check"]);
    assert!(check.contains("mib=30720"), "{check}");
    let build = booked(&["build"]);
    assert!(build.contains("mib=4096"), "{build}");
}

#[test]
fn cida_nix_settings_env_and_flags_resize_the_booking() {
    let w = World::new("sizes", BIG);
    let bin = env!("CARGO_BIN_EXE_cida");
    let dry = |extra: Vec<String>| {
        let mut cmd = w.command(bin);
        cmd.args(["nix", "--dry-run", "--real-nix"])
            .arg(&w.fixture)
            .args(["--proc-root"])
            .arg(&w.proc)
            .arg("--cgroup-root")
            .arg(&w.cgroup)
            .arg("--state-dir")
            .arg(&w.state)
            .args(&extra)
            .arg("--")
            .args(["flake", "check"]);
        cmd.output().expect("run cida nix --dry-run")
    };
    let out = dry(vec!["--check-mib".to_string(), "1234".to_string()]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("mib=1234"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let out = w
        .command(bin)
        .args(["nix", "--dry-run", "--real-nix"])
        .arg(&w.fixture)
        .args(["--proc-root"])
        .arg(&w.proc)
        .arg("--cgroup-root")
        .arg(&w.cgroup)
        .arg("--state-dir")
        .arg(&w.state)
        .args(["--", "build", ".#x"])
        .env("CIDA_NIX_BUILD_MIB", "77")
        .output()
        .expect("run cida nix --dry-run with env size");
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("mib=77"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}
