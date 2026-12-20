//! The cases of the old `fleet-wait.test.sh`, against the new program: the facts that need no network (landed, rejected, lock-free, the
//! refusals), against a throwaway origin.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn g(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.org",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "maintenance.auto=false",
        ])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct Fixture {
    tmp: PathBuf,
    landed: String,
    rejected: String,
}

fn fixture(name: &str) -> Fixture {
    let tmp = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    g(&tmp, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
    g(&tmp, &["clone", "-q", "origin.git", "work"]);
    let work = tmp.join("work");
    g(&work, &["commit", "-q", "--allow-empty", "-m", "one"]);
    g(&work, &["push", "-q", "origin", "HEAD:main"]);
    let landed = g(&work, &["rev-parse", "HEAD"]);
    g(&work, &["commit", "-q", "--allow-empty", "-m", "two"]);
    let rejected = g(&work, &["rev-parse", "HEAD"]);
    g(
        &work,
        &["push", "-q", "origin", "HEAD:refs/heads/queue-rejected/x"],
    );
    g(&tmp, &["clone", "-q", "origin.git", "repo"]);
    g(
        &tmp.join("repo"),
        &[
            "fetch",
            "-q",
            "origin",
            "+refs/heads/*:refs/remotes/origin/*",
        ],
    );
    Fixture {
        tmp,
        landed,
        rejected,
    }
}

impl Fixture {
    fn run(&self, env: &[(&str, &str)], args: &[&str]) -> (i32, String) {
        let mut c = Command::new(env!("CARGO_BIN_EXE_fleet-wait"));
        c.args(args)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap())
            .env("HOME", &self.tmp)
            .env("FLEET_WAIT_CONFIG", "/dev/null")
            .env("FLEET_POLL", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("FLEET_REPO", self.tmp.join("repo"));
        for (k, v) in env {
            c.env(k, v);
        }
        let out = c.output().unwrap();
        (
            out.status.code().unwrap_or(-1),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stderr),
                String::from_utf8_lossy(&out.stdout)
            ),
        )
    }
}

#[test]
fn the_facts_that_need_no_network() {
    let f = fixture("wait-facts");
    let expect = |want: i32, env: &[(&str, &str)], args: &[&str]| -> String {
        let (rc, out) = f.run(env, args);
        assert_eq!(rc, want, "'{args:?}' exited {rc}, expected {want}: {out}");
        out
    };
    expect(2, &[], &[]); // no command: usage
    expect(2, &[], &["landed", "abc123"]); // a short sha is refused
    expect(
        2,
        &[],
        &["landed", "0123456789012345678901234567890123456789"],
    ); // an unknown sha is refused
    let out = expect(0, &[], &["landed", &f.landed]);
    assert!(out.contains("is part of main"), "{out}");
    let out = expect(1, &[], &["landed", &f.rejected]); // a queue-rejected tip fails at once, no waiting
    assert!(out.contains("REJECTED"), "{out}");
    expect(2, &[], &["converged", "hub", &f.landed]); // no FLEET_HOST_hub setting
    let out = expect(
        2,
        &[("FLEET_HOST_hub", "root@hub.example.org")],
        &["converged", "hub", &f.landed],
    );
    assert!(out.contains("refusing a root login"), "{out}");
    expect(2, &[], &["lock-free", "deploy"]); // no FLEET_LOCK_ROOT
    let locks = f.tmp.join("locks");
    fs::create_dir_all(locks.join("deploy")).unwrap();
    fs::write(locks.join("deploy/owner"), "lane-a\n").unwrap();
    let lr = locks.to_str().unwrap();
    let out = expect(
        1,
        &[("FLEET_LOCK_ROOT", lr)],
        &["--timeout", "0", "lock-free", "deploy"],
    );
    assert!(out.contains("lock held: lane-a "), "{out}");
    fs::remove_dir_all(locks.join("deploy")).unwrap();
    expect(0, &[("FLEET_LOCK_ROOT", lr)], &["lock-free", "deploy"]);
    // a root login for a train host is refused at the start, with one line, not at every poll until the timeout
    let started = std::time::Instant::now();
    let out = expect(
        2,
        &[
            (
                "FLEET_TRAIN_HOSTS",
                "alice@n0.example.org root@n1.example.org",
            ),
            ("FLEET_STATE_DIR", "/state"),
        ],
        &["trained", &f.landed],
    );
    assert!(
        out.contains("refusing a root login (root@n1.example.org)"),
        "{out}"
    );
    assert_eq!(out.trim().lines().count(), 1, "{out}");
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    // nothing is built in: the state directory and the gate context must be set
    let out = expect(
        2,
        &[("FLEET_TRAIN_HOSTS", "alice@n0.example.org")],
        &["trained", &f.landed],
    );
    assert!(
        out.contains("FLEET_STATE_DIR") || out.contains("STATE_DIR"),
        "{out}"
    );
    let out = expect(
        2,
        &[("FLEET_FORGE_API", "http://127.0.0.1:9/api")],
        &["gate", &f.landed],
    );
    assert!(out.contains("GATE_CONTEXT"), "{out}");
    expect(2, &[], &["published", &f.landed]); // no FLEET_PUBLISHED_URL
    expect(2, &[], &["gate", &f.landed]); // no FLEET_FORGE_API
}

#[test]
fn the_config_file_supplies_the_settings() {
    let f = fixture("wait-config");
    let conf = f.tmp.join("config");
    fs::write(
        &conf,
        format!(
            "# invented example\nFLEET_REPO=\"{}\"\nFLEET_LOCK_ROOT=$HOME/locks\n",
            f.tmp.join("repo").display()
        ),
    )
    .unwrap();
    fs::create_dir_all(f.tmp.join("locks")).unwrap();
    let (rc, out) = f.run(
        &[
            ("FLEET_WAIT_CONFIG", conf.to_str().unwrap()),
            ("FLEET_REPO", "/nonexistent"),
        ],
        &["landed", &f.landed],
    );
    assert_eq!(rc, 0, "{out}");
    let (rc, out) = f.run(
        &[("FLEET_WAIT_CONFIG", conf.to_str().unwrap())],
        &["lock-free", "deploy"],
    );
    assert_eq!(rc, 0, "{out}");
    fs::write(&conf, "not an assignment\n").unwrap();
    let (rc, out) = f.run(
        &[("FLEET_WAIT_CONFIG", conf.to_str().unwrap())],
        &["status"],
    );
    assert_eq!(rc, 2, "{out}");
}

#[test]
fn both_binaries_answer_their_version() {
    for (exe, name) in [
        (env!("CARGO_BIN_EXE_cida"), "cida"),
        (env!("CARGO_BIN_EXE_fleet-wait"), "fleet-wait"),
    ] {
        let out = Command::new(exe)
            .args(["--version"])
            .env_clear()
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{name} --version exited {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            format!("{name} {}", env!("CARGO_PKG_VERSION")),
            "{name} --version prints its name and the package version"
        );
    }
}

#[test]
fn both_usage_texts_list_the_version_flag() {
    for (exe, name) in [
        (env!("CARGO_BIN_EXE_cida"), "cida"),
        (env!("CARGO_BIN_EXE_fleet-wait"), "fleet-wait"),
    ] {
        // No command: the usage goes to stderr with exit 2.
        let out = Command::new(exe).env_clear().output().unwrap();
        let usage = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{name}: {usage}");
        assert!(
            usage.contains("--version"),
            "{name} lists --version: {usage}"
        );
    }
}
