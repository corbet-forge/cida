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

/// Close an old workspace and say how many bytes that freed; `None` for one that could
/// be closed but is not old. Or why it stays.
fn bracket(
    root: &Path,
    name: &str,
    work: &WorkJson,
    cutoff: Option<i64>,
    dry_run: bool,
) -> Result<Option<u64>, Refused> {
    let dir = root.join(name);
    if let Some(pid) = user_of(&dir, false)? {
        return Err(format!("process {pid} runs inside").into());
    }
    // Decided before the fetch below writes into the clones.
    let old =
        cutoff.is_some_and(|cutoff| work.opened_at_epoch <= cutoff && last_written(&dir) <= cutoff);
    let bytes = measure(&dir).0;
    if dry_run || !old {
        close::check(&dir, work)?;
    } else {
        close::close(root, name, None)?;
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
    for (name, work) in workspaces(root, None) {
        let dir = root.join(&name);
        let mut fetched = true;
        let reason = match bracket(root, &name, &work, cutoff, dry_run) {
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
            Err(Refused::Other(why)) => why,
        };
        report.open.push(line(&name, &work.owner, reason));
        // Build output is no work; a workspace whose main is unknown is left alone.
        let Some(cutoff) = cutoff.filter(|_| fetched) else {
            continue;
        };
        let Some(_held) = folder::hold(&dir) else {
            continue;
        };
        for Output { path, dropped } in
            drop_outputs(root, &dir, &work, Some(cutoff), dry_run).unwrap_or_default()
        {
            if let Ok(bytes) = dropped {
                report.freed += bytes;
                let what = format!("forgotten: build output {}, {would}dropped", path.display());
                report.caught.push(line(&name, &work.owner, what));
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
