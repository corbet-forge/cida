//! The seats of `cida admit`, with the built binary against a fake /proc and cgroup root: many
//! callers at once, a killed holder, a directory that cannot be used or is full, a second account,
//! the order of the waiters and a run inside a run. No user manager: the reservation is the seat.

#[path = "../../testsupport/folders.rs"]
mod testsupport;

#[path = "../src/test_exe.rs"]
mod test_exe;

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct World {
    root: PathBuf,
    shared: PathBuf,
}

impl World {
    /// A machine with 10 GiB available and a shared seat directory.
    fn new() -> World {
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!("cida-seats-{}-{n}", std::process::id()));
        testsupport::gone_with_the_test(&root);
        let _ = std::fs::remove_dir_all(&root);
        let proc = root.join("proc");
        for dir in ["proc/pressure", "proc/self", "cgroup/worker1", "shared"] {
            std::fs::create_dir_all(root.join(dir)).expect("mkdir");
        }
        let write = |path: PathBuf, text: &str| std::fs::write(path, text).expect("write");
        write(
            proc.join("meminfo"),
            "MemTotal: 65536000 kB\nMemAvailable: 10485760 kB\n",
        );
        write(
            proc.join("pressure/memory"),
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=1\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        );
        write(proc.join("vmstat"), "workingset_refault_file 100\n");
        write(proc.join("self/cgroup"), "0::/worker1\n");
        write(root.join("cgroup/worker1/memory.current"), "1048576\n");
        write(root.join("cgroup/worker1/memory.max"), "max\n");
        World {
            shared: root.join("shared"),
            root,
        }
    }

    fn flags(&self, cmd: &mut Command, account: &str) {
        cmd.args(["--refault-window-ms", "0", "--wait-retry-ms", "20"])
            .arg("--proc-root")
            .arg(self.root.join("proc"))
            .arg("--cgroup-root")
            .arg(self.root.join("cgroup"))
            .arg("--state-dir")
            .arg(self.root.join("state-of").join(account))
            .env_remove("CIDA_ADMIT_HELD")
            .env_remove("CIDA_ADMIT_PRIORITY")
            .env_remove("GITHUB_REF")
            .env("CIDA_ADMIT_SHARED_DIR", &self.shared);
    }

    /// `cida admit run` of `account` for `mib`, without a user manager.
    fn run(&self, account: &str, mib: u64, extra: &[&str], script: &str) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cida"));
        cmd.args(["admit", "run", "--class", "heavy", "--peak-mib"])
            .arg(mib.to_string())
            .args(["--systemctl", "false"]);
        self.flags(&mut cmd, account);
        cmd.args(extra)
            .args(["--", "sh", "-c", script])
            .env("ROOT", &self.root)
            .env("BIN", env!("CARGO_BIN_EXE_cida"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    /// A command that runs until [`World::release`] of `name`.
    fn hold(&self, account: &str, mib: u64, name: &str, extra: &[&str]) -> Child {
        let script = format!(
            "echo {name} >> \"$ROOT/started\"; while [ ! -e \"$ROOT/release-{name}\" ] && [ -d \"$ROOT\" ]; do sleep 0.02; done"
        );
        self.run(account, mib, extra, &script)
            .spawn()
            .expect("spawn")
    }

    fn release(&self, name: &str) {
        std::fs::write(self.root.join(format!("release-{name}")), "").expect("write");
    }

    fn started(&self) -> Vec<String> {
        std::fs::read_to_string(self.root.join("started"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn seats(&self) -> Vec<PathBuf> {
        std::fs::read_dir(&self.shared)
            .expect("read")
            .map(|e| e.expect("entry").path())
            .filter(|p| p.extension().is_some_and(|e| e == "seat"))
            .collect()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

trait TapRelease {
    /// Release the holder's command before it is waited for.
    fn tap_release(self, w: &World, name: &str) -> Child;
}

impl TapRelease for Child {
    fn tap_release(self, w: &World, name: &str) -> Child {
        w.release(name);
        self
    }
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn finish(child: Child) -> (Option<i32>, String) {
    let out = child.wait_with_output().expect("wait");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn many_callers_at_once_never_pass_together() {
    for _ in 0..3 {
        let w = World::new();
        // 10 GiB available, 4 GiB each: two fit.
        let mut children: Vec<Child> = (0..12)
            .map(|i| w.hold(&format!("account{}", i % 3), 4096, "all", &[]))
            .collect();
        until("ten refusals", || {
            children
                .iter_mut()
                .filter_map(|c| c.try_wait().expect("try_wait"))
                .count()
                == 10
        });
        assert_eq!(w.seats().len(), 2, "two seats, the refused ones left none");
        w.release("all");
        let mut codes: Vec<Option<i32>> = children.into_iter().map(|c| finish(c).0).collect();
        codes.sort_unstable();
        assert_eq!(&codes[..2], &[Some(0), Some(0)]);
        assert_eq!(&codes[2..], &[Some(3); 10]);
        assert_eq!(w.started().len(), 2);
        assert!(w.seats().is_empty());
    }
}

#[test]
fn a_killed_holder_frees_its_reservation_at_once() {
    let w = World::new();
    let mut holder = w.hold("a", 8192, "a", &[]);
    until("the holder", || w.started() == ["a"]);
    let (code, err) = finish(w.hold("b", 8192, "b", &[]));
    assert_eq!(code, Some(3), "{err}");
    holder.kill().expect("kill -9");
    holder.wait().expect("wait");
    w.release("b");
    let (code, err) = finish(w.hold("b", 8192, "b", &[]));
    assert_eq!(code, Some(0), "{err}");
    assert!(w.seats().is_empty(), "the dead seat was swept");
    w.release("a");
}

#[test]
fn a_terminated_holder_ends_its_command() {
    let w = World::new();
    let script = "trap 'echo got >> \"$ROOT/started\"; exit 7' TERM; echo up >> \"$ROOT/started\"; while [ -d \"$ROOT\" ]; do sleep 0.02; done";
    let holder = w.run("a", 1024, &[], script).spawn().expect("spawn");
    until("the command", || w.started() == ["up"]);
    let pid = holder.id().to_string();
    assert!(Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .expect("kill")
        .success());
    let (code, err) = finish(holder);
    assert_eq!(code, Some(7), "{err}");
    assert!(w.seats().is_empty());
}

#[test]
fn a_shared_directory_that_cannot_be_used_admits_nothing() {
    let w = World::new();
    let missing = w.root.join("not-there");
    let check = |mut cmd: Command, code: i32| {
        let (got, err) = finish(cmd.spawn().expect("spawn"));
        assert_eq!(got, Some(code), "{err}");
        assert!(err.contains("REFUSED"), "{err}");
    };
    let run = || w.run("a", 1024, &[], "echo ran >> \"$ROOT/started\"");
    let mut cmd = run();
    cmd.env("CIDA_ADMIT_SHARED_DIR", &missing);
    check(cmd, 3);
    // The machine file names it: the same.
    let machine = w.root.join("shared-dir");
    std::fs::write(&machine, format!("{}\n", missing.display())).expect("write");
    let mut cmd = run();
    cmd.env_remove("CIDA_ADMIT_SHARED_DIR")
        .env("CIDA_ADMIT_SHARED_DIR_FILE", &machine);
    check(cmd, 3);
    std::fs::write(&machine, "").expect("write");
    let mut cmd = run();
    cmd.env_remove("CIDA_ADMIT_SHARED_DIR")
        .env("CIDA_ADMIT_SHARED_DIR_FILE", &machine);
    check(cmd, 3);
    // The config file names it.
    let config = w.root.join("admit.json");
    std::fs::write(
        &config,
        format!("{{\"shared_dir\":\"{}\"}}", missing.display()),
    )
    .expect("write");
    let mut cmd = w.run(
        "a",
        1024,
        &["--config", config.to_str().expect("utf-8")],
        "echo ran >> \"$ROOT/started\"",
    );
    cmd.env_remove("CIDA_ADMIT_SHARED_DIR");
    check(cmd, 3);
    // Not writable for this account.
    let locked = w.root.join("locked");
    std::fs::create_dir(&locked).expect("mkdir");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).expect("chmod");
    if std::fs::write(locked.join("probe"), "").is_err() {
        let mut cmd = run();
        cmd.env("CIDA_ADMIT_SHARED_DIR", &locked);
        check(cmd, 3);
        // The plain gate refuses too.
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cida"));
        cmd.args(["admit", "--class", "heavy", "--peak-mib", "1"])
            .stderr(Stdio::piped());
        w.flags(&mut cmd, "a");
        cmd.env("CIDA_ADMIT_SHARED_DIR", &locked);
        check(cmd, 1);
    }
    assert!(w.started().is_empty(), "nothing ran");
    assert!(!missing.exists(), "a shared directory is never created");
    assert!(
        !w.root.join("state-of/a/seats").exists(),
        "no private fallback"
    );
}

#[test]
fn a_full_directory_admits_nothing() {
    let w = World::new();
    // A file size limit of 0 with XFSZ ignored: files can be created, not written, like a full disk.
    let inner = w.run("a", 1024, &[], "echo ran >> \"$ROOT/started\"");
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "trap '' XFSZ; ulimit -f 0; exec \"$0\" \"$@\""])
        .arg(inner.get_program())
        .args(inner.get_args())
        .stderr(Stdio::piped());
    for (key, value) in inner.get_envs() {
        match value {
            Some(v) => cmd.env(key, v),
            None => cmd.env_remove(key),
        };
    }
    let (code, err) = finish(cmd.spawn().expect("spawn"));
    assert_eq!(code, Some(3), "{err}");
    assert!(err.contains("cannot write"), "{err}");
    assert!(w.seats().is_empty());
    assert!(!w.root.join("started").exists());
}

#[test]
fn two_accounts_share_the_seats_whatever_their_umask() {
    let w = World::new();
    let inner = w.hold("a", 4096, "a", &[]);
    until("the holder", || w.started() == ["a"]);
    w.release("a");
    assert_eq!(finish(inner).0, Some(0));

    let script =
        "stat -c %a \"$ROOT/shared/gate.lock\" \"$ROOT/shared\"/*.seat >> \"$ROOT/started\"";
    std::fs::remove_file(w.shared.join("gate.lock")).expect("rm");
    std::fs::remove_file(w.root.join("started")).expect("rm");
    let run = w.run("a", 1024, &[], script);
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "umask 077; exec \"$0\" \"$@\""])
        .arg(run.get_program())
        .args(run.get_args())
        .env("ROOT", &w.root)
        .env("CIDA_ADMIT_SHARED_DIR", &w.shared)
        .stderr(Stdio::piped());
    let (code, err) = finish(cmd.spawn().expect("spawn"));
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(w.started(), ["660", "660"]);

    // Another account's holder, stood in for by this test process: its seat counts.
    let seat = w.shared.join("0123.seat");
    std::fs::write(
        &seat,
        "{\"prio\":1,\"ticket\":1,\"class\":\"heavy\",\"peak_kib\":8388608,\"since\":9999999999,\"pid\":1,\"uid\":4242,\"host\":\"other\"}\n",
    )
    .expect("write");
    let file = std::fs::File::open(&seat).expect("open");
    file.lock().expect("lock");
    let (code, err) = finish(w.hold("b", 4096, "b", &[]));
    assert_eq!(code, Some(3), "{err}");
    let mut list = Command::new(env!("CARGO_BIN_EXE_cida"));
    list.args(["admit", "list", "--json"])
        .arg("--state-dir")
        .arg(w.root.join("state-of/b"))
        .env("CIDA_ADMIT_SHARED_DIR", &w.shared);
    let out = list.output().expect("list");
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(doc["seats"][0]["uid"], serde_json::json!(4242), "{doc}");
    // It ends (the lock is gone): it no longer counts, and the next caller removes it. Released by
    // name: closing is not enough while a child that another test is starting holds a copy of the
    // open file.
    file.unlock().expect("release");
    drop(file);
    w.release("b");
    let (code, err) = finish(w.hold("b", 4096, "b", &[]));
    assert_eq!(code, Some(0), "{err}");
    assert!(!seat.exists());
}

#[test]
fn the_queue_batch_goes_first_among_the_waiters() {
    let w = World::new();
    let a = w.hold("a", 8192, "a", &[]);
    until("a", || w.started() == ["a"]);
    let b = w.hold("b", 8192, "b", &["--wait", "--wait-timeout-s", "60"]);
    until("b waits", || w.seats().len() == 2);
    let c = w.hold(
        "c",
        8192,
        "c",
        &["--wait", "--wait-timeout-s", "60", "--priority", "queue"],
    );
    until("c waits", || w.seats().len() == 3);
    // 2 GiB are free beside a and neither waiter fits there, so a smaller newcomer passes them.
    let (code, err) = finish(w.run("d", 1024, &[], "true").spawn().expect("spawn"));
    assert_eq!(code, Some(0), "{err}");
    w.release("a");
    until("the batch", || w.started() == ["a", "c"]);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(w.started(), ["a", "c"], "b waits for the batch");
    w.release("c");
    until("b", || w.started() == ["a", "c", "b"]);
    w.release("b");
    for child in [a, b, c] {
        assert_eq!(finish(child).0, Some(0));
    }
    assert!(w.seats().is_empty());
}

#[test]
fn a_run_inside_a_run_does_not_wait_for_itself() {
    let w = World::new();
    let inner = |mib: u64, extra: &str| {
        format!(
            "\"$BIN\" admit run --class heavy --peak-mib {mib} --systemctl false --refault-window-ms 0 --proc-root \"$ROOT/proc\" --cgroup-root \"$ROOT/cgroup\" --state-dir \"$ROOT/state-of/a\" {extra} -- sh -c 'echo {mib} >> \"$ROOT/started\"'"
        )
    };
    // As large as the outer one or smaller: covered by it, although nothing else fits.
    let (code, err) = finish(
        w.run("a", 8192, &[], &inner(8192, ""))
            .spawn()
            .expect("spawn"),
    );
    assert_eq!(code, Some(0), "{err}");
    // Larger than the outer one: gated on memory, without the outer one counted against it.
    let (code, err) = finish(
        w.run("a", 2048, &[], &inner(9216, ""))
            .spawn()
            .expect("spawn"),
    );
    assert_eq!(code, Some(0), "{err}");
    let (code, err) = finish(
        w.run("a", 2048, &[], &inner(20480, ""))
            .spawn()
            .expect("spawn"),
    );
    assert_eq!(code, Some(3), "{err}");
    assert_eq!(w.started(), ["8192", "9216"]);
    assert!(w.seats().is_empty());
    // With the environment cleared, the parent process still says which run this is inside of.
    let cleared = "env -i ROOT=\"$ROOT\" BIN=\"$BIN\" PATH=\"$PATH\" sh -c '\"$BIN\" admit run --class heavy --peak-mib 8192 --systemctl false --refault-window-ms 0 --proc-root \"$ROOT/proc\" --cgroup-root \"$ROOT/cgroup\" --state-dir \"$ROOT/state-of/a\" --shared-dir \"$ROOT/shared\" -- true'".to_string();
    let (code, err) = finish(w.run("a", 8192, &[], &cleared).spawn().expect("spawn"));
    assert_eq!(code, Some(0), "{err}");
    // A floor of one lets a job larger than the free memory run, but only when it is alone.
    let floor = ["--floor-slots", "1"];
    let (code, err) = finish(w.hold("c", 20480, "solo", &floor).tap_release(&w, "solo"));
    assert_eq!(code, Some(0), "{err}");
    let a = w.hold("a", 1024, "a", &[]);
    until("a", || w.started().contains(&"a".to_string()));
    let (code, err) = finish(w.hold("c", 20480, "c", &floor));
    assert_eq!(code, Some(3), "{err}");
    w.release("a");
    assert_eq!(finish(a).0, Some(0));
}

#[test]
fn the_booked_nix_keeps_its_seat_and_an_unusable_directory_runs_nothing() {
    let w = World::new();
    let nix = w.root.join("nix");
    std::fs::write(&nix, "#!/bin/sh\necho nix >> \"$ROOT/started\"; while [ ! -e \"$ROOT/release-nix\" ] && [ -d \"$ROOT\" ]; do sleep 0.02; done\n").expect("write");
    test_exe::make_executable(&nix);
    let shim = |shared: &Path| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cida"));
        cmd.args(["nix", "--real-nix"])
            .arg(&nix)
            .args(["--build-mib", "8192"]);
        w.flags(&mut cmd, "a");
        cmd.env("CIDA_ADMIT_SHARED_DIR", shared)
            .env_remove("CID_NIX_BOOKED")
            .env("ROOT", &w.root)
            .args(["--", "build", ".#x"])
            .stderr(Stdio::piped());
        cmd.spawn().expect("spawn")
    };
    let (code, err) = finish(shim(&w.root.join("not-there")));
    assert_eq!(code, Some(3), "{err}");
    assert!(w.started().is_empty());

    let booked = shim(&w.shared);
    until("nix", || w.started() == ["nix"]);
    let (code, err) = finish(w.hold("b", 4096, "b", &[]));
    assert_eq!(code, Some(3), "{err}");
    w.release("nix");
    assert_eq!(finish(booked).0, Some(0));
    w.release("b");
    let (code, err) = finish(w.hold("b", 4096, "b", &[]));
    assert_eq!(code, Some(0), "{err}");
}

/// A live holder whose seat is not a seat, stood in for by this test process.
fn broken_seat(w: &World) -> std::fs::File {
    let path = w.shared.join("bad.seat");
    std::fs::write(&path, "nope\n").expect("write");
    let file = std::fs::File::open(&path).expect("open");
    file.lock().expect("lock");
    file
}

#[test]
fn a_seat_that_cannot_be_read_admits_nothing_and_no_floor_passes_it() {
    let w = World::new();
    let _held = broken_seat(&w);
    let admit = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cida"));
        cmd.arg("admit").args(args);
        w.flags(&mut cmd, "a");
        cmd.output().expect("run").status.code()
    };
    let gate = ["--class", "x", "--peak-mib", "1"];
    let floor = ["--class", "x", "--peak-mib", "1", "--floor-slots", "1"];
    assert_eq!(admit(&gate), Some(1));
    assert_eq!(admit(&floor), Some(1));
    let reserve = ["reserve", "--class", "vm-x", "--peak-mib", "1"];
    assert_eq!(admit(&reserve), Some(3));
    assert_eq!(
        admit(&[&reserve[..], &["--floor-slots", "1"]].concat()),
        Some(3)
    );
    let (code, err) = finish(w.hold("a", 1, "a", &["--floor-slots", "1"]));
    assert_eq!(code, Some(3), "{err}");
    // `cida nix` does not run nix unbooked then.
    let mut nix = Command::new(env!("CARGO_BIN_EXE_cida"));
    nix.args(["nix", "--real-nix", "true"]);
    w.flags(&mut nix, "a");
    nix.env_remove("CID_NIX_BOOKED")
        .args(["--", "build", ".#x"])
        .stderr(Stdio::piped());
    let (code, err) = finish(nix.spawn().expect("spawn"));
    assert_eq!(code, Some(3), "{err}");
    assert!(!err.contains("unbooked"), "{err}");
}

#[test]
fn what_can_never_start_is_refused_at_once_and_holds_nobody_up() {
    let w = World::new();
    let start = Instant::now();
    // 100 GiB on a machine of 62 GiB.
    let (code, err) = finish(w.hold("a", 102_400, "a", &["--wait", "--wait-timeout-s", "60"]));
    assert_eq!(code, Some(3), "{err}");
    assert!(err.contains("too-large"), "{err}");
    assert!(start.elapsed() < Duration::from_secs(20), "it waited");
    assert!(w.seats().is_empty());
    // The same for more than the caller's own limit (1 GiB here).
    std::fs::write(w.root.join("cgroup/worker1/memory.max"), "1073741824\n").expect("write");
    let (code, err) = finish(w.hold("a", 4096, "a", &["--wait", "--wait-timeout-s", "60"]));
    assert_eq!(code, Some(3), "{err}");
    assert!(err.contains("too-large"), "{err}");
    assert!(start.elapsed() < Duration::from_secs(20), "it waited");
    // A floor does not lift the caller's own limit, so it does not wait on it either.
    let floor = ["--floor-slots", "1", "--wait", "--wait-timeout-s", "60"];
    let (code, err) = finish(w.hold("a", 4096, "a", &floor));
    assert_eq!(code, Some(3), "{err}");
    assert!(err.contains("too-large"), "{err}");
    assert!(start.elapsed() < Duration::from_secs(20), "it waited");
    assert!(w.seats().is_empty());
    // Without such a limit a floor still grants more than the machine has, when nothing else runs.
    std::fs::write(w.root.join("cgroup/worker1/memory.max"), "max\n").expect("write");
    let (code, err) = finish(w.hold("a", 102_400, "solo", &floor).tap_release(&w, "solo"));
    assert_eq!(code, Some(0), "{err}");
}

#[test]
fn readers_never_meet_a_half_written_seat() {
    use cida::admit::seats;
    let w = World::new();
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        for _ in 0..3 {
            s.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    let found = seats::scan(&w.shared).expect("every seat reads");
                    assert!(found.len() <= 1);
                }
            });
        }
        for i in 0..400 {
            let gate = seats::gate(&w.shared).expect("gate");
            let mut held = seats::take(&w.shared, &format!("s{i}"), 1, "x", 1, 0).expect("take");
            held.run(1).expect("run");
            drop(held);
            drop(gate);
        }
        done.store(true, Ordering::Relaxed);
    });
    assert!(w.seats().is_empty());
}

#[test]
fn a_waiter_is_not_woken_by_its_own_attempt() {
    let w = World::new();
    let a = w.hold("a", 8192, "a", &[]);
    until("a", || w.started() == ["a"]);
    // Every attempt of a waiter asks the user manager once: count them.
    let asked = w.root.join("asked");
    std::fs::write(&asked, "#!/bin/sh\necho x >> \"$ROOT/attempts\"\nexit 1\n").expect("write");
    test_exe::make_executable(&asked);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cida"));
    cmd.args(["admit", "run", "--class", "heavy", "--peak-mib", "8192"])
        .args(["--wait", "--wait-timeout-s", "60", "--systemctl"])
        .arg(&asked);
    w.flags(&mut cmd, "b");
    cmd.args(["--wait-retry-ms", "60000", "--", "true"])
        .env("ROOT", &w.root);
    let mut waiter = cmd.spawn().expect("spawn");
    let attempts = || {
        std::fs::read_to_string(w.root.join("attempts"))
            .unwrap_or_default()
            .lines()
            .count()
    };
    until("the first attempt", || attempts() >= 1);
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        attempts() <= 2,
        "{} attempts while nothing changed",
        attempts()
    );
    w.release("a");
    assert_eq!(finish(a).0, Some(0));
    until("the waiter", || {
        waiter.try_wait().expect("try_wait").is_some()
    });
    assert_eq!(waiter.wait().expect("wait").code(), Some(0));
}

#[test]
fn smaller_requests_pass_a_waiter_that_does_not_fit_but_not_without_end() {
    let world = World::new();
    // 10 GiB available: 4 are held, the big one asks for 8 and waits.
    let held = world.hold("a", 4096, "first", &[]);
    until("first runs", || {
        world.started().iter().any(|n| n == "first")
    });
    let big = world.hold("a", 8192, "big", &["--wait"]);
    until("big waits", || world.seats().len() == 2);
    for n in 0..8 {
        let out = world.run("b", 1024, &[], "true").output().expect("run");
        assert_eq!(out.status.code(), Some(0), "pass {n}: {out:?}");
    }
    // The ninth: 3 GiB beside the waiter's 8 are more than the 10 there are, so it would delay the waiter.
    let out = world.run("b", 3072, &[], "true").output().expect("run");
    assert_eq!(out.status.code(), Some(3), "the ninth: {out:?}");
    // 1 GiB fits beside it once the first run has ended: it delays nobody and starts.
    let beside = world.hold("b", 1024, "beside", &[]);
    until("beside it starts", || {
        world.started() == ["first", "beside"]
    });
    // What ran before the large one has ended: it gets its turn while the one started later still runs.
    world.release("first");
    until("big starts", || world.started().iter().any(|n| n == "big"));
    world.release("beside");
    world.release("big");
    for child in [held, big, beside] {
        assert!(child.wait_with_output().expect("wait").status.success());
    }
}

#[test]
fn a_larger_request_passes_nobody() {
    let world = World::new();
    let held = world.hold("a", 4096, "first", &[]);
    until("first runs", || {
        world.started().iter().any(|n| n == "first")
    });
    let big = world.hold("a", 8192, "big", &["--wait"]);
    until("big waits", || world.seats().len() == 2);
    // Larger than the waiter: it does not pass, though it would fit beside the running one.
    let out = world.run("b", 9000, &[], "true").output().expect("run");
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let out = world
        .run("b", 1024, &["--priority", "background"], "true")
        .output()
        .expect("run");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    world.release("first");
    world.release("big");
    for child in [held, big] {
        assert!(child.wait_with_output().expect("wait").status.success());
    }
}

/// A `systemd-run` that only runs what follows `--`, so that a run takes the path with a recorded
/// reservation. Nothing arms it, so it stays recorded and the run ends with 5 after its command.
fn stand_in_systemd_run(w: &World) -> String {
    let path = w.root.join("systemd-run");
    std::fs::write(
        &path,
        "#!/bin/sh\nwhile [ \"$1\" != -- ]; do shift; done; shift\nexec \"$@\"\n",
    )
    .expect("write");
    test_exe::make_executable(&path);
    path.display().to_string()
}

#[test]
fn a_callers_own_reservations_count_against_the_waiter_it_passes() {
    for other in ["b", "a"] {
        let w = World::new();
        let stand_in = stand_in_systemd_run(&w);
        let scope = ["--systemctl", "true", "--systemd-run", stand_in.as_str()];
        let first = w.hold("a", 4096, "first", &scope);
        until("first", || w.started() == ["first"]);
        let mut wait = scope.to_vec();
        wait.push("--wait");
        let big = w.hold(other, 8192, "big", &wait);
        until("big waits", || w.seats().len() == 2);
        let (code, err) = finish(w.run(other, 1024, &scope, "true").spawn().expect("spawn"));
        assert_eq!(code, Some(5), "first by a, the others by {other}: {err}");
        w.release("first");
        w.release("big");
        assert_eq!(finish(first).0, Some(5));
        assert_eq!(finish(big).0, Some(5));
    }
}

#[test]
fn a_waiter_that_fits_with_the_arc_credit_is_not_passed() {
    let w = World::new();
    let arc = w.root.join("proc/spl/kstat/zfs");
    std::fs::create_dir_all(&arc).expect("mkdir");
    // 20 GiB of ARC, half of it credited: 20 GiB free for the gate.
    std::fs::write(
        arc.join("arcstats"),
        "9 1 0x01 1 1 1 1\nname type data\nsize 4 21474836480\nc_min 4 0\n",
    )
    .expect("write");
    let first = w.hold("a", 6144, "first", &[]);
    until("first", || w.started() == ["first"]);
    // It does not look again for a long while, so that it cannot race the newcomer.
    let mut big = w.hold("a", 16384, "big", &["--wait", "--wait-retry-ms", "600000"]);
    until("big waits", || w.seats().len() == 2);
    std::thread::sleep(Duration::from_millis(300));
    let stop = |signal: &str| {
        Command::new("kill")
            .args([signal, &big.id().to_string()])
            .status()
            .expect("kill")
    };
    // Stopped while this test has the gate: it must not be stopped holding it, or the newcomer
    // would wait for it without end.
    let gate = cida::admit::seats::gate(&w.shared).expect("gate");
    stop("-STOP");
    drop(gate);
    w.release("first");
    assert_eq!(finish(first).0, Some(0));
    let (code, err) = finish(w.run("b", 6144, &[], "true").spawn().expect("spawn"));
    assert_eq!(code, Some(3), "{err}");
    stop("-KILL");
    let _ = big.wait();
}

#[test]
fn a_waiter_that_does_not_fit_although_nothing_runs_holds_nobody_up_and_says_so() {
    let w = World::new();
    let big = w.hold("a", 12288, "big", &["--wait", "--wait-timeout-s", "3"]);
    until("big waits", || w.seats().len() == 1);
    for n in 0..12 {
        let (code, err) = finish(w.run("b", 1024, &[], "true").spawn().expect("spawn"));
        assert_eq!(code, Some(0), "run {n}: {err}");
    }
    let (code, err) = finish(big);
    assert_eq!(code, Some(3), "{err}");
    assert_eq!(
        err.matches("does not fit although nothing runs (asked 12.0 GiB, available 10.0 GiB)")
            .count(),
        1,
        "{err}"
    );
}

#[test]
fn successful_runs_leave_their_time_and_overdue_reads_it() {
    let w = World::new();
    let overdue = |now: i64| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cida"));
        cmd.args(["admit", "overdue", "--now-epoch", &now.to_string()])
            .arg("--proc-root")
            .arg(w.root.join("proc"))
            .arg("--shared-dir")
            .arg(&w.shared)
            .arg("--state-dir")
            .arg(w.root.join("state-of/probe"));
        let out = cmd.output().expect("run");
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    };
    let record = || std::fs::read_to_string(w.shared.join("durations.json")).unwrap_or_default();
    let now = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_secs(),
    )
    .expect("time");
    // A run that fails teaches nothing.
    let (code, err) = finish(w.run("a", 64, &[], "exit 7").spawn().expect("spawn"));
    assert_eq!(code, Some(7), "{err}");
    assert_eq!(record(), "");
    let held = w.hold("a", 64, "first", &[]);
    until("first", || w.started() == ["first"]);
    let (code, out) = overdue(now + 100_000);
    assert_eq!(code, Some(0), "{out}");
    assert!(
        out.starts_with("no-history state=running class=heavy "),
        "{out}"
    );
    w.release("first");
    assert_eq!(finish(held).0, Some(0));
    assert!(record().contains("\"heavy\":["), "{}", record());
    assert_eq!(overdue(now + 100_000), (Some(0), String::new()));
    let held = w.hold("a", 64, "second", &[]);
    until("second", || w.started().len() == 2);
    assert_eq!(overdue(now + 60).0, Some(0));
    let (code, out) = overdue(now + 100_000);
    assert_eq!(code, Some(3), "{out}");
    assert!(
        out.starts_with("overdue state=running class=heavy pid=") && out.contains(" limit_s=3600 "),
        "{out}"
    );
    w.release("second");
    assert_eq!(finish(held).0, Some(0));
    // Seats that cannot be read are not "nothing is overdue".
    std::fs::write(w.shared.join("durations.json"), "junk").expect("write");
    assert_eq!(overdue(now).0, Some(1));
}

#[test]
fn a_busy_gate_does_not_hold_a_run_that_has_ended() {
    let w = World::new();
    let script = "echo first >> \"$ROOT/started\"; while [ ! -e \"$ROOT/release-first\" ]; do sleep 0.02; done";
    let held = w
        .run("a", 64, &[], script)
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    until("first", || w.started() == ["first"]);
    let gate = std::fs::File::open(w.shared.join("gate.lock")).expect("gate");
    gate.lock().expect("lock");
    w.release("first");
    let (code, err) = finish(held);
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("the run time is not recorded"), "{err}");
}

#[test]
fn without_a_user_manager_the_peak_comes_from_the_cgroup_or_the_processes() {
    let world = World::new();
    let run = |class: &str, procs: &str, then: &str| -> u64 {
        // `exec` keeps the pid, so the shell can name cida as the cgroup's process.
        let script = format!(
            "cd \"$ROOT\" && printf '1048576\\n' > cgroup/worker1/memory.peak && printf \"{procs}\" > cgroup/worker1/cgroup.procs && exec \"$BIN\" admit run --class {class} --peak-mib 64 --systemctl false --refault-window-ms 0 --proc-root \"$ROOT/proc\" --cgroup-root \"$ROOT/cgroup\" --state-dir \"$ROOT/held\" -- sh -c '{then}'"
        );
        let out = Command::new("sh")
            .args(["-c", &script])
            .env("ROOT", &world.root)
            .env("BIN", env!("CARGO_BIN_EXE_cida"))
            .env("CIDA_ADMIT_SHARED_DIR", &world.shared)
            .env_remove("CIDA_ADMIT_HELD")
            .output()
            .expect("run");
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(0), "{said}");
        said.split_once("measured peak ")
            .and_then(|(_, rest)| rest.split_once(" KiB recorded"))
            .and_then(|(kib, _)| kib.parse().ok())
            .unwrap_or_else(|| panic!("no measurement: {said}"))
    };
    // The cgroup grew by 1 GiB beyond the 1 MiB it held before the command started.
    let grow = "echo 1074790400 > \"$ROOT/cgroup/worker1/memory.peak\"";
    assert_eq!(run("alone", "$$\\n", grow), 1_048_576);
    // A process of 100 MiB that is gone before anyone could look. With a stranger in it the cgroup
    // says nothing about this run: only the processes count.
    let short = "dd if=/dev/zero of=/dev/null bs=100M count=1 2>/dev/null";
    assert!(run("short", "$$\\n", short) >= 100 * 1024);
    let both = format!("{short}; {grow}");
    let shared = run("shared", "$$\\n999999\\n", &both);
    assert!((100 * 1024..1_048_576).contains(&shared), "{shared}");
}

#[test]
fn a_stored_peak_above_the_machine_never_locks_its_class_out() {
    let w = World::new();
    let state = w.root.join("state-of/first");
    std::fs::create_dir_all(&state).expect("state");
    let peaks = state.join("peaks.json");
    let write = |kib: &str| {
        let text =
            format!("{{\"classes\":{{\"heavy\":{{\"peaks_kib\":[{kib}],\"updated\":\"\"}}}}}}");
        std::fs::write(&peaks, text).expect("peaks");
    };
    let run = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cida"));
        cmd.args(["admit", "run", "--class", "heavy", "--systemctl", "false"]);
        w.flags(&mut cmd, "first");
        cmd.args(["--", "true"]).env("ROOT", &w.root);
        finish(cmd.stderr(Stdio::piped()).spawn().expect("spawn"))
    };
    // The machine has 65536000 KiB. 131 GiB is no measurement: the class runs, as never measured.
    write("137990000");
    let (code, err) = run();
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("no measurement yet"), "{err}");
    // So is a figure that only the margin lifts above the machine.
    write("60000000");
    let (code, err) = run();
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("no measurement yet"), "{err}");
    // A later, smaller measurement is what the class is from then on.
    write("137990000,1048576");
    let (code, err) = run();
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("1.2 GiB measured over 1 run"), "{err}");
}

#[test]
fn the_margin_alone_never_refuses_a_class_under_the_callers_limit() {
    let w = World::new();
    let state = w.root.join("state-of/first");
    std::fs::create_dir_all(&state).expect("state");
    let cgroup = w.root.join("cgroup/worker1");
    std::fs::write(cgroup.join("memory.max"), "1073741824\n").expect("max");
    std::fs::write(cgroup.join("memory.current"), "4194304\n").expect("current");
    let run = |kib: u64| {
        let text =
            format!("{{\"classes\":{{\"heavy\":{{\"peaks_kib\":[{kib}],\"updated\":\"\"}}}}}}");
        std::fs::write(state.join("peaks.json"), text).expect("peaks");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cida"));
        cmd.args(["admit", "run", "--class", "heavy", "--systemctl", "false"]);
        w.flags(&mut cmd, "first");
        cmd.args(["--", "true"]).env("ROOT", &w.root);
        finish(cmd.stderr(Stdio::piped()).spawn().expect("spawn"))
    };
    // 908 MiB ran under 1 GiB; with the margin it would be 1090 MiB.
    let (code, err) = run(930_120);
    assert_eq!(code, Some(0), "{err}");
    // What did not fit the limit even without the margin still cannot run there.
    let (code, err) = run(1_100_000);
    assert_eq!(code, Some(3), "{err}");
    assert!(err.contains("too-large"), "{err}");
}
