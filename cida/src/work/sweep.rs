//! `sweep`: the safety net for a nightly run. It deletes nothing on its own judgement:
//! a workspace goes by the same `close` as any other, and only when it is old: opened and
//! last written longer ago than `--unused`.

use std::path::Path;

use super::close::{self, Refused};
use super::folder::{self, WorkJson};
use super::output::{drop_outputs, last_written, measure, user_of, Output};
use super::{parse_args, usage_err, workspaces, TRY_AGAIN};

/// `90s`, `30m`, `12h`, `7d` in seconds.
fn seconds(text: &str) -> Option<i64> {
    let unit = match text.chars().last()? {
        's' => 1,
        'm' => 60,
        'h' => 3600,
        'd' => 86400,
        _ => return None,
    };
    let number: u32 = text[..text.len() - 1].parse().ok()?;
    Some(i64::from(number) * unit)
}

/// A workspace and what is to say about it.
struct Line {
    name: String,
    owner: String,
    reason: String,
}

#[derive(Default)]
struct Report {
    /// Brackets somebody forgot.
    caught: Vec<Line>,
    /// What stays.
    open: Vec<Line>,
    freed: u64,
    open_with_work: usize,
    unfetched: bool,
}

/// Nothing of ours runs inside, and it was opened and last written before `cutoff`.
fn is_old(dir: &Path, work: &WorkJson, cutoff: Option<i64>) -> Result<bool, String> {
    if let Some(pid) = user_of(dir, false)? {
        return Err(format!("process {pid} runs inside"));
    }
    Ok(cutoff.is_some_and(|cutoff| work.opened_at_epoch <= cutoff && last_written(dir) <= cutoff))
}

/// Close an old workspace that the caller holds, and say how many bytes that freed;
/// `None` for one that could be closed but is not old. Or why it stays.
fn bracket(
    root: &Path,
    name: &str,
    work: &WorkJson,
    cutoff: Option<i64>,
    old: bool,
    dry_run: bool,
) -> Result<Option<u64>, Refused> {
    let dir = root.join(name);
    let bytes = measure(&dir).0;
    if dry_run || !old {
        close::check(&dir, work)?;
    } else {
        // Looked at again: the fetch and the judgement take their time.
        close::close_held(root, name, None, &|| {
            if is_old(&dir, work, cutoff).map_err(Refused::Busy)? {
                return Ok(());
            }
            Err(Refused::Other("written while it was checked".to_string()))
        })?;
    }
    Ok(old.then_some(bytes))
}

fn sweep(root: &Path, cutoff: Option<i64>, dry_run: bool) -> Report {
    let mut report = Report::default();
    let would = if dry_run { "would be " } else { "" };
    let line = |name: &str, owner: &str, reason: String| Line {
        name: name.to_string(),
        owner: owner.to_string(),
        reason,
    };
    let finished = format!("forgotten: an interrupted close, {would}finished");
    if dry_run {
        for (_, name, _) in close::leftovers(root) {
            report.caught.push(line(&name, "-", finished.clone()));
        }
    } else {
        for done in close::finish_leftovers(root) {
            report.freed += done.bytes;
            report
                .caught
                .push(line(&done.name, &done.owner, finished.clone()));
        }
    }
    for (name, listed) in workspaces(root, None) {
        let dir = root.join(&name);
        let mut fetched = true;
        // Held before anything is looked at; what is taken is in use and only listed.
        let held = folder::hold(&dir);
        let work = held.as_ref().and_then(|_| folder::read_work_json(&dir));
        let Some(work) = work else {
            let why = "in use by another call".to_string();
            report.open.push(line(&name, &listed.owner, why));
            continue;
        };
        // Decided before the fetch writes into the clones. With a process inside, the
        // workspace is left alone altogether.
        let old = match is_old(&dir, &work, cutoff) {
            Ok(old) => old,
            Err(why) => {
                report.open.push(line(&name, &work.owner, why));
                continue;
            }
        };
        let reason = match bracket(root, &name, &work, cutoff, old, dry_run) {
            Ok(None) => "all on main, not closed".to_string(),
            Ok(Some(bytes)) => {
                report.freed += bytes;
                let what = format!("forgotten: all on main, {would}closed");
                report.caught.push(line(&name, &work.owner, what));
                continue;
            }
            Err(Refused::Fetch(why)) => {
                (fetched, report.unfetched) = (false, true);
                format!("main cannot be fetched: {why}")
            }
            Err(Refused::Open(state) | Refused::Changed(state)) => {
                report.open_with_work += 1;
                state.word()
            }
            // Somebody entered while it was checked: left alone, build output too.
            Err(Refused::Busy(why)) => {
                report.open.push(line(&name, &work.owner, why));
                continue;
            }
            Err(Refused::Other(why)) => why,
        };
        report.open.push(line(&name, &work.owner, reason));
        // Build output is no work; a workspace whose main is unknown is left alone.
        let Some(cutoff) = cutoff.filter(|_| fetched) else {
            continue;
        };
        // What stays is said on the workspace's line: a failed delete is not "nothing to drop".
        let mut stays = Vec::new();
        match drop_outputs(root, &dir, &work, Some(cutoff), dry_run) {
            Ok(done) => {
                for Output { path, dropped } in done {
                    match dropped {
                        Ok(bytes) => {
                            report.freed += bytes;
                            let path = path.display();
                            let what = format!("forgotten: build output {path}, {would}dropped");
                            report.caught.push(line(&name, &work.owner, what));
                        }
                        Err(why) => {
                            stays.push(format!("build output {} stays: {why}", path.display()));
                        }
                    }
                }
            }
            Err(why) => stays.push(format!("build output cannot be looked at: {why}")),
        }
        if let Some(open) = report.open.last_mut() {
            for said in stays {
                open.reason = format!("{}; {said}", open.reason);
            }
        }
    }
    report
}

pub(crate) fn cmd_sweep(root: &Path, args: &[String]) -> i32 {
    let parsed = match parse_args(args, &["--unused"], &["--dry-run", "--json"]) {
        Ok(parsed) if parsed.positional.is_empty() => parsed,
        Ok(_) => return usage_err("sweep", "no argument is taken"),
        Err(why) => return usage_err("sweep", &why),
    };
    let unused = parsed.value("--unused");
    let unused = match unused.map(|text| seconds(text).ok_or(text)).transpose() {
        Ok(unused) => unused,
        Err(text) => return usage_err("sweep", &format!("'{text}' is no duration")),
    };
    let cutoff = unused.map(|secs| crate::ledger::current_epoch() - secs);
    let report = sweep(root, cutoff, parsed.value("--dry-run").is_some());
    let (caught, freed, work) = (report.caught.len(), report.freed, report.open_with_work);
    if parsed.value("--json").is_some() {
        let lines = |lines: &[Line]| -> Vec<serde_json::Value> {
            let json = |l: &Line| serde_json::json!({"name": l.name, "owner": l.owner, "reason": l.reason});
            lines.iter().map(json).collect()
        };
        let all = serde_json::json!({
            "caught": lines(&report.caught), "open": lines(&report.open),
            "freed": freed, "open_with_work": work,
        });
        println!("{all:#}");
    } else {
        for line in report.caught.iter().chain(&report.open) {
            let reason = line.reason.replace(char::is_control, " ");
            println!("{} ({}): {reason}", line.name, line.owner);
        }
        println!("caught {caught}, freed {freed}, open with work {work}");
    }
    if report.unfetched {
        TRY_AGAIN
    } else {
        0
    }
}
