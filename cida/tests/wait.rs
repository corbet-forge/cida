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
fn all_binaries_answer_their_version() {
    for (exe, name) in [
        (env!("CARGO_BIN_EXE_cida"), "cida"),
        (env!("CARGO_BIN_EXE_fleet-wait"), "fleet-wait"),
        (env!("CARGO_BIN_EXE_cida-order-replay"), "cida-order-replay"),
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

fn stub_token() -> String {
    let parts = ["stub", "read", "tok", "example"];
    parts.join("-")
}

struct StubCurl {
    tmp: PathBuf,
    bin: PathBuf,
    data: PathBuf,
    argv_log: PathBuf,
    stdin_log: PathBuf,
}

impl StubCurl {
    fn install(root: &Path) -> Self {
        let bin = root.join("bin");
        let data = root.join("curl-data");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&data).unwrap();
        let argv_log = root.join("curl-argv.log");
        let stdin_log = root.join("curl-stdin.log");
        let script = bin.join("curl");
        fs::write(
            &script,
            r#"#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >> "$STUB_CURL_ARGV_LOG"
has_k=0
url=""
for arg in "$@"; do
  if [ "$arg" = "-K" ]; then
    has_k=1
  fi
  url="$arg"
done
if [ "$has_k" = "1" ]; then
  cat >> "$STUB_CURL_STDIN_LOG"
fi
if [ "${STUB_CURL_FAIL:-0}" = "1" ]; then
  exit 1
fi
case "$url" in
  *status=success*) cat "$STUB_CURL_DIR/success.json" ;;
  *status=cancelled*) cat "$STUB_CURL_DIR/cancelled.json" ;;
  *status=waiting*) cat "$STUB_CURL_DIR/waiting.json" ;;
  *) exit 22 ;;
esac
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&script).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&script, perms).unwrap();
        }
        Self {
            tmp: root.to_path_buf(),
            bin,
            data,
            argv_log,
            stdin_log,
        }
    }

    fn run(&self, exe: &str, env: &[(&str, &str)], args: &[&str]) -> (i32, String, String) {
        let path = format!("{}:{}", self.bin.display(), std::env::var("PATH").unwrap());
        let mut c = Command::new(exe);
        c.args(args)
            .env_clear()
            .env("PATH", path)
            .env("HOME", &self.tmp)
            .env("FLEET_WAIT_CONFIG", "/dev/null")
            .env("FLEET_POLL", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("FLEET_REPO", self.tmp.join("repo"))
            .env("STUB_CURL_DIR", &self.data)
            .env("STUB_CURL_ARGV_LOG", &self.argv_log)
            .env("STUB_CURL_STDIN_LOG", &self.stdin_log);
        for (k, v) in env {
            c.env(k, v);
        }
        let out = c.output().unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }
}

#[test]
fn fleet_wait_ci_settings_and_report() {
    let f = fixture("wait-ci");
    let stub = StubCurl::install(&f.tmp);
    let api = "https://forge.example.org/api/v1/repos/example/infra";
    let tok = stub_token();
    let tok_cmd = "printf '%s' \"$STUB_TOK\"";
    let run =
        |env: &[(&str, &str)], args: &[&str]| stub.run(env!("CARGO_BIN_EXE_fleet-wait"), env, args);

    // Missing required settings and bad inputs exit 2.
    assert_eq!(run(&[("FLEET_CI_WORKFLOW", "ci.yml")], &["ci"]).0, 2);
    assert_eq!(run(&[("FLEET_FORGE_API", api)], &["ci"]).0, 2);
    assert_eq!(
        run(
            &[
                ("FLEET_FORGE_API", api),
                ("FLEET_CI_WORKFLOW", "ci.yml&status=failed"),
            ],
            &["ci"],
        )
        .0,
        2
    );
    assert_eq!(
        run(
            &[("FLEET_FORGE_API", api), ("FLEET_CI_WORKFLOW", "ci yml")],
            &["ci"],
        )
        .0,
        2
    );
    assert_eq!(
        run(
            &[("FLEET_FORGE_API", api), ("FLEET_CI_WORKFLOW", "ci.yml")],
            &["ci", "extra"],
        )
        .0,
        2
    );
    assert_eq!(
        run(
            &[
                ("FLEET_FORGE_API", api),
                ("FLEET_CI_WORKFLOW", "ci.yml"),
                ("FLEET_NOW", "bad"),
            ],
            &["ci"],
        )
        .0,
        2
    );

    // Full queue health report with deterministic FLEET_NOW and no FLEET_REPO.
    let sha = "1111111111111111111111111111111111111111";
    fs::write(
        stub.data.join("success.json"),
        format!(
            r#"{{"workflow_runs":[{{"id":50,"workflow_id":"ci.yml","status":"success","commit_sha":"{sha}","created":"2026-01-01T00:00:00Z","started":"2026-01-01T00:01:00Z","stopped":"2026-01-01T00:03:05Z"}}]}}"#
        ),
    )
    .unwrap();
    fs::write(
        stub.data.join("cancelled.json"),
        r#"{"workflow_runs":[
            {"id":49,"workflow_id":"ci.yml","status":"cancelled"},
            {"id":51,"workflow_id":"ci.yml","status":"cancelled"},
            {"id":52,"workflow_id":"ci.yml","status":"cancelled"},
            {"id":53,"workflow_id":"other.yml","status":"cancelled"}
        ]}"#,
    )
    .unwrap();
    // FLEET_NOW = 2026-01-01T00:10:00Z = 1767226200; oldest waiting = 2026-01-01T00:05:00Z -> age 300s
    fs::write(
        stub.data.join("waiting.json"),
        r#"{"workflow_runs":[
            {"id":60,"workflow_id":"deploy.yml","status":"waiting","created":"2026-01-01T00:07:00Z"},
            {"id":61,"workflow_id":"build.yml","status":"waiting","created":"2026-01-01T00:06:00Z"},
            {"id":62,"workflow_id":"build.yml","status":"waiting","created":"2026-01-01T00:05:00Z"},
            {"id":63,"workflow_id":"ci.yml","status":"waiting","created":"2026-01-01T00:08:00Z"}
        ]}"#,
    )
    .unwrap();

    let (rc, stdout, stderr) = run(
        &[
            ("FLEET_REPO", ""),
            ("FLEET_FORGE_API", api),
            ("FLEET_CI_WORKFLOW", "ci.yml"),
            ("FLEET_FORGE_TOKEN_CMD", tok_cmd),
            ("STUB_TOK", &tok),
            ("FLEET_NOW", "1767226200"),
        ],
        &["ci"],
    );
    assert_eq!(rc, 0, "stderr: {stderr}");
    assert!(stderr.is_empty(), "stderr: {stderr}");
    assert_eq!(
        stdout,
        format!(
            "last ci.yml success: {sha} 125s at 2026-01-01T00:03:05Z\n\
             ci.yml cancelled since then: 2\n\
             waiting per workflow: build.yml=2 ci.yml=1 deploy.yml=1\n\
             oldest waiting: build.yml run 62 age 300s\n"
        )
    );

    let argv = fs::read_to_string(&stub.argv_log).unwrap();
    assert!(argv.contains("page=1&limit=1"), "{argv}");
    assert!(argv.contains("page=1&limit=30"), "{argv}");
    assert!(argv.contains("page=1&limit=100"), "{argv}");
    assert!(argv.contains("-K -"), "{argv}");
    assert!(!argv.contains(&tok), "token leaked into argv: {argv}");
    let stdin = fs::read_to_string(&stub.stdin_log).unwrap();
    assert!(
        stdin.contains(&format!("header = \"Authorization: token {tok}\"")),
        "{stdin}"
    );

    // Empty runs output.
    for name in ["success.json", "cancelled.json", "waiting.json"] {
        fs::write(stub.data.join(name), r#"{"workflow_runs":[]}"#).unwrap();
    }
    let (rc, stdout, stderr) = run(
        &[
            ("FLEET_REPO", ""),
            ("FLEET_FORGE_API", api),
            ("FLEET_CI_WORKFLOW", "ci.yml"),
        ],
        &["ci"],
    );
    assert_eq!(rc, 0, "stderr: {stderr}");
    assert!(stderr.is_empty(), "stderr: {stderr}");
    assert_eq!(
        stdout,
        "last ci.yml success: none\n\
         ci.yml cancelled since then: 0\n\
         waiting per workflow: none\n\
         oldest waiting: none\n"
    );

    // Failing curl exits 1 with exact message.
    let (rc, stdout, stderr) = run(
        &[
            ("FLEET_FORGE_API", api),
            ("FLEET_CI_WORKFLOW", "ci.yml"),
            ("STUB_CURL_FAIL", "1"),
        ],
        &["ci"],
    );
    assert_eq!(rc, 1);
    assert!(stdout.is_empty(), "stdout: {stdout}");
    assert!(stderr.contains("ci: runs API unreadable"), "{stderr}");
}

fn fixture_chain(name: &str) -> (PathBuf, String, String, String) {
    let tmp = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    g(&tmp, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
    g(&tmp, &["clone", "-q", "origin.git", "work"]);
    let work = tmp.join("work");
    g(&work, &["commit", "-q", "--allow-empty", "-m", "older"]);
    let older = g(&work, &["rev-parse", "HEAD"]);
    g(&work, &["commit", "-q", "--allow-empty", "-m", "target"]);
    let target = g(&work, &["rev-parse", "HEAD"]);
    g(&work, &["commit", "-q", "--allow-empty", "-m", "newer"]);
    let newer = g(&work, &["rev-parse", "HEAD"]);
    g(&work, &["push", "-q", "origin", "HEAD:main"]);
    g(&tmp, &["clone", "-q", "origin.git", "repo"]);
    (tmp, older, target, newer)
}

#[test]
fn fleet_wait_ci_green() {
    let (tmp, older, target, newer) = fixture_chain("wait-ci-green");
    let stub = StubCurl::install(&tmp);
    let api = "https://forge.example.org/api/v1/repos/example/infra";
    let run =
        |env: &[(&str, &str)], args: &[&str]| stub.run(env!("CARGO_BIN_EXE_fleet-wait"), env, args);

    // Missing settings and invalid args exit 2.
    assert_eq!(
        run(
            &[
                ("FLEET_REPO", ""),
                ("FLEET_FORGE_API", api),
                ("FLEET_CI_WORKFLOW", "ci.yml"),
            ],
            &["ci-green"],
        )
        .0,
        2
    );
    assert_eq!(run(&[("FLEET_CI_WORKFLOW", "ci.yml")], &["ci-green"]).0, 2);
    assert_eq!(run(&[("FLEET_FORGE_API", api)], &["ci-green"]).0, 2);
    let base_env = [("FLEET_FORGE_API", api), ("FLEET_CI_WORKFLOW", "ci.yml")];
    assert_eq!(run(&base_env, &["ci-green", "--after"]).0, 2);
    assert_eq!(run(&base_env, &["ci-green", "--after", "abc123"]).0, 2);
    assert_eq!(
        run(
            &base_env,
            &[
                "ci-green",
                "--after",
                "0123456789012345678901234567890123456789",
            ],
        )
        .0,
        2
    );
    assert_eq!(run(&base_env, &["ci-green", "--bogus"]).0, 2);

    // Bare ci-green succeeds on latest success run and uses page=1&limit=10.
    fs::write(
        stub.data.join("success.json"),
        format!(
            r#"{{"workflow_runs":[{{"id":80,"workflow_id":"ci.yml","status":"success","commit_sha":"{newer}"}}]}}"#
        ),
    )
    .unwrap();
    let (rc, stdout, stderr) = run(&base_env, &["ci-green"]);
    assert_eq!(rc, 0, "stderr: {stderr}");
    assert_eq!(stdout, format!("ci-green: ci.yml succeeded on {newer}\n"));
    let argv = fs::read_to_string(&stub.argv_log).unwrap();
    assert!(argv.contains("page=1&limit=10"), "{argv}");

    // ci-green --after <target> succeeds when <newer> contains <target>.
    let (rc, stdout, stderr) = run(&base_env, &["ci-green", "--after", &target]);
    assert_eq!(rc, 0, "stderr: {stderr}");
    assert_eq!(
        stdout,
        format!("ci-green: ci.yml succeeded on {newer} (contains {target})\n")
    );

    // ci-green --after <target> times out when only <older> succeeded.
    fs::write(
        stub.data.join("success.json"),
        format!(
            r#"{{"workflow_runs":[{{"id":70,"workflow_id":"ci.yml","status":"success","commit_sha":"{older}"}}]}}"#
        ),
    )
    .unwrap();
    let (rc, stdout, _stderr) = run(
        &base_env,
        &["--timeout", "0", "ci-green", "--after", &target],
    );
    assert_eq!(rc, 1);
    assert!(stdout.is_empty(), "stdout: {stdout}");
}

#[test]
fn cida_wait_ci_and_ci_green_match_fleet_wait() {
    let (tmp, _older, target, newer) = fixture_chain("cida-wait-ci");
    let stub = StubCurl::install(&tmp);
    let api = "https://forge.example.org/api/v1/repos/example/infra";
    fs::write(
        stub.data.join("success.json"),
        format!(
            r#"{{"workflow_runs":[{{"id":90,"workflow_id":"ci.yml","status":"success","commit_sha":"{newer}","created":"2026-01-01T00:00:00Z","started":"2026-01-01T00:01:00Z","stopped":"2026-01-01T00:02:00Z"}}]}}"#
        ),
    )
    .unwrap();
    fs::write(stub.data.join("cancelled.json"), r#"{"workflow_runs":[]}"#).unwrap();
    fs::write(stub.data.join("waiting.json"), r#"{"workflow_runs":[]}"#).unwrap();
    let env = [
        ("FLEET_FORGE_API", api),
        ("FLEET_CI_WORKFLOW", "ci.yml"),
        ("FLEET_NOW", "1767226200"),
    ];
    let (rc_fw, out_fw, err_fw) = stub.run(env!("CARGO_BIN_EXE_fleet-wait"), &env, &["ci"]);
    let (rc_c, out_c, err_c) = stub.run(env!("CARGO_BIN_EXE_cida"), &env, &["wait", "ci"]);
    assert_eq!(rc_fw, 0, "{err_fw}");
    assert_eq!(rc_c, 0, "{err_c}");
    assert_eq!(out_c, out_fw);

    let (rc_fw, out_fw, err_fw) = stub.run(
        env!("CARGO_BIN_EXE_fleet-wait"),
        &env,
        &["ci-green", "--after", &target],
    );
    let (rc_c, out_c, err_c) = stub.run(
        env!("CARGO_BIN_EXE_cida"),
        &env,
        &["wait", "ci-green", "--after", &target],
    );
    assert_eq!(rc_fw, 0, "{err_fw}");
    assert_eq!(rc_c, 0, "{err_c}");
    assert_eq!(out_c, out_fw);
}
