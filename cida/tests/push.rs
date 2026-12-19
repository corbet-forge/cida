//! The cases of the old `queue-push.test.sh`, against the new program: a bare repository with hooks stands for the forge; per push attempt
//! its plan says what happens to that push: `ok`, `hangup` (applied, then the connection dies before any response byte), `reject` (never
//! arrives) or `foreign` (another writer moves the ref to a different commit, the push is refused). Plus the guards the old test lacked.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@invalid")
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

fn git_ok(dir: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

struct Forge {
    tmp: PathBuf,
    origin: PathBuf,
    work: PathBuf,
    base: String,
    tip: String,
    foreign: String,
}

const REF: &str = "refs/heads/queue/lane/topic";

impl Forge {
    fn new(name: &str) -> Forge {
        let tmp = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let origin = tmp.join("origin.git");
        let work = tmp.join("w");
        fs::create_dir_all(&work).unwrap();
        git(&tmp, &["init", "-q", "--bare", "origin.git"]);
        git(&work, &["init", "-q"]);
        git(&work, &["commit", "-q", "--allow-empty", "-m", "base"]);
        let base = git(&work, &["rev-parse", "HEAD"]);
        git(&work, &["commit", "-q", "--allow-empty", "-m", "tip"]);
        let tip = git(&work, &["rev-parse", "HEAD"]);
        git(&work, &["commit", "-q", "--allow-empty", "-m", "foreign"]);
        let foreign = git(&work, &["rev-parse", "HEAD"]);
        git(&work, &["reset", "-q", "--hard", &tip]);
        git(
            &work,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        // its object is in the forge, so a "foreign" push can point the queue ref at it
        git(
            &work,
            &[
                "push",
                "-q",
                "origin",
                &format!("{foreign}:refs/heads/other-writer"),
            ],
        );
        let t = tmp.display();
        let pre = format!(
            "#!/bin/sh\nn=$(( $(cat \"{t}/count\" 2>/dev/null || echo 0) + 1 )); echo \"$n\" >\"{t}/count\"\ncase \"$(sed -n \"${{n}}p\" \"{t}/plan\")\" in\n  hangup) touch \"{t}/armed\" ;;\n  reject) echo \"refused (plan)\" >&2; exit 1 ;;\n  foreign) env -u GIT_QUARANTINE_PATH -u GIT_OBJECT_DIRECTORY -u GIT_ALTERNATE_OBJECT_DIRECTORIES git update-ref \"{REF}\" \"{foreign}\"; echo \"another writer was first (plan)\" >&2; exit 1 ;;\nesac\nexit 0\n"
        );
        let tx = format!("#!/bin/sh\nif [ \"$1\" = committed ] && [ -e \"{t}/armed\" ]; then rm -f \"{t}/armed\"; kill -9 $PPID; fi\nexit 0\n");
        for (name, body) in [("pre-receive", pre), ("reference-transaction", tx)] {
            let p = origin.join("hooks").join(name);
            fs::write(&p, body).unwrap();
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }
        Forge {
            tmp,
            origin,
            work,
            base,
            tip,
            foreign,
        }
    }

    fn held(&self) -> String {
        let out = Command::new("git")
            .current_dir(&self.origin)
            .args(["rev-parse", "-q", "--verify", REF])
            .output()
            .unwrap();
        if out.status.success() {
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        } else {
            "absent".to_string()
        }
    }

    fn pushes(&self) -> u32 {
        fs::read_to_string(self.tmp.join("count"))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    }

    fn reset_ref(&self, to: Option<&str>) {
        let _ = Command::new("git")
            .current_dir(&self.origin)
            .args(["update-ref", "-d", REF])
            .output();
        if let Some(sha) = to {
            git(
                &self.work,
                &["push", "-q", "origin", &format!("{sha}:{REF}")],
            );
        }
    }

    /// Runs `cida push lane topic <tip>` under a plan of one line per push attempt.
    fn run(&self, plan: &[&str]) -> (i32, String) {
        fs::write(
            self.tmp.join("plan"),
            plan.iter().map(|l| format!("{l}\n")).collect::<String>(),
        )
        .unwrap();
        let _ = fs::remove_file(self.tmp.join("count"));
        let _ = fs::remove_file(self.tmp.join("armed"));
        self.cida(&["push", "lane", "topic", &self.tip])
    }

    fn cida(&self, args: &[&str]) -> (i32, String) {
        let out: Output = Command::new(env!("CARGO_BIN_EXE_cida"))
            .current_dir(&self.work)
            .args(args)
            .env("QUEUE_PUSH_BACKOFF", "0")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        (out.status.code().unwrap_or(-1), text)
    }
}

#[test]
fn a_push_error_is_verified_against_what_the_forge_holds() {
    let f = Forge::new("push-plans");

    f.reset_ref(None);
    let (rc, out) = f.run(&["ok"]);
    assert!(
        rc == 0 && f.held() == f.tip && f.pushes() == 1,
        "clean push: {rc} {} {}: {out}",
        f.held(),
        f.pushes()
    );
    assert!(out.contains(&format!(
        "queue-push: {} is queued as queue/lane/topic",
        f.tip
    )));

    // O185: the push was applied, the connection died before any response byte
    f.reset_ref(None);
    let (rc, out) = f.run(&["hangup"]);
    assert!(
        rc == 0 && f.held() == f.tip && f.pushes() == 1,
        "hangup: {rc} {} {}: {out}",
        f.held(),
        f.pushes()
    );
    assert!(
        out.contains("the push landed") && out.contains("is queued as"),
        "{out}"
    );
    f.reset_ref(Some(&f.base));
    let (rc, out) = f.run(&["hangup"]);
    assert!(
        rc == 0 && f.held() == f.tip && f.pushes() == 1,
        "hangup over an old ref: {rc} {}: {out}",
        f.held()
    );

    // the push never arrived: the ref is unchanged, one retry lands it
    f.reset_ref(None);
    let (rc, out) = f.run(&["reject", "ok"]);
    assert!(
        rc == 0 && f.held() == f.tip && f.pushes() == 2 && out.contains("retrying once"),
        "retry: {rc} {}: {out}",
        f.held()
    );
    f.reset_ref(Some(&f.base));
    let (rc, out) = f.run(&["reject", "ok"]);
    assert!(
        rc == 0 && f.held() == f.tip && f.pushes() == 2,
        "retry over an old ref: {rc} {}: {out}",
        f.held()
    );

    // a second failure with the ref unchanged is a real error, and there is no third push
    f.reset_ref(Some(&f.base));
    let (rc, out) = f.run(&["reject", "reject", "ok"]);
    assert!(
        rc != 0 && f.held() == f.base && f.pushes() == 2 && out.contains("failed twice"),
        "two failures: {rc} {}: {out}",
        f.held()
    );

    // the forge holds neither the pushed sha nor the old value: a real error, no retry
    f.reset_ref(Some(&f.base));
    let (rc, out) = f.run(&["foreign", "ok"]);
    assert!(
        rc != 0 && f.held() == f.foreign && f.pushes() == 1 && out.contains("a real error"),
        "foreign value: {rc} {}: {out}",
        f.held()
    );

    // the forge cannot be asked at all: neither a success nor a retry can be claimed
    git(
        &f.work,
        &[
            "remote",
            "set-url",
            "origin",
            f.tmp.join("no-such-forge.git").to_str().unwrap(),
        ],
    );
    let (rc, out) = f.cida(&["push", "lane", "topic", &f.tip]);
    assert!(
        rc != 0 && out.contains("the outcome is unknown"),
        "unreachable forge: {rc}: {out}"
    );

    // a ref with nothing ahead of origin/main is refused before any push
    git(&f.work, &["update-ref", "refs/remotes/origin/main", &f.tip]);
    let (rc, out) = f.cida(&["push", "lane", "topic", &f.tip]);
    assert!(
        rc == 2 && out.contains("no commit ahead of origin/main"),
        "empty ref: {rc}: {out}"
    );

    // a rebase in progress is refused
    git(
        &f.work,
        &["update-ref", "refs/remotes/origin/main", &f.base],
    );
    fs::create_dir_all(f.work.join(".git/rebase-merge")).unwrap();
    let (rc, out) = f.cida(&["push", "lane", "topic", &f.tip]);
    fs::remove_dir(f.work.join(".git/rebase-merge")).unwrap();
    assert!(
        rc == 2 && out.contains("rebase is still in progress"),
        "rebase: {rc}: {out}"
    );
}

#[test]
fn bad_words_and_unknown_revisions_are_refused() {
    let f = Forge::new("push-refusals");
    let (rc, out) = f.cida(&["push", "-lane", "topic"]);
    assert!(
        rc == 2 && out.contains("lane and topic are [A-Za-z0-9._-] words"),
        "{rc}: {out}"
    );
    let (rc, out) = f.cida(&["push", "lane", "to pic"]);
    assert!(rc == 2 && out.contains("lane and topic are"), "{rc}: {out}");
    let (rc, _) = f.cida(&["push", "lane", "topic", "no-such-revision"]);
    assert_ne!(rc, 0);
    assert_eq!(f.held(), "absent");
    let (rc, out) = f.cida(&["push", "lane"]);
    assert!(rc == 2 && out.contains("usage"), "{rc}: {out}");
}

/// `main-push` pushes the same ref and, with `--wait`, looks at origin/main and queue-rejected/<lane>/<topic>.
#[test]
fn main_push_waits_for_the_landing_or_the_rejection() {
    let f = Forge::new("main-push");
    git(
        &f.work,
        &[
            "push",
            "-q",
            "origin",
            &format!("{}:refs/heads/main", f.base),
        ],
    );
    git(&f.work, &["fetch", "-q", "origin"]);
    let hook = f.origin.join("hooks/post-receive");
    use std::os::unix::fs::PermissionsExt;
    let write_hook = |body: &str| {
        fs::write(&hook, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    };
    // the lander: the queue ref is merged into main (here a fast-forward) and deleted
    write_hook(&format!("git update-ref refs/heads/main {}", f.tip));
    let _ = fs::write(f.tmp.join("plan"), "ok\n");
    let (rc, out) = f.cida(&["main-push", &f.tip, "lane", "topic", "--wait", "5"]);
    assert!(
        rc == 0 && out.contains(&format!("queue-main-push: {} is part of main", f.tip)),
        "landed: {rc}: {out}"
    );
    assert!(
        out.contains("is queued as queue/lane/topic"),
        "the queue-push line goes to stderr: {out}"
    );
    // no wait: fire and forget
    git(&f.work, &["update-ref", "-d", "refs/remotes/origin/main"]);
    let _ = Command::new("git")
        .current_dir(&f.origin)
        .args(["update-ref", "refs/heads/main", &f.base])
        .output();
    f.reset_ref(None);
    write_hook("true");
    let (rc, _) = f.cida(&["main-push", &f.tip, "lane", "topic"]);
    assert_eq!(rc, 0);
    // the queue rejects: the commit is the tip of queue-rejected/lane/topic
    f.reset_ref(None);
    write_hook(&format!(
        "git update-ref refs/heads/queue-rejected/lane/topic {}",
        f.tip
    ));
    let (rc, out) = f.cida(&["main-push", &f.tip, "lane", "topic", "--wait", "5"]);
    assert!(
        rc == 1 && out.contains("was rejected by the queue (queue-rejected/lane/topic"),
        "rejected: {rc}: {out}"
    );
    assert!(git_ok(
        &f.work,
        &[
            "rev-parse",
            "-q",
            "--verify",
            "refs/remotes/origin/queue-rejected/lane/topic"
        ]
    ));
    // a bad --wait
    let (rc, out) = f.cida(&["main-push", &f.tip, "lane", "topic", "--wait", "soon"]);
    assert!(
        rc == 2 && out.contains("--wait needs seconds"),
        "{rc}: {out}"
    );
}

#[test]
fn a_hung_fetch_ends_the_wait_with_a_failure() {
    let f = Forge::new("main-push-hung");
    git(
        &f.work,
        &[
            "push",
            "-q",
            "origin",
            &format!("{}:refs/heads/main", f.base),
        ],
    );
    let _ = fs::write(f.tmp.join("plan"), "ok\n");
    // a git that hangs in every fetch
    let real = String::from_utf8(
        Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let bin = f.tmp.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let stub = bin.join("git");
    fs::write(
        &stub,
        format!("#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = fetch ] && exec sleep 60; done\nexec {} \"$@\"\n", real.trim()),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    let started = std::time::Instant::now();
    let out = Command::new(env!("CARGO_BIN_EXE_cida"))
        .current_dir(&f.work)
        .args(["main-push", &f.tip, "lane", "topic", "--wait", "2"])
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
        )
        .env("QUEUE_PUSH_BACKOFF", "0")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(
        text.contains("git fetch did not finish within the wait of 2s"),
        "{text}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "the wait ended with the fetch: {:?}",
        started.elapsed()
    );
}
