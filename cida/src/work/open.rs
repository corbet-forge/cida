//! `open` and `add`: the clones of a workspace.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use super::folder::{self, Source, WorkJson, CLOSING, DELETING, OPENING};
use super::judge::{absolutize_text, Git, LONG};
use super::{close, default_owner, parse_args, resolve, usage_err};

/// A folder name `valid_name` accepts, or empty when the url's base names nothing usable.
fn repo_base_name(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    let url = url.strip_suffix(".git").unwrap_or(url);
    let last = url.rsplit(['/', ':']).next().unwrap_or_default();
    let keep = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    let edge = |c: char| !c.is_ascii_alphanumeric();
    let cleaned: String = last
        .trim_matches(edge)
        .chars()
        .map(|c| if keep(c) { c } else { '-' })
        .take(48)
        .collect();
    let name = cleaned.trim_end_matches(edge);
    let usable = folder::valid_name(name) || name == "closed.log";
    if usable {
        name.to_string()
    } else {
        String::new()
    }
}

/// A path, as git reads it: no `:` before the first `/`. Relative ones are relative to
/// the caller.
fn is_relative_path(url: &str) -> bool {
    !url.starts_with('/') && !url.split('/').next().unwrap_or_default().contains(':')
}

/// The repository as `work.json` keeps it: a path relative to the caller is made
/// absolute, for git runs inside the workspace.
fn source_of(url: &str) -> String {
    if is_relative_path(url) {
        absolutize_text(Path::new(url)).display().to_string()
    } else {
        url.to_string()
    }
}

fn check_url(command: &str, url: &str) -> Result<(), i32> {
    // Before the refusals that print the address.
    if carries_credentials(url) {
        let why = "the address carries a user or a password: leave it out and let git's credential helper \
                   supply it (the address is not repeated here)";
        return Err(usage_err(command, why));
    }
    if url.starts_with('-') || repo_base_name(url).is_empty() {
        let why = format!("'{url}' is not a git url with a repository name");
        return Err(usage_err(command, &why));
    }
    if is_relative_path(url) && !Path::new(url).is_dir() {
        let why = format!("'{url}' is neither a url nor a folder here");
        return Err(usage_err(command, &why));
    }
    Ok(())
}

/// Whether the address holds what would stay behind in `work.json` and the clone's config: for http(s) any user
/// part, for another `scheme://` a password. `git@host:path` and `ssh://git@host/path` name an account only.
fn carries_credentials(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let Some((user, _)) = authority.rsplit_once('@') else {
        return false;
    };
    let scheme = scheme.rsplit("::").next().unwrap_or_default();
    scheme.eq_ignore_ascii_case("https")
        || scheme.eq_ignore_ascii_case("http")
        || user.contains(':')
}

/// The clone's folder for this url, different from those of `clones`.
fn free_dir(url: &str, clones: &[Source]) -> String {
    let base = repo_base_name(url);
    let mut names = std::iter::once(base.clone()).chain((2u32..).map(|n| format!("{base}-{n}")));
    let free =
        |name: &String| folder::valid_name(name) && clones.iter().all(|clone| clone.dir != *name);
    names.find(free).unwrap_or_default()
}

/// Clone main of `url` into the new folder `workspace/at`.
fn clone_main(workspace: &Path, at: &str, url: &str) -> Result<Source, String> {
    let source = source_of(url);
    let clone = [
        "clone",
        "-q",
        "--branch",
        "main",
        "--no-checkout",
        "--",
        &source,
        at,
    ];
    Git::new(workspace, workspace, Instant::now() + LONG)
        .run(&clone)
        .map_err(|why| format!("cannot clone {source} (main): {why}"))?;
    let git = Git::new(&workspace.join(at), workspace, Instant::now() + LONG);
    git.run(&["checkout", "-q", "main"])?;
    Ok(Source {
        dir: String::new(),
        repository: source,
        base_commit: git.id("HEAD^{commit}")?,
    })
}

/// Take a free name and make `.opening-<name>`, all under the lock of the root.
fn claim(root: &Path, url: &str, explicit: Option<&str>) -> Result<(String, PathBuf), String> {
    let cannot = |e| format!("cannot write in {}: {e}", root.display());
    fs::create_dir_all(root).map_err(cannot)?;
    let _lock = folder::lock_root(root).map_err(cannot)?;
    let taken = |name: &str| {
        ["", OPENING, CLOSING, DELETING]
            .map(|prefix| root.join(format!("{prefix}{name}")))
            .into_iter()
            .find(|path| folder::lexists(path))
    };
    let name = match explicit {
        Some(name) => {
            if let Some(path) = taken(name) {
                return Err(format!(
                    "workspace '{name}' is already there: {}",
                    path.display()
                ));
            }
            name.to_string()
        }
        None => {
            let base = repo_base_name(url);
            let mut names = (1u32..).map(|n| format!("{base}-{n}"));
            names.find(|name| taken(name).is_none()).unwrap_or_default()
        }
    };
    let opening = root.join(format!("{OPENING}{name}"));
    fs::create_dir(&opening).map_err(cannot)?;
    Ok((name, opening))
}

/// Everything of a new workspace, in `dir`.
fn build(dir: &Path, urls: &[String]) -> Result<Vec<Source>, String> {
    for sub in ["src", "tmp", "target", "keep"] {
        fs::create_dir(dir.join(sub)).map_err(|e| format!("cannot make {sub}/: {e}"))?;
    }
    let mut clones: Vec<Source> = Vec::new();
    for url in urls {
        let name = free_dir(url, &clones);
        let clone = clone_main(dir, &format!("src/{name}"), url)?;
        clones.push(Source { dir: name, ..clone });
    }
    Ok(clones)
}

fn print_clones(workspace: &Path, clones: &[Source]) {
    for clone in clones {
        println!("{}", workspace.join("src").join(&clone.dir).display());
    }
}

pub(crate) fn cmd_open(root: &Path, args: &[String]) -> i32 {
    let parsed = match parse_args(args, &["--name", "--owner", "--task"], &[]) {
        Ok(parsed) => parsed,
        Err(why) => return usage_err("open", &why),
    };
    let urls = &parsed.positional;
    let Some(first) = urls.first() else {
        return usage_err("open", "a <git-url> is required");
    };
    if let Some(code) = urls.iter().find_map(|url| check_url("open", url).err()) {
        return code;
    }
    let explicit = parsed.value("--name");
    if explicit.is_some_and(|name| !folder::valid_name(name)) {
        return usage_err(
            "open",
            "invalid name (a letter or digit first, no '/' or '..')",
        );
    }
    close::finish_leftovers(root);
    let owner = parsed.value("--owner").map(str::trim);
    let owner = owner.filter(|owner| !owner.is_empty());
    let (name, opening) = match claim(root, first, explicit) {
        Ok(claimed) => claimed,
        Err(why) => {
            eprintln!("cida work open: {why}");
            return 1;
        }
    };
    let dir = root.join(&name);
    let opened = build(&opening, urls).and_then(|clones| {
        let now = crate::ledger::current_epoch();
        let work = WorkJson {
            name: name.clone(),
            owner: owner.map_or_else(default_owner, str::to_string),
            task: parsed.value("--task").unwrap_or_default().to_string(),
            opened_at: crate::admit::peaks::format_iso8601_utc(now),
            opened_at_epoch: now,
            clones,
        };
        folder::write_work_json(&opening, &work)?;
        folder::rename_to_free(root, &opening, &dir)?;
        Ok(work)
    });
    match opened {
        Ok(work) => {
            print_clones(&dir, &work.clones);
            0
        }
        Err(why) => {
            // This call made the folder, and it never had the workspace's name.
            let _ = fs::remove_dir_all(&opening);
            eprintln!("cida work open: {why}; nothing was left behind");
            1
        }
    }
}

/// Clone beside `src/`, move in, then name it in `work.json`. Whatever a stop in between
/// leaves keeps the workspace open.
fn add(root: &Path, name: &str, url: &str) -> Result<(), String> {
    let dir = root.join(name);
    if !folder::is_real_dir(&dir) || !folder::is_real_dir(&dir.join("src")) {
        return Err(format!("no workspace '{name}'"));
    }
    let _held = folder::hold(&dir).ok_or_else(|| format!("'{name}' is in use by another call"))?;
    let mut work = folder::read_work_json(&dir)
        .ok_or_else(|| format!("'{name}' holds no complete work.json"))?;
    let into = free_dir(url, &work.clones);
    let (adding, place) = (format!(".adding-{into}"), dir.join("src").join(&into));
    if folder::lexists(&place) {
        return Err(format!("{} is already there", place.display()));
    }
    fs::create_dir(dir.join(&adding)).map_err(|e| format!("cannot make {adding}: {e}"))?;
    let cloned = clone_main(&dir, &adding, url).and_then(|clone| {
        fs::rename(dir.join(&adding), &place).map_err(|e| format!("cannot move {adding}: {e}"))?;
        Ok(clone)
    });
    let clone = cloned.inspect_err(|_| {
        // This call made the folder.
        let _ = fs::remove_dir_all(dir.join(&adding));
    })?;
    work.clones.push(Source { dir: into, ..clone });
    folder::write_work_json(&dir, &work)?;
    print_clones(&dir, &work.clones[work.clones.len() - 1..]);
    Ok(())
}

pub(crate) fn cmd_add(root: &Path, args: &[String]) -> i32 {
    let parsed = match parse_args(args, &["--in"], &[]) {
        Ok(parsed) => parsed,
        Err(why) => return usage_err("add", &why),
    };
    let [url] = parsed.positional.as_slice() else {
        return usage_err("add", "one <git-url> is required");
    };
    if let Err(code) = check_url("add", url) {
        return code;
    }
    let name = match resolve(root, "add", parsed.value("--in")) {
        Ok(name) => name,
        Err(code) => return code,
    };
    close::finish_leftovers(root);
    match add(root, &name, url) {
        Ok(()) => 0,
        Err(why) => {
            eprintln!("cida work add: {why}");
            1
        }
    }
}
