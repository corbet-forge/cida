//! What a worker of our own asks cida for: the brief of a piece of work, and taking the commit
//! it made. Nobody else needs either; to the forge a commit is just pushed.

use std::path::PathBuf;

use serde::Serialize;

use crate::keep::{self, NotKept, Offer};
use crate::ledger::model::{ItemDetails, ItemKind, ItemState, Outcome, WorkItem};
use crate::ledger::store::LedgerState;
use crate::ledger::{current_epoch, default_ledger_dir, Ledger};

/// How long an attempt is held while its commit is taken.
const HAND_IN_SECS: i64 = 900;
/// The exit code for "nothing is said about the commit, ask again".
const TRY_AGAIN: i32 = 75;

const BRIEF_USAGE: &str = "usage: cida brief <slice-id|attempt-id> [--ledger-dir <dir>] [--json]
  what a worker needs for a piece of work that waits for one (needs CIDA_FORGE_URL)";
const HAND_IN_USAGE: &str = "usage: cida hand-in <slice-id|attempt-id> --from <repository> \
--commit <full id> --builder <name>
                    [--builder-maker <maker>] [--session <id>] [--ledger-dir <dir>] [--json]
  take a worker's commit, keep it and record the attempt as passed (needs CIDA_FORGE_URL)
  0 taken, 1 refused, 2 usage, 75 try again";

/// The command line of either command: one id, flags with a value, and `--json`.
struct Args {
    id: String,
    values: Vec<(&'static str, String)>,
    ledger_dir: PathBuf,
    json: bool,
}

impl Args {
    fn parse(args: &[String], flags: &[&'static str]) -> Result<Args, String> {
        let mut id = None;
        let mut values = Vec::new();
        let mut ledger_dir = None;
        let mut json = false;
        let mut words = args.iter();
        while let Some(word) = words.next() {
            let mut value = || {
                words
                    .next()
                    .cloned()
                    .ok_or_else(|| format!("{word} requires a value"))
            };
            match word.as_str() {
                "--ledger-dir" | "--state-dir" => ledger_dir = Some(PathBuf::from(value()?)),
                "--json" => json = true,
                flag if flag.starts_with('-') => {
                    let known = flags.iter().find(|known| **known == flag);
                    let known = known.ok_or_else(|| format!("unknown flag '{flag}'"))?;
                    values.push((*known, value()?));
                }
                _ if id.is_none() => id = Some(word.clone()),
                extra => return Err(format!("unexpected extra argument '{extra}'")),
            }
        }
        Ok(Args {
            id: id.ok_or("a slice or attempt id is required")?,
            values,
            ledger_dir: ledger_dir.unwrap_or_else(default_ledger_dir),
            json,
        })
    }

    fn value(&self, flag: &str) -> Option<&str> {
        let found = self.values.iter().rev().find(|(name, _)| *name == flag);
        found
            .map(|(_, v)| v.as_str())
            .filter(|v| !v.trim().is_empty())
    }
}

fn forge_url() -> Option<String> {
    std::env::var("CIDA_FORGE_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())
}

/// The slice and, if there is one already, the attempt that `id` names, if it waits for a
/// worker or has one.
fn work<'a>(
    state: &'a LedgerState,
    id: &str,
) -> Result<(&'a WorkItem, Option<&'a WorkItem>), String> {
    let item = state.items.get(id).ok_or_else(|| format!("no item {id}"))?;
    let (slice, attempt) = match (&item.kind, &item.details) {
        (ItemKind::Slice, ItemDetails::Slice(sd)) => {
            let active = sd.active_work_id.as_ref();
            let open = active
                .and_then(|id| state.items.get(id))
                .filter(|work| work.state != ItemState::Terminal);
            (item, open)
        }
        (ItemKind::Attempt, _) => {
            let slice = item.slice_id.as_ref().and_then(|id| state.items.get(id));
            (
                slice.ok_or_else(|| format!("{id} has no slice"))?,
                Some(item),
            )
        }
        (kind, _) => return Err(format!("{id} is a {kind}, not a slice or an attempt")),
    };
    let not_now = |what: &WorkItem| {
        format!(
            "{id} waits for no worker: {} {} is {}",
            what.kind, what.id, what.state
        )
    };
    match attempt {
        Some(open) if open.kind != ItemKind::Attempt => Err(not_now(open)),
        Some(open) if !matches!(open.state, ItemState::Ready | ItemState::Running) => {
            Err(not_now(open))
        }
        None if slice.state != ItemState::Ready => Err(not_now(slice)),
        _ => Ok((slice, attempt)),
    }
}

#[derive(Debug, Serialize)]
struct Brief {
    slice: String,
    attempt: Option<String>,
    order: Option<String>,
    repository: String,
    title: String,
    brief: String,
    tier: &'static str,
    zone: &'static str,
    work_kind: &'static str,
    /// The forge's main as it is now, or `EMPTY`: what the commit has to build on.
    base: String,
    /// The kept commit a repair continues from.
    start: Option<String>,
    required_commits: Vec<String>,
    review: Option<String>,
    log: Option<String>,
    /// Where `start` is fetched from.
    kept: PathBuf,
}

/// `cida brief`: everything about one piece of work in one answer. It changes nothing.
pub fn brief_main(args: &[String]) -> i32 {
    let args = match Args::parse(args, &[]) {
        Ok(args) => args,
        Err(why) => {
            eprintln!("cida brief: {why}\n{BRIEF_USAGE}");
            return 2;
        }
    };
    let Some(forge_url) = forge_url() else {
        eprintln!("cida brief: CIDA_FORGE_URL must name the forge");
        return 2;
    };
    let state = match Ledger::open(&args.ledger_dir).snapshot() {
        Ok(state) => state,
        Err(e) => {
            eprintln!("cida brief: {e}");
            return 1;
        }
    };
    let (slice, attempt) = match work(&state, &args.id) {
        Ok(found) => found,
        Err(why) => {
            eprintln!("cida brief: {why}");
            return 1;
        }
    };
    let ItemDetails::Slice(sd) = &slice.details else {
        eprintln!("cida brief: {} is not a slice", slice.id);
        return 1;
    };
    let work_root = keep::default_work_root();
    let (name, base) = match keep::main_of(&work_root, &slice.repo, &forge_url) {
        Ok(found) => found,
        Err(why) => {
            eprintln!("cida brief: {why}");
            return exit_code(&why);
        }
    };
    let made = attempt.and_then(|a| match &a.details {
        ItemDetails::Attempt(made) => Some(made),
        _ => None,
    });
    let brief = Brief {
        slice: slice.id.clone(),
        attempt: attempt.map(|a| a.id.clone()),
        order: slice.order_id.clone(),
        repository: slice.repo.clone(),
        title: sd.title.clone(),
        brief: sd.brief.clone().unwrap_or_default(),
        tier: made.map_or(sd.current_tier, |a| a.source_tier).as_str(),
        zone: sd.zone.map_or("", |zone| zone.as_str()),
        work_kind: sd.work_kind.map_or("", |kind| kind.as_str()),
        base,
        start: made.and_then(|a| a.start_commit.clone()),
        required_commits: made.map_or_else(Vec::new, |a| a.required_commits.clone()),
        review: made.and_then(|a| a.attached_review.clone()),
        log: made.and_then(|a| a.attached_log.clone()),
        kept: keep::kept_repository(&work_root, &name),
    };
    if args.json {
        match serde_json::to_string_pretty(&brief) {
            Ok(text) => println!("{text}"),
            Err(e) => {
                eprintln!("cida brief: {e}");
                return 1;
            }
        }
        return 0;
    }
    let or_dash = |v: &Option<String>| v.clone().unwrap_or_else(|| "-".to_string());
    println!("slice: {}", brief.slice);
    println!("attempt: {}", or_dash(&brief.attempt));
    println!("order: {}", or_dash(&brief.order));
    println!("repository: {}", brief.repository);
    println!("tier: {}", brief.tier);
    println!("zone: {}", brief.zone);
    println!("work: {}", brief.work_kind);
    println!("base: {}", brief.base);
    println!("start: {}", or_dash(&brief.start));
    println!("requires: {}", brief.required_commits.join(" "));
    println!("kept: {}", brief.kept.display());
    println!("title: {}", brief.title);
    println!("\n{}", brief.brief);
    if let Some(review) = &brief.review {
        println!("\nreview: {review}");
    }
    if let Some(log) = &brief.log {
        println!("\nlog: {log}");
    }
    0
}

fn exit_code(why: &NotKept) -> i32 {
    match why {
        NotKept::Refused(_) => 1,
        NotKept::Unreachable(_) => TRY_AGAIN,
    }
}

/// `cida hand-in`: a commit for a slice, taken through [`keep::keep`] and recorded as what the
/// attempt made. Recorded so, it may be replayed on a moved main, like every commit of our own
/// workers. What is not kept is not recorded, and the attempt goes on waiting.
pub fn hand_in_main(args: &[String]) -> i32 {
    let flags = [
        "--from",
        "--commit",
        "--builder",
        "--builder-maker",
        "--session",
    ];
    let args = match Args::parse(args, &flags) {
        Ok(args) => args,
        Err(why) => {
            eprintln!("cida hand-in: {why}\n{HAND_IN_USAGE}");
            return 2;
        }
    };
    let (Some(from), Some(commit), Some(builder)) = (
        args.value("--from"),
        args.value("--commit"),
        args.value("--builder"),
    ) else {
        eprintln!("cida hand-in: --from, --commit and --builder are required\n{HAND_IN_USAGE}");
        return 2;
    };
    let builder = builder.trim();
    let Some(forge_url) = forge_url() else {
        eprintln!("cida hand-in: CIDA_FORGE_URL must name the forge");
        return 2;
    };
    match hand_in(&args, &forge_url, from, commit, builder) {
        Ok(said) => {
            println!("{said}");
            0
        }
        Err((code, why)) => {
            eprintln!("cida hand-in: {why}");
            code
        }
    }
}

fn hand_in(
    args: &Args,
    forge_url: &str,
    from: &str,
    commit: &str,
    builder: &str,
) -> Result<String, (i32, String)> {
    let ledger = Ledger::open(&args.ledger_dir);
    let refused = |why: String| (1, why);
    let state = ledger.snapshot().map_err(|e| refused(e.to_string()))?;
    let (slice, attempt) = work(&state, &args.id).map_err(refused)?;
    let attempt = match attempt {
        Some(attempt) => attempt.clone(),
        None => ledger
            .commission_attempt(&slice.id, current_epoch())
            .map_err(|e| refused(e.to_string()))?,
    };
    let id = attempt.id.as_str();

    // The attempt is this builder's while its commit is taken: one that somebody else holds is
    // left to them.
    let held_before = attempt.state == ItemState::Running;
    let now = current_epoch();
    match &attempt.lease {
        Some(lease) if held_before && lease.holder == builder => {
            ledger.renew_lease(id, builder, HAND_IN_SECS, now)
        }
        Some(lease) if held_before => {
            return Err(refused(format!("{id} is leased by {}", lease.holder)))
        }
        _ => ledger.acquire_lease(id, builder, std::process::id(), HAND_IN_SECS, now),
    }
    .map_err(|e| refused(e.to_string()))?;
    // A lease taken here goes with a refusal; one the builder took before stays theirs.
    let let_go = |code: i32, why: String| {
        if !held_before {
            if let Err(e) = ledger.release_lease(id, builder, current_epoch()) {
                eprintln!("cida hand-in: {id} stays leased: {e}");
            }
        }
        (code, why)
    };

    let ItemDetails::Attempt(made) = &attempt.details else {
        return Err(let_go(1, format!("{id} is not an attempt")));
    };
    let may_rewrite = matches!(&slice.details, ItemDetails::Slice(sd) if sd.may_rewrite);
    let work_root = keep::default_work_root();
    let kept = keep::keep(&Offer {
        work_root: &work_root,
        repo: &attempt.repo,
        forge_url,
        from,
        commit,
        item_id: id,
        start_commit: made.start_commit.as_deref(),
        may_rewrite,
        required_commits: &made.required_commits,
    })
    .map_err(|why| let_go(exit_code(&why), why.to_string()))?;

    let outcome = Outcome::Passed {
        commit_id: kept.commit_id.clone(),
        commit_ref: kept.commit_ref.clone(),
        base_commit: Some(kept.base_commit.clone()),
        builder: Some(builder.to_string()),
        builder_maker: args.value("--builder-maker").map(str::to_string),
        builder_session: args.value("--session").map(str::to_string),
        peak_kib: None,
    };
    let result = ledger
        .record_built(id, outcome, None, current_epoch())
        .map_err(|e| let_go(1, e.to_string()))?;

    let next: Vec<&str> = result.created.iter().map(|c| c.id.as_str()).collect();
    if args.json {
        let doc = serde_json::json!({
            "attempt": id,
            "slice": slice.id,
            "commit": kept.commit_id,
            "ref": kept.commit_ref,
            "base": kept.base_commit,
            "created": next,
        });
        return Ok(doc.to_string());
    }
    Ok(format!(
        "{id}: kept {} under {} on {}; next: {}",
        kept.commit_id,
        kept.commit_ref,
        kept.base_commit,
        if next.is_empty() {
            "-".to_string()
        } else {
            next.join(",")
        }
    ))
}
