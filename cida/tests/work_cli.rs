//! `cida work`: a workspace is opened and closed by the same hand, against a local
//! repository made by the test as its remote.

#[path = "../../testsupport/folders.rs"]
mod testsupport;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};
use std::time::{Duration, SystemTime};

const CIDA: &str = env!("CARGO_BIN_EXE_cida");
const ME: &str = "me@testhost.invalid";

struct Rig {
    root: PathBuf,
    ws: PathBuf,
    origin: PathBuf,
    /// Another clone of origin, which moves main on.
    seed: PathBuf,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn code(out: Output, expected: i32) -> String {
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(expected), "{stdout}{stderr}");
    stdout + &stderr
}

/// Every file below `dir` with its content.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(snapshot(&path));
        } else {
            files.insert(path.clone(), fs::read(&path).unwrap());
        }
    }
    files
}

impl Rig {
    fn new(tag: &str) -> Rig {
        let name = format!("cida-work-{}-{tag}", std::process::id());
        let root = std::env::temp_dir().join(name);
        testsupport::gone_with_the_test(&root);
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        fs::write(
            root.join("gitconfig"),
            "[user]\nname = test\nemail = test@example.invalid\n[init]\ndefaultBranch = main\n\
             [commit]\ngpgsign = false\n",
        )
        .unwrap();
        let rig = Rig {
            ws: root.join("workspaces"),
            origin: root.join("origin.git"),
            seed: root.join("seed"),
            root,
        };
        rig.git(&rig.root, "init -q --bare origin.git");
        rig.git(&rig.root, "clone -q origin.git seed");
        let lines: String = (1..=20).map(|i| format!("L{i}\n")).collect();
        rig.commit(&rig.seed, "a.txt", &lines);
        rig.git(&rig.seed, "push -q origin HEAD:main");
        rig
    }

    fn command(&self, program: &str, dir: &Path) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", self.root.join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("CIDA_OWNER", ME)
            .env_remove("CIDA_WORKSPACES");
        command
    }

    /// Run git; the words of `args` hold no spaces.
    fn git(&self, dir: &Path, args: &str) -> String {
        let out = self.command("git", dir).args(args.split(' ')).output();
        code(out.unwrap(), 0).trim().to_string()
    }

    fn commit(&self, dir: &Path, file: &str, content: &str) -> String {
        fs::write(dir.join(file), content).unwrap();
        self.git(dir, "add -A");
        // The folder's name keeps equal changes in two clones from being one commit.
        let by = dir.file_name().unwrap().to_string_lossy();
        self.git(dir, &format!("commit -qm {file}-in-{by}"));
        self.git(dir, "rev-parse HEAD")
    }

    /// Change one line of `a.txt` and commit it.
    fn edit(&self, dir: &Path, line: usize, to: &str) {
        let old = fs::read_to_string(dir.join("a.txt")).unwrap();
        let new = old.replace(&format!("L{line}\n"), &format!("{to}\n"));
        self.commit(dir, "a.txt", &new);
    }

    fn work_in(&self, cwd: &Path, args: &[&str], path: Option<&Path>) -> Output {
        let mut command = self.command(CIDA, cwd);
        if let Some(bin) = path {
            let old = std::env::var("PATH").unwrap();
            command.env("PATH", format!("{}:{old}", bin.display()));
        }
        command.arg("work").arg("--root").arg(&self.ws).args(args);
        command.output().unwrap()
    }

    fn work(&self, args: &[&str]) -> Output {
        self.work_in(&self.root, args, None)
    }

    fn open(&self, name: &str) -> PathBuf {
        let origin = self.origin.to_str().unwrap();
        let out = self.work(&["open", origin, "--name", name, "--task", "a task"]);
        PathBuf::from(code(out, 0).trim())
    }

    fn log(&self) -> String {
        fs::read_to_string(self.ws.join("closed.log")).unwrap_or_default()
    }

    /// The names in the workspace root, without the lock and the log.
    fn names(&self) -> Vec<String> {
        let entries = fs::read_dir(&self.ws).unwrap();
        let mut names: Vec<String> = entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name != ".lock" && name != "closed.log")
            .collect();
        names.sort();
        names
    }

    /// A `git` that runs `script` first, with `$sub` the subcommand, `$dir` the folder
    /// of `-C` and `$real` the real git.
    fn stub(&self, script: &str) -> PathBuf {
        let path = std::env::var_os("PATH").unwrap();
        let real = std::env::split_paths(&path)
            .map(|dir| dir.join("git"))
            .find(|git| git.is_file())
            .unwrap();
        let bin = self.root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let body = format!(
            "#!/bin/sh\nreal={}\nsub= dir= skip=\nfor a in \"$@\"; do\n\
             if [ -n \"$skip\" ]; then [ $skip = -C ] && dir=$a; skip=; continue; fi\n\
             case $a in -C|-c) skip=$a;; -*) ;; *) sub=$a; break;; esac\ndone\n\
             {script}\nexec $real \"$@\"\n",
            real.display()
        );
        fs::write(bin.join("git"), body).unwrap();
        fs::set_permissions(bin.join("git"), fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }
}

#[test]
fn landed_work_closes_and_is_logged() {
    let rig = Rig::new("landed");
    // The root is reached through a symlink.
    fs::create_dir(rig.root.join("real")).unwrap();
    symlink(rig.root.join("real"), &rig.ws).unwrap();
    let src = rig.open("anc");
    let tip = rig.commit(&src, "b.txt", "b\n");
    rig.git(&src, "push -q origin HEAD:main");
    code(
        rig.work_in(&src.canonicalize().unwrap(), &["close"], None),
        0,
    );
    assert!(rig.names().is_empty());
    let log = rig.log();
    assert!(
        log.contains("\tanc\t") && log.contains(&format!("{tip}\tlanded")),
        "{log}"
    );
}

#[test]
fn whatever_is_not_on_main_stays_open() {
    let rig = Rig::new("open");
    let src = rig.open("w");
    let refused = |expected: &str| {
        let said = code(rig.work(&["close", "w"]), 1);
        assert!(said.contains(expected), "{expected}: {said}");
        assert_eq!(rig.names(), ["w"]);
    };
    fs::write(src.join("a.txt"), "changed\n").unwrap();
    refused("a.txt");
    rig.git(&src, "stash push -q");
    refused("1 stash entries");
    rig.git(&src, "stash drop -q");
    fs::write(src.join("untracked.txt"), "x\n").unwrap();
    refused("untracked.txt");
    fs::remove_file(src.join("untracked.txt")).unwrap();

    rig.git(&src, "checkout -qb side");
    rig.commit(&src, "s.txt", "s\n");
    rig.git(&src, "checkout -q main");
    refused("refs/heads/side has 1 commits not on main");
    let listed = code(rig.work(&["list"]), 0);
    assert!(listed.contains("1 commits not on main"), "{listed}");
    rig.git(&src, "branch -qD side");
    rig.git(&src, "checkout -q --detach");
    rig.commit(&src, "h.txt", "h\n");
    refused("HEAD has 1 commits not on main");
    rig.git(&src, "checkout -qf main");

    let away = rig.root.join("away.git");
    fs::rename(&rig.origin, &away).unwrap();
    code(rig.work(&["close", "w"]), 75);
    assert_eq!(rig.names(), ["w"]);
    fs::rename(&away, &rig.origin).unwrap();
    // The clone's own remote plays no part.
    rig.git(&src, "remote set-url origin ../gone.git");
    fs::write(src.join(".git/info/exclude"), "*.log\n").unwrap();
    fs::write(src.join("x.log"), "ignored\n").unwrap();
    code(rig.work(&["close", "w"]), 0);
}

/// A second repository, with the same history as origin.
fn second(rig: &Rig) -> String {
    rig.git(&rig.root, "clone -q --bare origin.git second.git");
    rig.root.join("second.git").display().to_string()
}

#[test]
fn one_clone_with_work_keeps_the_whole_workspace() {
    let rig = Rig::new("clones");
    let origin = rig.origin.to_str().unwrap();
    let other = second(&rig);
    let printed = code(rig.work(&["open", origin, &other, "--name", "w"]), 0);
    let src = rig.ws.join("w/src");
    let expected = format!("{0}/origin\n{0}/second\n", src.display());
    assert_eq!(printed, expected);
    // The same base name again gets its own folder.
    let added = code(rig.work(&["add", &other, "--in", "w"]), 0);
    assert_eq!(added.trim(), src.join("second-2").display().to_string());
    rig.commit(&src.join("second"), "x.txt", "only here\n");
    // Its remote pointing at a place that has the commit proves nothing.
    rig.git(&rig.root, "init -q --bare staging.git");
    let staging = rig.root.join("staging.git");
    let remote = format!("remote set-url origin {}", staging.display());
    rig.git(&src.join("second"), &remote);
    rig.git(&src.join("second"), "push -q origin HEAD:main");
    let said = code(rig.work(&["close", "w"]), 1);
    assert!(
        said.contains("second: refs/heads/main has 1 commits"),
        "{said}"
    );
    assert!(!said.contains("origin: "), "{said}");
    // Each clone is asked about on the repository it came from.
    rig.git(&src.join("second"), &format!("push -q {other} HEAD:main"));
    fs::create_dir(src.join("stray")).unwrap();
    let said = code(rig.work(&["close", "w"]), 1);
    assert!(said.contains("holds src/stray, no clone"), "{said}");
    fs::remove_dir(src.join("stray")).unwrap();
    code(rig.work_in(&src.join("second"), &["close"], None), 0);
    assert_eq!(rig.log().lines().count(), 3);
}

#[test]
fn keep_must_be_empty() {
    let rig = Rig::new("keep");
    rig.open("w");
    fs::write(rig.ws.join("w/keep/run.log"), "a record\n").unwrap();
    stays_for(&rig, "keep/ is not empty");
}

/// A folder of build output, ignored by the clone.
fn build_output(src: &Path, name: &str) -> PathBuf {
    fs::write(src.join(".git/info/exclude"), "out*/\n").unwrap();
    let out = src.join(name);
    fs::create_dir(&out).unwrap();
    fs::write(out.join("CACHEDIR.TAG"), "tag\n").unwrap();
    out
}

struct Sleeper(Child);

impl Drop for Sleeper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn sleeper(cwd: &Path, target: Option<&Path>) -> Sleeper {
    let mut command = Command::new("sleep");
    command.arg("60").current_dir(cwd);
    if let Some(dir) = target {
        command.env("CARGO_TARGET_DIR", dir);
    }
    Sleeper(command.spawn().unwrap())
}

#[test]
fn drop_build_spares_what_a_process_uses() {
    let rig = Rig::new("drop");
    let src = rig.open("w");
    let idle = build_output(&src, "out-idle");
    let cwd = build_output(&src, "out-cwd");
    let named = build_output(&src, "out-named");
    // Ignored, but says nothing about being build output.
    fs::create_dir(src.join("out-plain")).unwrap();
    fs::write(src.join("out-plain/f"), "f\n").unwrap();
    fs::write(rig.ws.join("w/target/bin"), "bin\n").unwrap();
    let _inside = sleeper(&cwd, None);
    let _names = sleeper(&rig.root, Some(&named));
    let said = code(rig.work(&["drop-build", "w"]), 0);
    assert_eq!(said.matches("skipped").count(), 2, "{said}");
    assert!(!idle.exists() && cwd.exists() && named.exists(), "{said}");
    assert!(src.join("out-plain/f").exists());
    let target = rig.ws.join("w/target");
    assert!(target.is_dir() && !target.join("bin").exists());
}

#[test]
fn sweep_closes_what_is_on_main_and_lists_the_rest() {
    let rig = Rig::new("sweep");
    for name in ["busy", "done", "gone", "half", "kept", "work"] {
        rig.open(name);
    }
    let src = |name: &str| rig.ws.join(name).join("src/origin");
    rig.commit(&src("work"), "x.txt", "only here\n");
    let out = build_output(&src("work"), "out");
    fs::write(rig.ws.join("kept/keep/run.log"), "a record\n").unwrap();
    let _inside = sleeper(&src("busy"), None);
    fs::rename(rig.ws.join("half"), rig.ws.join(".closing-half")).unwrap();
    // Its repository is not there.
    let file = rig.ws.join("gone/work.json");
    let text = fs::read_to_string(&file).unwrap();
    fs::write(&file, text.replace("origin.git", "missing.git")).unwrap();

    let dry = code(rig.work(&["sweep", "--unused", "0s", "--dry-run"]), 75);
    let done = "done (me@testhost.invalid): forgotten: all on main, would be closed";
    assert!(dry.contains(done), "{dry}");
    assert!(dry.contains("would be dropped"), "{dry}");
    assert!(dry.contains("caught 3, "), "{dry}");
    assert!(rig.ws.join("done").is_dir() && rig.ws.join(".closing-half").is_dir());
    assert!(out.is_dir() && rig.log().is_empty());

    // Without --unused, and with a long one, build output stays.
    for args in [
        &["sweep", "--dry-run"][..],
        &["sweep", "--dry-run", "--unused", "1d"],
    ] {
        let said = code(rig.work(args), 75);
        assert!(!said.contains("build output"), "{said}");
    }
    code(rig.work(&["sweep", "--unused", "soon"]), 2);

    let json = rig.work(&["sweep", "--unused", "0s", "--json"]);
    assert_eq!(json.status.code(), Some(75));
    let all: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(all["caught"].as_array().unwrap().len(), 3, "{all}");
    assert_eq!(all["open_with_work"], 2, "{all}");
    assert!(all["freed"].as_u64().unwrap() > 0, "{all}");
    let open = all["open"].as_array().unwrap();
    let reasons: Vec<String> = open
        .iter()
        .map(|line| format!("{} {}", line["name"], line["reason"]))
        .collect();
    let reasons = reasons.join("\n");
    for expected in [
        "\"busy\" \"process ",
        "\"gone\" \"main cannot be fetched",
        "\"kept\" \"keep/",
        "\"work\" \"1 commits not on main",
    ] {
        assert!(reasons.contains(expected), "{expected}: {reasons}");
    }
    assert_eq!(rig.names(), ["busy", "gone", "kept", "work"]);
    assert!(!out.exists() && src("work").join("x.txt").exists());
}

/// Set every file below `dir`, and the workspace's opening, two days back.
fn two_days_old(workspace: &Path) {
    fn age(path: &Path, then: SystemTime) {
        if path.is_dir() {
            for entry in fs::read_dir(path).unwrap() {
                age(&entry.unwrap().path(), then);
            }
        }
        fs::File::open(path).unwrap().set_modified(then).unwrap();
    }
    let then = SystemTime::now() - Duration::from_secs(2 * 86400);
    let file = workspace.join("work.json");
    let mut work: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    let epoch = then.duration_since(SystemTime::UNIX_EPOCH).unwrap();
    work["opened_at_epoch"] = serde_json::json!(epoch.as_secs());
    fs::write(file, work.to_string()).unwrap();
    age(workspace, then);
}

#[test]
fn sweep_closes_only_what_is_old() {
    let rig = Rig::new("age");
    rig.open("fresh");
    rig.open("old");
    two_days_old(&rig.ws.join("old"));
    // Opened just now, though its files are old.
    rig.open("young");
    two_days_old(&rig.ws.join("young"));
    let file = rig.ws.join("young/work.json");
    let mut work: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    work["opened_at_epoch"] = serde_json::json!(4_000_000_000_u64);
    let before = fs::metadata(&file).unwrap().modified().unwrap();
    fs::write(&file, work.to_string()).unwrap();
    let handle = fs::File::open(&file).unwrap();
    handle.set_modified(before).unwrap();
    // Opened long ago, a note written today.
    rig.open("used");
    two_days_old(&rig.ws.join("used"));
    fs::write(rig.ws.join("used/tmp/note"), "today\n").unwrap();
    let said = code(rig.work(&["sweep"]), 0);
    assert_eq!(said.matches("all on main, not closed").count(), 4, "{said}");
    assert_eq!(rig.names(), ["fresh", "old", "used", "young"]);
    code(rig.work(&["sweep", "--unused", "1d"]), 0);
    assert_eq!(rig.names(), ["fresh", "used", "young"]);
}

#[test]
fn a_sweep_does_not_make_a_workspace_younger() {
    let rig = Rig::new("twice");
    let src = rig.open("w");
    rig.commit(&src, "x.txt", "not yet on main\n");
    build_output(&src, "out");
    two_days_old(&rig.ws.join("w"));
    let said = code(rig.work(&["sweep", "--unused", "1d"]), 0);
    assert!(
        said.contains("1 commits not on main") && said.contains("dropped"),
        "{said}"
    );
    // Main takes the commit; neither the sweep nor the push is use of the workspace.
    rig.git(&src, "push -q origin HEAD:main");
    code(rig.work(&["sweep", "--unused", "1d"]), 0);
    assert!(rig.names().is_empty());
}

#[test]
fn a_sweep_names_build_output_it_could_not_drop() {
    use std::os::unix::fs::PermissionsExt;
    let rig = Rig::new("stays");
    let src = rig.open("w");
    rig.commit(&src, "x.txt", "not yet on main\n");
    let out = build_output(&src, "out");
    let locked = out.join("locked");
    fs::create_dir(&locked).unwrap();
    fs::write(locked.join("f"), "x").unwrap();
    two_days_old(&rig.ws.join("w"));
    let mode = |mode| fs::set_permissions(&locked, fs::Permissions::from_mode(mode)).unwrap();
    mode(0o500);
    // Root deletes it all the same: nothing to see then.
    let root_deletes = fs::write(locked.join("probe"), "").is_ok();
    let said = code(rig.work(&["sweep", "--unused", "1d"]), 0);
    if !root_deletes {
        mode(0o700);
        assert!(
            said.contains("1 commits not on main; build output ") && said.contains("cannot delete"),
            "{said}"
        );
    }
}

#[test]
fn the_tags_of_origin_are_not_work() {
    let rig = Rig::new("tags");
    // An old release on a side branch, one tag of each kind.
    rig.git(&rig.seed, "checkout -qb old");
    rig.commit(&rig.seed, "r.txt", "release\n");
    rig.git(&rig.seed, "tag v1");
    rig.git(&rig.seed, "tag -a v2 -m v2");
    rig.git(&rig.seed, "push -q origin v1 v2");
    rig.open("w");
    let listed = code(rig.work(&["list"]), 0);
    assert!(listed.trim_end().ends_with("\tlanded"), "{listed}");
    code(rig.work(&["close", "w"]), 0);
    // The same name elsewhere, and a name origin does not have.
    let src = rig.open("w");
    rig.commit(&src, "mine.txt", "mine\n");
    rig.git(&src, "tag -f v1");
    rig.git(&src, "reset -q --hard origin/main");
    let said = code(rig.work(&["close", "w"]), 1);
    assert!(said.contains("refs/tags/v1 has 1 commits"), "{said}");
    rig.git(&src, "tag -f v3 v1");
    let said = code(rig.work(&["close", "w"]), 1);
    assert!(said.contains("refs/tags/v3 has"), "{said}");
    assert!(said.contains("refs/tags/v1 has"), "{said}");
    // No answer about the tags: later.
    let bin = rig.stub("[ $sub = ls-remote ] && { echo nonsense; exit 0; }");
    let said = code(rig.work_in(&rig.root, &["close", "w"], Some(&bin)), 75);
    assert!(said.contains("ls-remote: unreadable"), "{said}");
}

#[test]
fn a_sweep_looks_again_before_it_renames() {
    let rig = Rig::new("again");
    rig.open("w");
    two_days_old(&rig.ws.join("w"));
    // While the sweep judges: a note that no judgement would see.
    let note = rig.ws.join("w/tmp/note");
    let bin = rig.stub(&format!(
        "[ $sub = for-each-ref ] && echo here > {}",
        note.display()
    ));
    let sweep = ["sweep", "--unused", "1d"];
    let said = code(rig.work_in(&rig.root, &sweep, Some(&bin)), 0);
    assert!(said.contains("written while it was checked"), "{said}");
    assert!(note.is_file());
}

#[test]
fn a_sweep_leaves_alone_what_is_in_use() {
    let rig = Rig::new("inuse");
    rig.open("held");
    let src = rig.open("busy");
    let out = build_output(&src, "out");
    for name in ["held", "busy"] {
        two_days_old(&rig.ws.join(name));
    }
    let _inside = sleeper(&src, None);
    let lock = fs::File::open(rig.ws.join("held")).unwrap();
    lock.lock().unwrap();
    // Neither is fetched: a `git` that fails for it would be seen.
    let bin = rig.stub("[ $sub = fetch ] && exit 1");
    for args in [
        &["sweep", "--unused", "1d"][..],
        &["sweep", "--unused", "1d", "--dry-run"],
        &["sweep", "--dry-run"],
    ] {
        let said = code(rig.work_in(&rig.root, args, Some(&bin)), 0);
        assert!(said.contains("in use by another call"), "{said}");
        assert!(said.contains("runs inside"), "{said}");
    }
    assert!(out.is_dir());
    assert_eq!(rig.names(), ["busy", "held"]);
}

#[test]
fn a_sweep_leaves_alone_who_enters_while_it_checks() {
    let rig = Rig::new("enters");
    let src = rig.open("w");
    let out = build_output(&src, "out");
    two_days_old(&rig.ws.join("w"));
    // While the sweep judges, a process moves into tmp/.
    let pid = rig.root.join("pid");
    let bin = rig.stub(&format!(
        "if [ $sub = for-each-ref ] && [ ! -e {pid} ]; then\n\
         cd {tmp} && {{ sleep 30 >/dev/null 2>&1 </dev/null & echo $! > {pid}; }}; cd /\nfi",
        pid = pid.display(),
        tmp = rig.ws.join("w/tmp").display()
    ));
    let sweep = ["sweep", "--unused", "1d"];
    let said = rig.work_in(&rig.root, &sweep, Some(&bin));
    let inside = fs::read_to_string(&pid).unwrap();
    let _ = Command::new("kill").arg(inside.trim()).status();
    let said = code(said, 0);
    assert!(said.contains("runs inside"), "{said}");
    assert!(out.is_dir(), "{said}");
}

#[test]
fn a_failed_write_of_work_json_leaves_no_new_file() {
    let rig = Rig::new("failwrite");
    rig.open("w");
    // Nothing can be renamed over a folder that holds something.
    let file = rig.ws.join("w/work.json");
    let bin = rig.stub(&format!(
        "[ $sub = checkout ] && rm {0} && mkdir -p {0}/x",
        file.display()
    ));
    let origin = rig.origin.to_str().unwrap();
    let said = code(
        rig.work_in(&rig.root, &["add", origin, "--in", "w"], Some(&bin)),
        1,
    );
    assert!(said.contains("cannot write work.json"), "{said}");
    assert!(!rig.ws.join("w/.work.json.new").exists());
}

#[test]
fn work_json_is_not_written_through_a_symlink() {
    let rig = Rig::new("newjson");
    rig.open("w");
    let target = rig.root.join("precious");
    fs::write(&target, "keep\n").unwrap();
    symlink(&target, rig.ws.join("w/.work.json.new")).unwrap();
    let origin = rig.origin.to_str().unwrap();
    code(rig.work(&["add", origin, "--in", "w"]), 1);
    assert_eq!(fs::read_to_string(&target).unwrap(), "keep\n");
}

/// A workspace that stays open for `reason` and can still be given up.
fn stays_for(rig: &Rig, reason: &str) {
    let said = code(rig.work(&["close", "w"]), 1);
    assert!(said.contains(reason), "{reason}: {said}");
    let listed = code(rig.work(&["list"]), 0);
    assert!(listed.contains(reason), "{reason}: {listed}");
    code(rig.work(&["close", "w", "--give-up", "x"]), 0);
    assert!(rig.names().is_empty());
}

#[test]
fn a_linked_worktree_stays_open() {
    let rig = Rig::new("worktree");
    let src = rig.open("w");
    rig.git(&src, "worktree add -q --detach ../../tmp/other");
    rig.commit(
        &src.join("../../tmp/other"),
        "o.txt",
        "only on a detached HEAD\n",
    );
    stays_for(&rig, "has linked worktrees");
    let src = rig.open("w");
    rig.git(&src, "worktree add -q --detach ../../tmp/other");
    fs::remove_dir_all(src.join("../../tmp/other")).unwrap();
    stays_for(&rig, "has linked worktrees");
}

#[test]
fn submodules_stay_open() {
    let rig = Rig::new("modules");
    let src = rig.open("w");
    fs::create_dir_all(src.join(".git/modules/kept")).unwrap();
    stays_for(&rig, "has submodules");
    // A tracked gitlink on main, its own repository in its folder.
    let src = rig.open("w");
    rig.git(&src, "init -q inner");
    rig.commit(&src.join("inner"), "i.txt", "only here\n");
    rig.git(&src, "add inner");
    rig.git(&src, "commit -qm gitlink");
    rig.git(&src, "push -q origin HEAD:main");
    stays_for(&rig, "has submodules");
}

#[test]
fn files_hidden_from_git_status_stay_open() {
    let rig = Rig::new("hidden");
    for flag in ["--assume-unchanged", "--skip-worktree"] {
        let src = rig.open("w");
        rig.git(&src, &format!("update-index {flag} a.txt"));
        fs::write(src.join("a.txt"), "hidden edit\n").unwrap();
        assert_eq!(rig.git(&src, "status --porcelain"), "");
        stays_for(&rig, "has files hidden from git status");
    }
}

#[test]
fn a_file_beside_src_stays_open() {
    let rig = Rig::new("beside");
    rig.open("w");
    fs::write(rig.ws.join("w/notes.txt"), "mine\n").unwrap();
    stays_for(&rig, "holds notes.txt beside src/");
}

#[test]
fn a_clone_kept_elsewhere_is_refused() {
    let rig = Rig::new("common");
    let src = rig.open("w");
    rig.git(&rig.root, "clone -q origin.git victim");
    let victim = rig.root.join("victim");
    rig.commit(&rig.seed, "new.txt", "a fetch would see this\n");
    rig.git(&rig.seed, "push -q origin HEAD:main");
    let elsewhere = format!("{}\n", victim.join(".git").display());
    fs::write(src.join(".git/commondir"), elsewhere).unwrap();
    let before = snapshot(&victim);
    let said = code(rig.work(&["close", "w"]), 1);
    assert!(said.contains("not in its .git"), "{said}");
    assert_eq!(snapshot(&victim), before);
}

#[test]
fn a_commit_and_its_revert_stay_open() {
    let rig = Rig::new("revert");
    let src = rig.open("w");
    rig.git(&src, "checkout -qb parked");
    rig.commit(&src, "p.txt", "parked\n");
    rig.git(&src, "revert --no-edit HEAD");
    rig.git(&src, "checkout -q main");
    stays_for(&rig, "2 commits not on main");
}

#[test]
fn every_ref_counts() {
    let rig = Rig::new("refs");
    let src = rig.open("w");
    rig.commit(&src, "w.txt", "wip\n");
    rig.git(&src, "update-ref refs/wip/x HEAD");
    rig.git(&src, "reset -q --hard origin/main");
    stays_for(&rig, "1 commits not on main");
    let src = rig.open("w");
    rig.git(&src, "update-ref refs/stash HEAD");
    assert_eq!(rig.git(&src, "stash list"), "");
    stays_for(&rig, "stash");
    let src = rig.open("w");
    let blob = rig.git(&src, "rev-parse HEAD:a.txt");
    rig.git(&src, &format!("update-ref refs/tags/key {blob}"));
    rig.git(&src, &format!("update-ref refs/keep/note {blob}"));
    stays_for(&rig, "refs/keep/note names no commit");
    // A tag on a file that origin has too holds no work; one that only the clone has
    // counts like any ref.
    let blob = rig.git(&rig.seed, "rev-parse HEAD:a.txt");
    rig.git(&rig.seed, &format!("update-ref refs/tags/theirs {blob}"));
    rig.git(&rig.seed, "push -q origin refs/tags/theirs");
    rig.open("w");
    code(rig.work(&["close", "w"]), 0);
    let src = rig.open("w");
    rig.git(&src, &format!("update-ref refs/tags/key {blob}"));
    let said = code(rig.work(&["close", "w"]), 1);
    assert!(said.contains("refs/tags/key names no commit"), "{said}");
    assert!(!said.contains("theirs"), "{said}");
}

#[test]
fn a_merge_with_an_own_edit_stays_open() {
    let rig = Rig::new("merge");
    let src = rig.open("w");
    rig.git(&src, "checkout -qb feature");
    rig.commit(&src, "f.txt", "f\n");
    rig.git(&src, "push -q origin HEAD:feature");
    rig.git(&src, "checkout -q main");
    rig.git(&src, "merge -q --no-ff --no-commit feature");
    rig.commit(&src, "own.txt", "made in the merge commit\n");
    rig.git(&rig.seed, "fetch -q origin");
    rig.git(&rig.seed, "merge -q --no-ff origin/feature");
    rig.git(&rig.seed, "push -q origin HEAD:main");
    rig.git(&src, "fetch -q origin");
    rig.git(&src, "merge-base --is-ancestor HEAD^1 origin/main");
    rig.git(&src, "merge-base --is-ancestor HEAD^2 origin/main");
    let said = code(rig.work(&["close", "w"]), 1);
    assert!(
        said.contains("refs/heads/main has 1 commits not on main"),
        "{said}"
    );
    assert!(src.join("own.txt").exists());
}

#[test]
fn a_squash_of_two_commits_closes() {
    let rig = Rig::new("squash");
    let src = rig.open("w");
    rig.commit(&src, "one.txt", "one\n");
    rig.commit(&src, "two.txt", "two\n");
    fs::write(rig.seed.join("one.txt"), "one\n").unwrap();
    rig.commit(&rig.seed, "two.txt", "two\n");
    rig.git(&rig.seed, "push -q origin HEAD:main");
    code(rig.work(&["close", "w"]), 0);
}

#[test]
fn only_cherry_proves_a_rebased_commit_and_a_failing_cherry_keeps_it() {
    let rig = Rig::new("cherry");
    let src = rig.open("w");
    rig.edit(&src, 10, "B10");
    // The same change on main, then its neighbour changes: merging conflicts.
    rig.edit(&rig.seed, 10, "B10");
    rig.edit(&rig.seed, 11, "M11");
    rig.git(&rig.seed, "push -q origin HEAD:main");
    let bin = rig.stub("[ \"$sub\" = cherry ] && exit 1");
    let said = code(rig.work_in(&rig.root, &["close", "w"], Some(&bin)), 1);
    assert!(said.contains("git cherry: git failed"), "{said}");
    assert_eq!(rig.names(), ["w"]);
    code(rig.work(&["close", "w"]), 0);
}

#[test]
fn a_missing_src_git_never_reaches_the_repository_around_it() {
    let mut rig = Rig::new("nogit");
    let outer = rig.root.join("outer");
    rig.git(&rig.root, "clone -q origin.git outer");
    fs::write(outer.join(".git/info/exclude"), "ws/\n").unwrap();
    rig.ws = outer.join("ws");
    let src = rig.open("w");
    rig.commit(&rig.seed, "new.txt", "a fetch would see this\n");
    rig.git(&rig.seed, "push -q origin HEAD:main");
    fs::remove_dir_all(src.join(".git")).unwrap();
    let before = snapshot(&outer);
    for args in [&["close", "w"][..], &["close", "w", "--give-up", "x"]] {
        let said = code(rig.work(args), 1);
        assert!(
            said.contains("src/origin/.git is not a real directory"),
            "{said}"
        );
    }
    let listed = code(rig.work(&["list"]), 0);
    assert!(listed.contains("unreadable: src/origin/.git"), "{listed}");
    assert_eq!(snapshot(&outer), before);
}

#[test]
fn symlinks_in_the_place_of_folders_are_refused() {
    let rig = Rig::new("links");
    let src = rig.open("w");
    rig.git(&rig.root, "clone -q origin.git victim");
    let victim = rig.root.join("victim");
    rig.commit(&rig.seed, "new.txt", "a fetch would see this\n");
    rig.git(&rig.seed, "push -q origin HEAD:main");
    fs::remove_dir_all(src.join(".git")).unwrap();
    symlink(victim.join(".git"), src.join(".git")).unwrap();
    let before = snapshot(&victim);
    for args in [&["close", "w"][..], &["close", "w", "--give-up", "x"]] {
        let said = code(rig.work(args), 1);
        assert!(
            said.contains("src/origin/.git is not a real directory"),
            "{said}"
        );
    }
    code(rig.work(&["list"]), 0);
    assert_eq!(snapshot(&victim), before);
    // `src` and the workspace itself.
    fs::remove_dir_all(&src).unwrap();
    symlink(&victim, &src).unwrap();
    code(rig.work(&["close", "w", "--give-up", "x"]), 1);
    rig.open("moved");
    let target = rig.root.join("target");
    fs::rename(rig.ws.join("moved"), &target).unwrap();
    symlink(&target, rig.ws.join("link")).unwrap();
    code(rig.work(&["close", "link", "--give-up", "x"]), 1);
    assert_eq!(snapshot(&victim), before);
    assert!(target.join("src/origin/a.txt").is_file());
}

#[test]
fn give_up_closes_anything_and_follows_no_symlink() {
    let rig = Rig::new("giveup");
    let src = rig.open("w");
    rig.commit(&src, "d.txt", "unlanded\n");
    let outside = rig.root.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("keep.txt"), "keep\n").unwrap();
    symlink(&outside, src.join("link")).unwrap();
    code(rig.work(&["close", "w", "--give-up", "  "]), 2);
    code(rig.work(&["close", "w", "--give-up", "changed my mind"]), 0);
    assert!(rig.names().is_empty());
    assert!(
        rig.log().contains("\tgiven up: changed my mind"),
        "{}",
        rig.log()
    );
    assert!(outside.join("keep.txt").is_file());
}

/// The stub runs `cida work` while the outer call is in the middle of its own.
fn meanwhile(rig: &Rig, when: &str, then: &str) -> PathBuf {
    let inner = format!(
        "{CIDA} work --root {} open {} --name w",
        rig.ws.display(),
        rig.origin.display()
    );
    let give_up = format!(
        "{CIDA} work --root {} close w --give-up x",
        rig.ws.display()
    );
    let seen = rig.root.join("seen");
    let said = rig.root.join("inner");
    rig.stub(&format!(
        "if {when} && [ ! -e {seen} ]; then : > {seen}\n\
         {inner} >/dev/null 2>&1; echo $? >> {said}\n\
         {give_up} >/dev/null 2>&1; echo $? >> {said}\n{then}\nfi",
        seen = seen.display(),
        said = said.display()
    ))
}

#[test]
fn open_and_close_of_one_name_at_the_same_time_lose_nothing() {
    let rig = Rig::new("race");
    let src = rig.open("w");
    // At the second judgement: another open and close, then a commit.
    let commit = "echo late > $dir/late.txt; $real -C $dir add -A; $real -C $dir commit -qm late";
    let at_closing =
        "[ $sub = status ] && case $dir in *.closing-w/src/origin) true;; *) false;; esac";
    let bin = meanwhile(&rig, at_closing, commit);
    let said = code(rig.work_in(&rig.root, &["close", "w"], Some(&bin)), 1);
    assert!(said.contains("changed while it was closed"), "{said}");
    assert_eq!(
        fs::read_to_string(rig.root.join("inner")).unwrap(),
        "1\n1\n"
    );
    assert_eq!(rig.names(), ["w"]);
    assert_eq!(rig.git(&src, "log -1 --format=%s"), "late");
}

#[test]
fn a_name_being_opened_or_closed_is_taken() {
    let rig = Rig::new("taken");
    fs::create_dir_all(&rig.ws).unwrap();
    let held: Vec<fs::File> = [
        ".opening-origin-1",
        ".closing-origin-2",
        ".deleting-origin-3",
    ]
    .iter()
    .map(|name| {
        fs::create_dir(rig.ws.join(name)).unwrap();
        let lock = fs::File::open(rig.ws.join(name)).unwrap();
        lock.lock().unwrap();
        lock
    })
    .collect();
    let origin = rig.origin.to_str().unwrap();
    for name in ["origin-1", "origin-2", "origin-3"] {
        let said = code(rig.work(&["open", origin, "--name", name]), 1);
        assert!(said.contains("is already there"), "{said}");
    }
    let made = code(rig.work(&["open", origin]), 0);
    assert!(made.trim().ends_with("origin-4/src/origin"), "{made}");
    drop(held);
}

#[test]
fn leftovers_are_finished_by_the_next_call() {
    let rig = Rig::new("leftovers");
    let unlanded = rig.open("back");
    rig.commit(&unlanded, "x.txt", "work\n");
    let landed = rig.open("done");
    let tip = rig.commit(&landed, "y.txt", "work\n");
    rig.git(&landed, "push -q origin HEAD:main");
    for name in ["back", "done"] {
        fs::rename(rig.ws.join(name), rig.ws.join(format!(".closing-{name}"))).unwrap();
    }
    // A restored workspace was not finished: this close judges it.
    let said = code(rig.work(&["close", "back"]), 1);
    assert!(said.contains("1 commits not on main"), "{said}");
    assert!(!said.contains("already closed"), "{said}");
    assert_eq!(rig.names(), ["back"]);
    assert!(rig.log().contains("\tdone\t") && rig.log().contains(&tip));
    assert_eq!(rig.log().lines().count(), 1);
}

#[test]
fn a_closing_leftover_is_judged_on_a_fresh_main() {
    let rig = Rig::new("fresh");
    let src = rig.open("w");
    rig.commit(&src, "x.txt", "work\n");
    rig.git(&src, "push -q origin HEAD:main");
    let leave = || fs::rename(rig.ws.join("w"), rig.ws.join(".closing-w")).unwrap();
    // Main cannot be fetched.
    let away = rig.root.join("away.git");
    fs::rename(&rig.origin, &away).unwrap();
    leave();
    rig.work(&["close", "nothing"]);
    assert_eq!(rig.names(), ["w"]);
    fs::rename(&away, &rig.origin).unwrap();
    // Main was rewound: only the clone still thinks the commit is there.
    rig.git(&rig.seed, "push -qf origin HEAD:main");
    leave();
    rig.work(&["close", "nothing"]);
    assert_eq!(rig.names(), ["w"]);
}

#[test]
fn an_interrupted_delete_is_finished_unjudged() {
    let rig = Rig::new("nodelete");
    let mode = |dir: &Path, mode| fs::set_permissions(dir, fs::Permissions::from_mode(mode));
    for (name, args) in [
        ("a", &["close", "a"][..]),
        ("b", &["close", "b", "--give-up", "x"]),
    ] {
        rig.open(name);
        let locked = rig.ws.join(name).join("tmp/locked");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("f"), "f\n").unwrap();
        mode(&locked, 0o555).unwrap();
        code(rig.work(args), 1);
    }
    assert_eq!(rig.names(), [".deleting-a", ".deleting-b"]);
    assert_eq!(rig.log(), "", "deleted first, then logged");
    for name in rig.names() {
        let left = rig.ws.join(name);
        mode(&left.join("tmp/locked"), 0o755).unwrap();
        // As a kill in the middle of the delete leaves it.
        let _ = fs::remove_file(left.join("work.json"));
        let _ = fs::remove_dir_all(left.join("src/origin/.git"));
    }
    rig.work(&["close", "nothing"]);
    assert!(rig.names().is_empty());
    assert_eq!(rig.log().matches("\tdeleted later").count(), 2);
}

#[test]
fn the_log_and_the_lock_are_not_followed_through_symlinks() {
    let rig = Rig::new("control");
    rig.open("w");
    let target = rig.root.join("precious");
    fs::write(&target, "keep\n").unwrap();
    symlink(&target, rig.ws.join("closed.log")).unwrap();
    let said = code(rig.work(&["close", "w"]), 0);
    assert!(said.contains("not logged"), "{said}");
    fs::remove_file(rig.ws.join(".lock")).unwrap();
    symlink(&target, rig.ws.join(".lock")).unwrap();
    code(rig.work(&["open", rig.origin.to_str().unwrap()]), 1);
    assert_eq!(fs::read_to_string(&target).unwrap(), "keep\n");
}

#[test]
fn an_address_with_a_user_or_password_is_refused_and_never_repeated() {
    let rig = Rig::new("credentials");
    let workspace = rig.open("plain").parent().unwrap().to_owned();
    for url in [
        "https://someone:s3cretvalue@example.invalid/o/r.git",
        "https://s3cretvalue@example.invalid/o/r.git",
        "HTTP://s3cretvalue@example.invalid/o/r.git",
        "ssh://git:s3cretvalue@example.invalid/o/r.git",
        // also where the address would be refused for another reason
        "https://s3cretvalue@",
    ] {
        for args in [
            ["open", url, "--name", "other"].as_slice(),
            ["add", url, "--in", "plain"].as_slice(),
        ] {
            let out = rig.work(args);
            assert_eq!(out.status.code(), Some(2), "{url}");
            let said = text(&out.stdout) + &text(&out.stderr);
            assert!(said.contains("credential helper"), "{url}: {said}");
            assert!(!said.contains("s3cretvalue"), "{said}");
        }
    }
    assert_eq!(rig.names(), ["plain"]);
    let clones = fs::read_dir(workspace).unwrap().count();
    assert_eq!(clones, 1, "nothing was added");
    // An account name over ssh is no secret: git is asked, and fails for its own reason.
    let ssh = rig.work(&["open", "ssh://git@127.0.0.1:1/o/r.git", "--name", "ssh"]);
    assert_eq!(ssh.status.code(), Some(1), "{}", text(&ssh.stderr));
}

#[test]
fn names_urls_and_a_failed_open() {
    let rig = Rig::new("names");
    let origin = rig.origin.to_str().unwrap();
    let bad = [
        "../evil",
        "a..b",
        "a/b",
        "a\\b",
        "-evil",
        ".lock",
        "closed.log",
        "_x",
    ];
    for name in bad {
        code(rig.work(&["open", origin, "--name", name]), 2);
    }
    code(rig.work(&["open", ".."]), 2);
    // A relative path that is no folder here is refused before anything is made.
    for url in ["missing.git", "repos/missing.git"] {
        let said = code(rig.work(&["open", url]), 2);
        assert!(said.contains("neither a url nor a folder"), "{said}");
    }
    assert!(!rig.ws.exists());
    let origin_path = rig.root.join("missing.git").display().to_string();
    code(rig.work(&["open", &origin_path]), 1);
    assert!(rig.names().is_empty(), "a failed open leaves nothing");
    let made = code(rig.work(&["open", "./origin.git"]), 0);
    assert!(made.trim().ends_with("origin-1/src/origin"), "{made}");
    // Without `./` too.
    fs::create_dir(rig.root.join("repos")).unwrap();
    rig.git(&rig.root, "clone -q --bare origin.git repos/foo.git");
    code(rig.work(&["open", "repos/foo.git", "--name", "nested"]), 0);
    code(rig.work_in(&rig.ws, &["close", "nested"], None), 0);
    // Kept absolute, so it is found from anywhere.
    code(rig.work_in(&rig.ws, &["close", "origin-1"], None), 0);
}

#[test]
fn remind_is_one_line_about_the_five_oldest() {
    let rig = Rig::new("remind");
    assert_eq!(code(rig.work(&["remind", "--owner", ME]), 0), "");
    rig.open("w0");
    let one = code(rig.work(&["remind", "--owner", ME]), 0);
    assert!(one.contains("1 workspace open: w0"), "{one}");
    assert!(one.contains("; close with: cida work close w0"), "{one}");
    // Long names, and the older the later in the alphabet.
    let long = |i: i32| format!("w{i}{}", "x".repeat(80));
    for i in 0..7 {
        rig.open(&long(i));
        let file = rig.ws.join(long(i)).join("work.json");
        let mut work: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        work["opened_at_epoch"] = serde_json::json!(1_700_000_000 - i);
        fs::write(file, work.to_string()).unwrap();
    }
    code(rig.work(&["close", "w0"]), 0);
    let asked = rig.root.join("asked");
    let bin = rig.stub(&format!("echo $dir >> {}", asked.display()));
    let line = code(
        rig.work_in(&rig.root, &["remind", "--owner", ME], Some(&bin)),
        0,
    );
    let line = line.trim_end();
    assert!(line.chars().count() <= 300, "{line}");
    assert!(
        line.contains("7 workspaces open: w6x"),
        "oldest first: {line}"
    );
    assert!(
        line.contains("more); close with: cida work close <name>"),
        "{line}"
    );
    let asked = fs::read_to_string(asked).unwrap();
    // A git that does not answer in time costs the states, not the count.
    let hung = rig.stub("exec sleep 30");
    let blind = code(
        rig.work_in(&rig.root, &["remind", "--owner", ME], Some(&hung)),
        0,
    );
    assert!(blind.contains("7 workspaces open: w6x"), "{blind}");
    assert!(!blind.contains("(landed)"), "{blind}");
    // How many of the five are asked depends on the machine; never one behind them.
    assert!(asked.contains("/w6x"), "{asked}");
    assert!(
        !asked.contains("/w1x") && !asked.contains("/w0x"),
        "{asked}"
    );
    assert_eq!(
        code(rig.work(&["remind", "--owner", "other@x.invalid"]), 0),
        ""
    );
    assert_eq!(code(rig.work(&["remind", "--root"]), 0), "");
}
