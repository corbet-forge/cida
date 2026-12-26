//! What a worker of our own asks cida for: a piece of work to do, and taking the commit it made.
//! Nobody else needs either; to the forge a commit is just pushed. A worker uses these two
//! commands and nothing of the ledger.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::keep::{self, NotKept, Offer};
use crate::ledger::cli::lease_end;
use crate::ledger::model::{
    ItemDetails, ItemKind, ItemState, LedgerError, Outcome, WorkItem, Zone,
};
use crate::ledger::store::LedgerState;
use crate::ledger::{check_person, current_epoch, default_ledger_dir, Ledger};

/// How long a piece is the taker's without a renewal, unless it says.
const TAKE_SECS: i64 = 3600;
/// How long the piece is certainly still held while its commit is taken.
const HAND_IN_SECS: i64 = 900;
/// The exit code for "nothing waits for a worker".
const NOTHING_WAITS: i32 = 3;
/// The exit code for "nothing is said about it, ask again".
const TRY_AGAIN: i32 = 75;

const TAKE_USAGE: &str = "cida take: take a piece of work that waits for a worker \
(a task to build, not knowledge)
usage: cida take [<slice-id|attempt-id>] --holder <name> --zone <zone>... [--ttl <sec>]
                 [--ledger-dir <dir>] [--json]
  leases the piece to the holder and says all it needs (needs CIDA_FORGE_URL); without an id the
  oldest one of the zones named; run again for the same piece, it is renewed
  0 taken, 1 refused, 2 usage, 3 nothing waits, 75 try again";
const HAND_IN_USAGE: &str = "cida hand-in: give back the commit of a piece of work you took
usage: cida hand-in <slice-id|attempt-id> --holder <name> --from <repository> --commit <full id>
                    [--builder-maker <maker>] [--session <id>] [--ledger-dir <dir>] [--json]
  keeps the commit and records the piece as built (needs CIDA_FORGE_URL)
  who made it has to be said, or no model could be shown to be another than its maker: give
  --builder-maker or --session; only a person, --holder <login>@<forge host>, needs neither
  0 taken, 1 refused, 2 usage, 75 try again";

/// The holder names of the engine's own jobs: no worker takes a piece under one, or it would take
/// a job's place while the job runs on.
fn engines_name(holder: &str) -> bool {
    holder.starts_with("cida-run-")
}

fn wants_help(args: &[String]) -> bool {
    args.iter().any(|word| word == "--help" || word == "-h")
}

/// Why a command did not do it, with its exit code.
type Not = (i32, String);

fn refused(why: impl ToString) -> Not {
    (1, why.to_string())
}

fn not_kept(why: NotKept) -> Not {
    let code = match why {
        NotKept::Refused(_) => 1,
        NotKept::Unreachable(_) => TRY_AGAIN,
    };
    (code, why.to_string())
}

/// Why a piece was not taken.
enum Miss {
    /// The piece itself.
    Piece(Not),
    /// The forge's main of its repository could not be had.
    Forge(NotKept),
    /// The ledger itself cannot be read or written: no other piece will fare better.
    Ledger(Not),
}

fn from_ledger(why: LedgerError) -> Miss {
    match why {
        LedgerError::Io(_) | LedgerError::Corrupt(_) => Miss::Ledger(refused(why)),
        why => Miss::Piece(refused(why)),
    }
}

impl From<Not> for Miss {
    fn from(not: Not) -> Miss {
        Miss::Piece(not)
    }
}

impl From<Miss> for Not {
    fn from(miss: Miss) -> Not {
        match miss {
            Miss::Piece(not) | Miss::Ledger(not) => not,
            Miss::Forge(why) => not_kept(why),
        }
    }
}

/// The command line of either command: an id, flags with a value, and `--json`.
struct Args {
    id: Option<String>,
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
            id,
            values,
            ledger_dir: ledger_dir.unwrap_or_else(default_ledger_dir),
            json,
        })
    }

    /// Every value given for `flag`.
    fn all<'a>(&'a self, flag: &'a str) -> impl Iterator<Item = &'a str> {
        let given = self.values.iter().filter(move |(name, _)| *name == flag);
        given
            .map(|(_, v)| v.trim())
            .filter(|value| !value.is_empty())
    }

    fn value<'a>(&'a self, flag: &'a str) -> Option<&'a str> {
        self.all(flag).last()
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
    match attempt {
        Some(open) if open.kind != ItemKind::Attempt => Err(not_now(id, open)),
        Some(open) if !matches!(open.state, ItemState::Ready | ItemState::Running) => {
            Err(not_now(id, open))
        }
        None if slice.state != ItemState::Ready => Err(not_now(id, slice)),
        _ => Ok((slice, attempt)),
    }
}

fn not_now(id: &str, what: &WorkItem) -> String {
    format!(
        "{id} waits for no worker: {} {} is {}",
        what.kind, what.id, what.state
    )
}

/// Everything about one piece of work, for the one who holds it now.
#[derive(Debug, Serialize)]
struct Piece {
    attempt: String,
    slice: String,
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
    holder: String,
    /// Unix seconds: taken again before then, it stays the holder's.
    lease_expires_at: i64,
    /// What the engine will run on the commit, so that it can be run before the hand-in.
    check: String,
    /// The holder had it already: the text answer is one line then.
    #[serde(skip)]
    renewed: bool,
}

/// Who takes, and what.
struct Taker<'a> {
    ledger: Ledger,
    work_root: PathBuf,
    forge_url: &'a str,
    holder: &'a str,
    zones: Vec<Zone>,
    ttl: i64,
}

impl Taker<'_> {
    fn takes(&self, slice: &WorkItem) -> bool {
        matches!(&slice.details, ItemDetails::Slice(sd)
            if sd.zone.is_some_and(|zone| self.zones.contains(&zone)))
    }

    /// Make this piece the holder's and describe it.
    fn take(&self, slice: &WorkItem, attempt: Option<&WorkItem>) -> Result<Piece, Miss> {
        let ItemDetails::Slice(sd) = &slice.details else {
            return Err(refused(format!("{} is not a slice", slice.id)).into());
        };
        let zone = sd.zone.map_or("", Zone::as_str);
        if !self.takes(slice) {
            return Err(refused(format!(
                "{} is of zone '{zone}', which you did not name",
                slice.id
            ))
            .into());
        }
        // Nothing new is begun on a slice that is held or given up. What is built already may
        // still be handed in, as a job of the engine's own ends first.
        if matches!(slice.state, ItemState::Held | ItemState::Terminal) {
            return Err(refused(not_now(&slice.id, slice)).into());
        }
        // The forge first: no piece is taken and then left without its base.
        let (name, base) =
            keep::main_of(&self.work_root, &slice.repo, self.forge_url).map_err(Miss::Forge)?;
        let attempt = match attempt {
            Some(attempt) => attempt.clone(),
            None => self
                .ledger
                .commission_attempt(&slice.id, current_epoch())
                .map_err(from_ledger)?,
        };
        let now = current_epoch();
        let renewed = attempt.state == ItemState::Running && attempt.lease.is_some();
        let leased = match &attempt.lease {
            Some(lease) if attempt.state == ItemState::Running => {
                if lease.holder != self.holder {
                    let other = &lease.holder;
                    return Err(refused(format!("{} is leased by {other}", attempt.id)).into());
                }
                // Taken again: renewed, and never shortened.
                let ttl = self.ttl.max(lease.expires_at - now);
                self.ledger.renew_lease(&attempt.id, self.holder, ttl, now)
            }
            _ => self
                .ledger
                .acquire_lease(&attempt.id, self.holder, 0, self.ttl, now),
        }
        .map_err(from_ledger)?;
        let ItemDetails::Attempt(made) = &leased.details else {
            return Err(refused(format!("{} is not an attempt", leased.id)).into());
        };
        Ok(Piece {
            attempt: leased.id.clone(),
            slice: slice.id.clone(),
            order: slice.order_id.clone(),
            repository: slice.repo.clone(),
            title: sd.title.clone(),
            brief: sd.brief.clone().unwrap_or_default(),
            tier: made.source_tier.as_str(),
            zone,
            work_kind: sd.work_kind.map_or("", |kind| kind.as_str()),
            base,
            start: made.start_commit.clone(),
            required_commits: made.required_commits.clone(),
            review: made.attached_review.clone(),
            log: made.attached_log.clone(),
            kept: keep::kept_repository(&self.work_root, &name),
            holder: self.holder.to_string(),
            lease_expires_at: leased.lease.as_ref().map_or(now, |lease| lease.expires_at),
            check: how_it_is_checked(),
            renewed,
        })
    }

    /// The oldest piece of the taker's zones that nobody holds. A repository that cannot be
    /// read is asked once, and a forge that does not answer at all is not asked again.
    fn oldest(&self, state: &LedgerState) -> Result<Piece, Not> {
        let mut waiting: Vec<(&WorkItem, Option<&WorkItem>)> = state
            .items
            .values()
            .filter(|item| item.kind == ItemKind::Slice)
            .filter_map(|slice| work(state, &slice.id).ok())
            .filter(|(slice, attempt)| {
                self.takes(slice) && attempt.is_none_or(|a| a.state == ItemState::Ready)
            })
            .collect();
        waiting.sort_by(|a, b| (a.0.created_at, &a.0.id).cmp(&(b.0.created_at, &b.0.id)));
        let mut unread: BTreeMap<&str, String> = BTreeMap::new();
        for (slice, attempt) in waiting {
            if unread.contains_key(slice.repo.as_str()) {
                continue;
            }
            match self.take(slice, attempt) {
                Ok(piece) => {
                    for why in unread.values() {
                        eprintln!("cida take: {why}; its pieces were passed over");
                    }
                    return Ok(piece);
                }
                Err(Miss::Forge(NotKept::Unreachable(why))) => {
                    if why.ends_with(keep::STOPPED) {
                        let why = format!(
                            "the forge does not answer, asked once and not again for the other \
                             pieces: {why}"
                        );
                        return Err((TRY_AGAIN, why));
                    }
                    unread.insert(&slice.repo, why);
                }
                Err(Miss::Ledger(why)) => return Err(why),
                Err(Miss::Forge(why)) => {
                    eprintln!("cida take: {why}; this piece was passed over");
                }
                // Somebody was faster, or it cannot be started yet: the next one.
                Err(Miss::Piece(_)) => {}
            }
        }
        if unread.is_empty() {
            return Err((NOTHING_WAITS, "nothing waits for a worker".to_string()));
        }
        let why: Vec<String> = unread.into_values().collect();
        Err((TRY_AGAIN, why.join("; ")))
    }
}

/// The commands of the shipped check, `executors/check.sh`, with this environment's settings.
fn how_it_is_checked() -> String {
    let set = |name: &str, default: &str| {
        let value = std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        value.unwrap_or_else(|| default.to_string())
    };
    format!(
        "where the repository declares CI jobs (.ci/): {} <your clone> <commit>; else, in a \
         checkout of the commit: {}",
        set("CIDA_RUNNER_SUITE", "runner-suite"),
        set("CIDA_CHECK_CMD", "cargo test")
    )
}

/// `cida take`: take a piece of work and say everything about it in one answer.
pub fn take_main(args: &[String]) -> i32 {
    if wants_help(args) {
        println!("{TAKE_USAGE}");
        return 0;
    }
    let usage = |why: String| {
        eprintln!("cida take: {why}\n{TAKE_USAGE}");
        2
    };
    let args = match Args::parse(args, &["--holder", "--zone", "--ttl"]) {
        Ok(args) => args,
        Err(why) => return usage(why),
    };
    let Some(holder) = args.value("--holder") else {
        return usage("--holder is required".to_string());
    };
    if engines_name(holder) {
        return usage("a holder name in 'cida-run-' is the engine's".to_string());
    }
    let mut zones = Vec::new();
    for zone in args.all("--zone") {
        match Zone::parse(zone) {
            Some(zone) => zones.push(zone),
            None => return usage(format!("'{zone}' is not a zone")),
        }
    }
    if zones.is_empty() {
        return usage("--zone says what you may take; it is required".to_string());
    }
    let ttl = match args.value("--ttl").map(str::parse::<i64>) {
        None => TAKE_SECS,
        Some(Ok(ttl)) if ttl > 0 => ttl,
        Some(_) => return usage("--ttl is a number of seconds".to_string()),
    };
    let Some(forge_url) = forge_url() else {
        eprintln!("cida take: CIDA_FORGE_URL must name the forge");
        return 2;
    };
    let taker = Taker {
        ledger: Ledger::open(&args.ledger_dir),
        work_root: keep::default_work_root(),
        forge_url: &forge_url,
        holder,
        zones,
        ttl,
    };
    let taken = taker
        .ledger
        .snapshot()
        .map_err(refused)
        .and_then(|state| match &args.id {
            Some(id) => {
                let (slice, attempt) = work(&state, id).map_err(refused)?;
                taker.take(slice, attempt).map_err(Not::from)
            }
            None => taker.oldest(&state),
        });
    match taken {
        Ok(piece) => say(&piece, args.json),
        Err((code, why)) => {
            eprintln!("cida take: {why}");
            code
        }
    }
}

fn say(piece: &Piece, json: bool) -> i32 {
    if json {
        return match serde_json::to_string_pretty(piece) {
            Ok(text) => {
                println!("{text}");
                0
            }
            Err(e) => {
                eprintln!("cida take: {e}");
                1
            }
        };
    }
    let until = lease_end(piece.lease_expires_at, current_epoch());
    if piece.renewed {
        println!(
            "renewed {} for {} until {until} (all of it again: --json)",
            piece.attempt, piece.holder
        );
        return 0;
    }
    println!("attempt: {}", piece.attempt);
    println!("slice: {}", piece.slice);
    if let Some(order) = &piece.order {
        println!("order: {order}");
    }
    println!("repository: {}", piece.repository);
    println!("tier: {}", piece.tier);
    println!("zone: {}", piece.zone);
    println!("work: {}", piece.work_kind);
    println!("base: {}", piece.base);
    if let Some(start) = &piece.start {
        println!("start: {start}");
    }
    if !piece.required_commits.is_empty() {
        println!("requires: {}", piece.required_commits.join(" "));
    }
    println!("kept: {}", piece.kept.display());
    println!("held by: {} until {until}", piece.holder);
    println!("check: {}", piece.check);
    println!("title: {}", piece.title);
    println!("\n{}", piece.brief);
    if let Some(review) = &piece.review {
        println!("\nreview: {review}");
    }
    if let Some(log) = &piece.log {
        println!("\nlog: {log}");
    }
    0
}

/// `cida hand-in`: the commit of a piece, from the one who holds it, taken through
/// [`keep::keep`] and recorded as what the attempt made. Recorded so, it may be replayed on a
/// moved main, like every commit of our own workers. What is not kept is not recorded, and the
/// piece stays its holder's.
pub fn hand_in_main(args: &[String]) -> i32 {
    let flags = [
        "--holder",
        "--from",
        "--commit",
        "--builder-maker",
        "--session",
    ];
    if wants_help(args) {
        println!("{HAND_IN_USAGE}");
        return 0;
    }
    let usage = |why: String| {
        eprintln!("cida hand-in: {why}\n{HAND_IN_USAGE}");
        2
    };
    let args = match Args::parse(args, &flags) {
        Ok(args) => args,
        Err(why) => return usage(why),
    };
    let (Some(id), Some(holder), Some(from), Some(commit)) = (
        args.id.as_deref(),
        args.value("--holder"),
        args.value("--from"),
        args.value("--commit"),
    ) else {
        return usage("an id, --holder, --from and --commit are required".to_string());
    };
    if engines_name(holder) {
        return usage("a holder name in 'cida-run-' is the engine's".to_string());
    }
    let named = args.value("--builder-maker").or(args.value("--session"));
    // The record closes the attempt: who made it cannot be added afterwards.
    if named.is_none() && check_person(holder).is_err() {
        return usage(
            "say who made it: --builder-maker or --session, or for a person \
             --holder <login>@<forge host>"
                .to_string(),
        );
    }
    let Some(forge_url) = forge_url() else {
        eprintln!("cida hand-in: CIDA_FORGE_URL must name the forge");
        return 2;
    };
    let offered = Offered {
        id,
        holder,
        from,
        commit,
        forge_url: &forge_url,
    };
    match hand_in(&args, &offered) {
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

struct Offered<'a> {
    id: &'a str,
    holder: &'a str,
    from: &'a str,
    commit: &'a str,
    forge_url: &'a str,
}

fn hand_in(args: &Args, offered: &Offered) -> Result<String, Not> {
    let holder = offered.holder;
    let ledger = Ledger::open(&args.ledger_dir);
    let state = ledger.snapshot().map_err(refused)?;
    let (slice, attempt) = work(&state, offered.id).map_err(refused)?;
    let not_yours = |id: &str| refused(format!("{id} is not yours: take it first (cida take)"));
    let Some(attempt) = attempt else {
        return Err(not_yours(offered.id));
    };
    let id = attempt.id.as_str();
    let lease = match &attempt.lease {
        Some(lease) if attempt.state == ItemState::Running => lease,
        _ => return Err(not_yours(id)),
    };
    if lease.holder != holder {
        return Err(refused(format!("{id} is leased by {}", lease.holder)));
    }
    // Still the holder's when the fetching is done; a longer lease stays as it is.
    let now = current_epoch();
    if lease.expires_at < now + HAND_IN_SECS {
        ledger
            .renew_lease(id, holder, HAND_IN_SECS, now)
            .map_err(refused)?;
    }

    let ItemDetails::Attempt(made) = &attempt.details else {
        return Err(refused(format!("{id} is not an attempt")));
    };
    let may_rewrite = matches!(&slice.details, ItemDetails::Slice(sd) if sd.may_rewrite);
    let kept = keep::keep(&Offer {
        work_root: Path::new(&keep::default_work_root()),
        repo: &attempt.repo,
        forge_url: offered.forge_url,
        from: offered.from,
        commit: offered.commit,
        item_id: id,
        start_commit: made.start_commit.as_deref(),
        may_rewrite,
        required_commits: &made.required_commits,
    })
    .map_err(not_kept)?;

    let outcome = Outcome::Passed {
        commit_id: kept.commit_id.clone(),
        commit_ref: kept.commit_ref.clone(),
        base_commit: Some(kept.base_commit.clone()),
        builder: Some(holder.to_string()),
        builder_maker: args.value("--builder-maker").map(str::to_string),
        builder_session: args.value("--session").map(str::to_string),
        peak_kib: None,
    };
    let result = ledger
        .record_handed_in(id, holder, outcome, current_epoch())
        .map_err(refused)?;

    let next: Vec<&str> = result.created.iter().map(|c| c.id.as_str()).collect();
    // Given up while the commit was fetched: what follows is abandoned with its slice.
    let gone: Vec<&str> = next
        .iter()
        .filter(|id| {
            let item = ledger.get(id).ok().flatten();
            item.is_some_and(|item| item.state == ItemState::Terminal)
        })
        .copied()
        .collect();
    if args.json {
        let doc = serde_json::json!({
            "attempt": id,
            "slice": slice.id,
            "commit": kept.commit_id,
            "ref": kept.commit_ref,
            "base": kept.base_commit,
            "created": next,
            "abandoned": gone,
        });
        return Ok(doc.to_string());
    }
    let next: Vec<String> = next
        .iter()
        .map(|id| match gone.contains(id) {
            true => format!("{id} (abandoned)"),
            false => id.to_string(),
        })
        .collect();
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
