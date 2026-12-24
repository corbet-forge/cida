//! CLI handler for `cida ledger <subcommand> ...`.
//!
//! Exit codes follow `cida` conventions: `0` success, `1` operational/ledger error, `2` usage.

use crate::admit::peaks;
use crate::keep;
use crate::ledger::model::{
    FailureClass, ItemDetails, ItemKind, ItemState, LedgerError, Outcome, RefusalReason,
    ReviewerKind, SliceClass, WorkItem, WorkKind, Zone,
};
use crate::ledger::names;
use crate::ledger::rules::{format_rules_markdown, SUCCESSOR_TABLE};
use crate::ledger::{current_epoch, default_ledger_dir, Abandonment, Ledger};
use std::path::PathBuf;

const USAGE: &str = "\
usage: cida ledger <subcommand> [options]
  add-order --repo <host/org/repo> --requested-by <login@host> [--title <text>] [--id <id>] [--require-other-maker] [--state-dir <dir>] [--json]
  add-slice --repo <host/org/repo> --zone <public|private|confidential> --work-kind <act|agentic-coding|closed-set-decision|code-review|planning> [--title <text>] [--order <order-id>] [--brief <text>] [--after <id>]... [--path <dir-or-file>]... [--repairs <red commit>] [--base <sha>] [--id <id>] [--state-dir <dir>] [--json]
  show <item-id> [--state-dir <dir>] [--json]
  list [--state <waiting|ready|running|held|terminal>] [--kind <order|slice|attempt|review|check|landing>] [--repo <host/org/repo>] [--order <order-id>] [--state-dir <dir>] [--json]
  why <item-id> [--state-dir <dir>] [--json]
  reconcile [--state-dir <dir>] [--json]
  rules [--json]
  start-slice <slice-id> [--state-dir <dir>] [--json]
  lease <item-id> --holder <name> [--pid <n>] [--ttl <sec>] [--state-dir <dir>] [--json]
  renew <item-id> --holder <name> [--ttl <sec>] [--state-dir <dir>] [--json]
  release <item-id> --holder <name> [--state-dir <dir>] [--json]
  hold <item-id> --reason <text> [--owner <name>] [--detail <text>] [--state-dir <dir>] [--json]
  unhold <item-id> [--state-dir <dir>] [--json]
  plan-empty <order-id> [--value true|false] [--state-dir <dir>] [--json]
  supersede <slice-id> --by <slice-id>... [--state-dir <dir>] [--json]
  outcome <item-id> --outcome <kind> [outcome flags] [--holder <name>] [--state-dir <dir>] [--json]
An outcome is taken from the holder of the item's lease only (--holder); a lease without --pid
lives by its renewals. For a verdict --reviewer defaults to the holder, and --base and --tip to the
review's range.
A build result comes in by `cida hand-in`, never by outcome. A commit an outcome names has to be
kept by a ref.
A repository is <forge host>/<org>/<repo>; <org>/<repo> is completed from CIDA_FORGE_URL.
A verdict (land, fix) is a model's (--reviewer <name> --reviewer-maker <maker>) or a person's
(--reviewer-kind person --reviewer <login@host>).";

pub fn ledger_main(args: &[String]) -> i32 {
    let Some(sub) = args.first().map(String::as_str) else {
        eprintln!("{USAGE}");
        return 2;
    };
    if sub == "--help" || sub == "-h" || sub == "help" {
        println!("{USAGE}");
        return 0;
    }
    let rest = &args[1..];
    if rest.iter().any(|word| word == "--help" || word == "-h") {
        if let Some(line) = usage_of(sub) {
            println!("usage: cida ledger {line}");
            return 0;
        }
    }
    match sub {
        "add-order" => cmd_add_order(rest),
        "add-slice" => cmd_add_slice(rest),
        "show" => cmd_show(rest),
        "list" => cmd_list(rest),
        "why" => cmd_why(rest),
        "reconcile" => cmd_reconcile(rest),
        "rules" => cmd_rules(rest),
        "start-slice" => cmd_start_slice(rest),
        "lease" => cmd_lease(rest),
        "renew" => cmd_renew(rest),
        "release" => cmd_release(rest),
        "hold" => cmd_hold(rest),
        "unhold" => cmd_unhold(rest),
        "plan-empty" => cmd_plan_empty(rest),
        "outcome" => cmd_outcome(rest),
        "supersede" => cmd_supersede(rest),
        other => {
            eprintln!("cida ledger: unknown subcommand '{other}'\n{USAGE}");
            2
        }
    }
}

/// The line of [`USAGE`] that tells one subcommand.
fn usage_of(sub: &str) -> Option<&'static str> {
    USAGE
        .lines()
        .filter_map(|line| line.strip_prefix("  "))
        .find(|line| line.split(' ').next() == Some(sub))
}

/// A time for a person: the hour and minute here.
fn local_time(epoch: i64) -> String {
    std::process::Command::new("date")
        .args(["-d", &format!("@{epoch}"), "+%H:%M %Z"])
        .output()
        .ok()
        .filter(|run| run.status.success())
        .map(|run| String::from_utf8_lossy(&run.stdout).trim().to_string())
        .unwrap_or_else(|| peaks::format_iso8601_utc(epoch))
}

/// A lease's end for a person: the local time and the minutes left.
pub(crate) fn lease_end(expires_at: i64, now: i64) -> String {
    let local = local_time(expires_at);
    match expires_at - now {
        left if left > 0 => format!("{local} ({} min left)", (left + 59) / 60),
        _ => format!("{local} (ran out)"),
    }
}

fn next_val(args: &[String], i: &mut usize, flag: &str) -> Result<String, i32> {
    *i += 1;
    match args.get(*i) {
        Some(v) => Ok(v.clone()),
        None => {
            eprintln!("cida ledger: {flag} requires a value");
            Err(2)
        }
    }
}

fn open_ledger(state_dir: Option<PathBuf>) -> Ledger {
    Ledger::open(state_dir.unwrap_or_else(default_ledger_dir))
}

fn report_err(e: LedgerError) -> i32 {
    eprintln!("cida ledger: {e}");
    match e {
        LedgerError::InvalidInput(_) => 2,
        _ => 1,
    }
}

fn print_json<T: serde::Serialize>(val: &T) -> i32 {
    match serde_json::to_string_pretty(val) {
        Ok(s) => {
            println!("{s}");
            0
        }
        Err(e) => {
            eprintln!("cida ledger: failed to format JSON: {e}");
            1
        }
    }
}

/// `repo` as a record carries it, completed from the forge this command is set up for.
fn full_repo(repo: &str) -> Result<String, String> {
    names::full_repo(repo, std::env::var("CIDA_FORGE_URL").ok().as_deref())
}

fn cmd_add_order(args: &[String]) -> i32 {
    let mut repo = None;
    let mut title = None;
    let mut explicit_id = None;
    let mut state_dir = None;
    let mut json = false;

    let mut require_other_maker = false;
    let mut requested_by = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--repo" => match next_val(args, &mut i, "--repo") {
                Ok(v) => repo = Some(v),
                Err(c) => return c,
            },
            "--title" => match next_val(args, &mut i, "--title") {
                Ok(v) => title = Some(v),
                Err(c) => return c,
            },
            "--id" => match next_val(args, &mut i, "--id") {
                Ok(v) => explicit_id = Some(v),
                Err(c) => return c,
            },
            "--state-dir" | "--ledger-dir" => match next_val(args, &mut i, "--state-dir") {
                Ok(v) => state_dir = Some(PathBuf::from(v)),
                Err(c) => return c,
            },
            "--json" => json = true,
            "--require-other-maker" => require_other_maker = true,
            "--requested-by" => match next_val(args, &mut i, "--requested-by") {
                Ok(v) => requested_by = Some(v),
                Err(c) => return c,
            },
            other => {
                eprintln!("cida ledger add-order: unexpected argument '{other}'");
                return 2;
            }
        }
        i += 1;
    }

    let Some(repo) = repo else {
        eprintln!("cida ledger add-order: --repo <host/org/repo> is required");
        return 2;
    };
    let Some(requested_by) = requested_by else {
        eprintln!("cida ledger add-order: --requested-by <login@host> is required");
        return 2;
    };
    let repo = match full_repo(&repo).and_then(|repo| {
        names::check_person(&requested_by)?;
        Ok(repo)
    }) {
        Ok(repo) => repo,
        Err(e) => {
            eprintln!("cida ledger add-order: {e}");
            return 2;
        }
    };
    let title = title.unwrap_or_else(|| format!("work order for {repo}"));
    let ledger = open_ledger(state_dir);
    let added = ledger
        .add_order_asked_by(
            &repo,
            &title,
            explicit_id.as_deref(),
            Some(&requested_by),
            current_epoch(),
        )
        .and_then(|item| {
            if require_other_maker {
                ledger.set_order_require_other_maker(&item.id, true, current_epoch())
            } else {
                Ok(item)
            }
        });
    match added {
        Ok(item) => {
            if json {
                print_json(&item)
            } else {
                println!("{} {} {} {}", item.id, item.kind, item.state, item.repo);
                0
            }
        }
        Err(e) => report_err(e),
    }
}

fn cmd_add_slice(args: &[String]) -> i32 {
    let mut repo = None;
    let mut title = None;
    let mut order_id = None;
    let mut brief = None;
    let mut prereqs: Vec<String> = Vec::new();
    let mut paths: Vec<String> = Vec::new();
    let mut repairs = None;
    let mut base_commit = None;
    let mut zone = None;
    let mut work_kind = None;
    let mut explicit_id = None;
    let mut state_dir = None;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--repo" => match next_val(args, &mut i, "--repo") {
                Ok(v) => repo = Some(v),
                Err(c) => return c,
            },
            "--title" => match next_val(args, &mut i, "--title") {
                Ok(v) => title = Some(v),
                Err(c) => return c,
            },
            "--order" => match next_val(args, &mut i, "--order") {
                Ok(v) => order_id = Some(v),
                Err(c) => return c,
            },
            "--brief" => match next_val(args, &mut i, "--brief") {
                Ok(v) => brief = Some(v),
                Err(c) => return c,
            },
            "--after" | "--prereq" => match next_val(args, &mut i, "--after") {
                Ok(v) => {
                    for part in v.split(',') {
                        let p = part.trim();
                        if !p.is_empty() {
                            prereqs.push(p.to_string());
                        }
                    }
                }
                Err(c) => return c,
            },
            "--repairs" => match next_val(args, &mut i, "--repairs") {
                Ok(v) => repairs = Some(v),
                Err(c) => return c,
            },
            "--path" => match next_val(args, &mut i, "--path") {
                Ok(v) => paths.push(v),
                Err(c) => return c,
            },
            "--base" => match next_val(args, &mut i, "--base") {
                Ok(v) => base_commit = Some(v),
                Err(c) => return c,
            },
            "--zone" => match next_val(args, &mut i, "--zone") {
                Ok(v) => zone = Zone::parse(&v),
                Err(c) => return c,
            },
            "--work-kind" => match next_val(args, &mut i, "--work-kind") {
                Ok(v) => work_kind = WorkKind::parse(&v),
                Err(c) => return c,
            },
            "--id" => match next_val(args, &mut i, "--id") {
                Ok(v) => explicit_id = Some(v),
                Err(c) => return c,
            },
            "--state-dir" | "--ledger-dir" => match next_val(args, &mut i, "--state-dir") {
                Ok(v) => state_dir = Some(PathBuf::from(v)),
                Err(c) => return c,
            },
            "--json" => json = true,
            other => {
                eprintln!("cida ledger add-slice: unexpected argument '{other}'");
                return 2;
            }
        }
        i += 1;
    }

    let Some(repo) = repo else {
        eprintln!("cida ledger add-slice: --repo <host/org/repo> is required");
        return 2;
    };
    let repo = match full_repo(&repo) {
        Ok(repo) => repo,
        Err(e) => {
            eprintln!("cida ledger add-slice: {e}");
            return 2;
        }
    };
    // Only a person opens a red main: no planner and no builder runs outside a job.
    if repairs.is_some() && std::env::var_os("CIDA_ITEM_ID").is_some() {
        eprintln!("cida ledger add-slice: --repairs is not for a job to set");
        return 2;
    }
    let (Some(zone), Some(work_kind)) = (zone, work_kind) else {
        eprintln!(
            "cida ledger add-slice: --zone <public|private|confidential> and --work-kind \
             <act|agentic-coding|closed-set-decision|code-review|planning> are required"
        );
        return 2;
    };
    let title = title.unwrap_or_else(|| format!("slice for {repo}"));
    let ledger = open_ledger(state_dir);
    match ledger.add_slice_on(
        &repo,
        &title,
        order_id.as_deref(),
        brief.as_deref(),
        &prereqs,
        base_commit.as_deref(),
        explicit_id.as_deref(),
        SliceClass { zone, work_kind },
        &paths,
        repairs.as_deref(),
        current_epoch(),
    ) {
        Ok(item) => {
            if json {
                print_json(&item)
            } else {
                println!("{} {} {} {}", item.id, item.kind, item.state, item.repo);
                0
            }
        }
        Err(e) => report_err(e),
    }
}

fn cmd_show(args: &[String]) -> i32 {
    let mut item_id = None;
    let mut state_dir = None;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--state-dir" | "--ledger-dir" => match next_val(args, &mut i, "--state-dir") {
                Ok(v) => state_dir = Some(PathBuf::from(v)),
                Err(c) => return c,
            },
            "--json" => json = true,
            other if other.starts_with('-') => {
                eprintln!("cida ledger show: unknown flag '{other}'");
                return 2;
            }
            pos => {
                if item_id.is_some() {
                    eprintln!("cida ledger show: unexpected extra argument '{pos}'");
                    return 2;
                }
                item_id = Some(pos.to_string());
            }
        }
        i += 1;
    }

    let Some(id) = item_id else {
        eprintln!("cida ledger show: <item-id> is required");
        return 2;
    };
    let ledger = open_ledger(state_dir);
    match ledger.get(&id) {
        Ok(Some(item)) => {
            if json {
                print_json(&item)
            } else {
                print_item_human(&item);
                print_context(&ledger, &item);
                0
            }
        }
        Ok(None) => {
            eprintln!("cida ledger: item not found: {id}");
            1
        }
        Err(e) => report_err(e),
    }
}

/// What an item's own record does not say: where a reader gets its commit, and the way of an
/// order.
fn print_context(ledger: &Ledger, item: &WorkItem) {
    let commit = match &item.details {
        ItemDetails::Review(d) => Some(&d.tip_commit),
        ItemDetails::Check(d) => Some(&d.commit_id),
        ItemDetails::Landing(d) => Some(&d.commit_id),
        _ => None,
    };
    if let Some(commit) = commit {
        // The ledger names a repository with its forge host; what is kept, without.
        let name = match item.repo.split('/').collect::<Vec<_>>()[..] {
            [_, org, repo] => format!("{org}/{repo}"),
            _ => item.repo.clone(),
        };
        let kept = keep::kept_repository(&keep::default_work_root(), &name);
        println!(
            "read it: git clone {0} read && git -C read fetch {0} {commit} && git -C read checkout {commit}",
            kept.display()
        );
    }
    if item.kind != ItemKind::Order {
        return;
    }
    let Ok(mut items) = ledger.list(None, None, None, Some(&item.id)) else {
        return;
    };
    items.retain(|other| other.id != item.id);
    items.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
    println!("items (start, end, result):");
    for other in &items {
        let end = match other.state {
            ItemState::Terminal => peaks::format_iso8601_utc(other.updated_at),
            _ => "-".to_string(),
        };
        println!(
            "  {}\t{}\t{end}\t{}",
            other.id,
            peaks::format_iso8601_utc(other.created_at),
            result_of(ledger, other)
        );
    }
}

/// An item's result in a list, or what it waits for.
fn result_of(ledger: &Ledger, item: &WorkItem) -> String {
    match (&item.outcome, item.state) {
        // "passed" reads as if the check had passed.
        (Some(Outcome::Passed { .. }), _) => "handed in".to_string(),
        (Some(outcome), _) => outcome.label().to_string(),
        (None, ItemState::Waiting | ItemState::Held) => ledger
            .why(&item.id, current_epoch())
            .map_or_else(|_| "-".to_string(), |why| why.summary),
        (None, _) => "-".to_string(),
    }
}

fn print_item_human(item: &WorkItem) {
    println!("id: {}", item.id);
    println!("kind: {}", item.kind);
    println!("repo: {}", item.repo);
    println!("state: {}", item.state);
    if let Some(o) = &item.order_id {
        println!("order: {o}");
    }
    if let Some(s) = &item.slice_id {
        println!("slice: {s}");
    }
    if let Some(p) = &item.parent_id {
        println!("parent: {p}");
    }
    if !item.prerequisites.is_empty() {
        println!("prerequisites: {}", item.prerequisites.join(", "));
    }
    if let Some(l) = &item.lease {
        println!(
            "lease: {} until {}",
            l.holder,
            lease_end(l.expires_at, current_epoch())
        );
    } else if let Some(l) = &item.last_lease {
        println!(
            "last holder: {} (lease until {})",
            l.holder,
            local_time(l.expires_at)
        );
    }
    if let Some(h) = &item.hold {
        println!(
            "hold: {} (owner={}, since={})",
            h.reason,
            h.owner.as_deref().unwrap_or("-"),
            h.since
        );
    }
    if let Some(a) = &item.abandoning {
        println!(
            "given up: {} (by={}, since={}), its running jobs end first",
            a.reason, a.by, a.since
        );
    }
    if let Some(o) = &item.outcome {
        println!("outcome: {}", o.label());
    }
    if !item.successor_ids.is_empty() {
        println!("successors: {}", item.successor_ids.join(", "));
    }
    match &item.details {
        ItemDetails::Order(d) => {
            println!("title: {}", d.title);
            println!("plan_empty: {}", d.plan_empty);
            if !d.commissioned_slices.is_empty() {
                println!("commissioned_slices: {}", d.commissioned_slices.join(", "));
            }
            if let Some(r) = &d.replan_of {
                println!("replan_of: {r}");
            }
            if let Some(r) = &d.requested_by {
                println!("requested_by: {r}");
            }
        }
        ItemDetails::Slice(d) => {
            println!("title: {}", d.title);
            if let Some(b) = &d.brief {
                println!("brief: {b}");
            }
            println!("failure_streak: {}", d.failure_streak);
            println!("source_tier: {}", d.current_tier);
            println!("repair_rounds: {}", d.repair_rounds);
            println!("zone: {}", d.zone.map_or("-", Zone::as_str));
            println!("work_kind: {}", d.work_kind.map_or("-", WorkKind::as_str));
            if let Some(a) = &d.active_work_id {
                println!("active_work: {a}");
            }
            if let Some(c) = &d.latest_commit {
                println!("latest_commit: {c}");
            }
            if let Some(r) = &d.latest_ref {
                println!("latest_ref: {r}");
            }
            if !d.superseded_by.is_empty() {
                println!("superseded_by: {}", d.superseded_by.join(", "));
            }
            if let Some(c) = &d.landed_commit {
                println!("landed_commit: {c} (superseded while its landing ran; on main)");
            }
        }
        ItemDetails::Attempt(d) => {
            println!("attempt_number: {}", d.attempt_number);
            println!("failure_streak: {}", d.failure_streak);
            println!("source_tier: {}", d.source_tier);
            if let Some(b) = &d.base_commit {
                println!("base_commit: {b}");
            }
            if let Some(c) = &d.commit_id {
                println!("commit_id: {c}");
            }
            if let Some(r) = &d.commit_ref {
                println!("commit_ref: {r}");
            }
            if !d.required_commits.is_empty() {
                println!("required_commits: {}", d.required_commits.join(" "));
            }
            if let Some(s) = &d.start_commit {
                println!("start_commit: {s}");
            }
            if let Some(rev) = &d.attached_review {
                println!("attached_review: {rev}");
            }
            if let Some(log) = &d.attached_log {
                println!("attached_log: {log}");
            }
            if d.seed_empty_repo {
                println!("seed_empty_repo: true");
            }
        }
        ItemDetails::Review(d) => {
            println!("range: {}..{}", d.base_commit, d.tip_commit);
            if let Some(bm) = &d.builder_maker {
                println!("builder_maker: {bm}");
            }
            if let Some(r) = &d.reviewer {
                println!("reviewer: {r}");
            }
            if let Some(rm) = &d.reviewer_maker {
                println!("reviewer_maker: {rm}");
            }
        }
        ItemDetails::Check(d) => {
            println!("commit_id: {}", d.commit_id);
            println!("suite: {}", d.suite);
            if let Some(r) = &d.review_id {
                println!("review_id: {r}");
            }
        }
        ItemDetails::Landing(d) => {
            println!("commit_id: {}", d.commit_id);
            println!("target_branch: {}", d.target_branch);
            if let Some(q) = &d.queue_ref {
                println!("queue_ref: {q}");
            }
            if let Some(r) = &d.review_id {
                println!("review_id: {r}");
            }
            if let Some(c) = &d.check_id {
                println!("check_id: {c}");
            }
        }
    }
}

fn cmd_list(args: &[String]) -> i32 {
    let mut state_filter = None;
    let mut kind_filter = None;
    let mut repo_filter = None;
    let mut order_filter = None;
    let mut state_dir = None;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--state" => match next_val(args, &mut i, "--state") {
                Ok(v) => match ItemState::parse(&v) {
                    Some(s) => state_filter = Some(s),
                    None => {
                        eprintln!(
                            "cida ledger list: unknown state '{v}' (expected waiting|ready|running|held|terminal)"
                        );
                        return 2;
                    }
                },
                Err(c) => return c,
            },
            "--kind" => match next_val(args, &mut i, "--kind") {
                Ok(v) => match ItemKind::parse(&v) {
                    Some(k) => kind_filter = Some(k),
                    None => {
                        eprintln!(
                            "cida ledger list: unknown kind '{v}' (expected order|slice|attempt|review|check|landing)"
                        );
                        return 2;
                    }
                },
                Err(c) => return c,
            },
            "--repo" => match next_val(args, &mut i, "--repo") {
                Ok(v) => repo_filter = Some(v),
                Err(c) => return c,
            },
            "--order" => match next_val(args, &mut i, "--order") {
                Ok(v) => order_filter = Some(v),
                Err(c) => return c,
            },
            "--state-dir" | "--ledger-dir" => match next_val(args, &mut i, "--state-dir") {
                Ok(v) => state_dir = Some(PathBuf::from(v)),
                Err(c) => return c,
            },
            "--json" => json = true,
            other => {
                eprintln!("cida ledger list: unexpected argument '{other}'");
                return 2;
            }
        }
        i += 1;
    }

    // A short name stands for the full one; what an older line holds is found as it is written.
    let repo_filter = repo_filter.map(|repo| full_repo(&repo).unwrap_or(repo));
    let ledger = open_ledger(state_dir);
    match ledger.list(
        state_filter,
        kind_filter,
        repo_filter.as_deref(),
        order_filter.as_deref(),
    ) {
        Ok(items) => {
            if json {
                print_json(&items)
            } else {
                println!("id\tkind\tstate\trepository\tresult");
                for item in &items {
                    println!(
                        "{}\t{}\t{}\t{}\t{}",
                        item.id,
                        item.kind,
                        item.state,
                        item.repo,
                        result_of(&ledger, item)
                    );
                }
                0
            }
        }
        Err(e) => report_err(e),
    }
}

fn cmd_why(args: &[String]) -> i32 {
    let mut item_id = None;
    let mut state_dir = None;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--state-dir" | "--ledger-dir" => match next_val(args, &mut i, "--state-dir") {
                Ok(v) => state_dir = Some(PathBuf::from(v)),
                Err(c) => return c,
            },
            "--json" => json = true,
            other if other.starts_with('-') => {
                eprintln!("cida ledger why: unknown flag '{other}'");
                return 2;
            }
            pos => {
                if item_id.is_some() {
                    eprintln!("cida ledger why: unexpected extra argument '{pos}'");
                    return 2;
                }
                item_id = Some(pos.to_string());
            }
        }
        i += 1;
    }

    let Some(id) = item_id else {
        eprintln!("cida ledger why: <item-id> is required");
        return 2;
    };
    let ledger = open_ledger(state_dir);
    match ledger.why(&id, current_epoch()) {
        Ok(report) => {
            if json {
                print_json(&report)
            } else {
                println!(
                    "{} ({} {}): {}",
                    report.id, report.kind, report.repo, report.summary
                );
                0
            }
        }
        Err(e) => report_err(e),
    }
}

fn cmd_reconcile(args: &[String]) -> i32 {
    let mut state_dir = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--state-dir" | "--ledger-dir" => match next_val(args, &mut i, "--state-dir") {
                Ok(v) => state_dir = Some(PathBuf::from(v)),
                Err(c) => return c,
            },
            "--json" => json = true,
            other => {
                eprintln!("cida ledger reconcile: unexpected argument '{other}'");
                return 2;
            }
        }
        i += 1;
    }
    let ledger = open_ledger(state_dir);
    match ledger.reconcile(current_epoch()) {
        Ok(rep) => {
            if json {
                print_json(&rep)
            } else {
                println!(
                    "reconciled: expired={} dead_pid={} missing_successors={} landed_slices={} released_waiting={}",
                    rep.reclaimed_expired.len(),
                    rep.reclaimed_dead_pid.len(),
                    rep.created_missing_successors.len(),
                    rep.landed_slices.len(),
                    rep.released_waiting.len()
                );
                0
            }
        }
        Err(e) => report_err(e),
    }
}

fn cmd_rules(args: &[String]) -> i32 {
    let mut json = false;
    for a in args {
        match a.as_str() {
            "--json" => json = true,
            other => {
                eprintln!("cida ledger rules: unexpected argument '{other}'");
                return 2;
            }
        }
    }
    if json {
        let rows: Vec<serde_json::Value> = SUCCESSOR_TABLE
            .iter()
            .map(|r| {
                serde_json::json!({
                    "id": r.id,
                    "kind": r.kind.as_str(),
                    "outcome": r.outcome_label,
                    "successor": r.successor_label,
                    "creates_successor": r.action.creates_successor(),
                })
            })
            .collect();
        print_json(&rows)
    } else {
        print!("{}", format_rules_markdown());
        0
    }
}

fn cmd_start_slice(args: &[String]) -> i32 {
    let mut slice_id = None;
    let mut state_dir = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--state-dir" | "--ledger-dir" => match next_val(args, &mut i, "--state-dir") {
                Ok(v) => state_dir = Some(PathBuf::from(v)),
                Err(c) => return c,
            },
            "--json" => json = true,
            other if other.starts_with('-') => {
                eprintln!("cida ledger start-slice: unknown flag '{other}'");
                return 2;
            }
            pos => {
                if slice_id.is_some() {
                    eprintln!("cida ledger start-slice: unexpected extra argument '{pos}'");
                    return 2;
                }
                slice_id = Some(pos.to_string());
            }
        }
        i += 1;
    }
    let Some(sid) = slice_id else {
        eprintln!("cida ledger start-slice: <slice-id> is required");
        return 2;
    };
    let ledger = open_ledger(state_dir);
    match ledger.commission_attempt(&sid, current_epoch()) {
        Ok(att) => {
            if json {
                print_json(&att)
            } else {
                println!("{} {} {} {}", att.id, att.kind, att.state, att.repo);
                0
            }
        }
        Err(e) => report_err(e),
    }
}

fn until(item: &WorkItem) -> String {
    item.lease.as_ref().map_or_else(String::new, |lease| {
        format!(" until {}", lease_end(lease.expires_at, current_epoch()))
    })
}

fn cmd_lease(args: &[String]) -> i32 {
    let mut item_id = None;
    let mut holder = None;
    // This process is gone as soon as it has answered: a lease of its own would be taken back at
    // once. Without --pid the lease holds until it runs out.
    let mut pid = 0;
    let mut ttl = 300i64;
    let mut state_dir = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--holder" => match next_val(args, &mut i, "--holder") {
                Ok(v) => holder = Some(v),
                Err(c) => return c,
            },
            "--pid" => match next_val(args, &mut i, "--pid") {
                Ok(v) => match v.parse::<u32>() {
                    Ok(p) => pid = p,
                    Err(_) => {
                        eprintln!("cida ledger lease: invalid --pid '{v}'");
                        return 2;
                    }
                },
                Err(c) => return c,
            },
            "--ttl" => match next_val(args, &mut i, "--ttl") {
                Ok(v) => match v.parse::<i64>() {
                    Ok(t) => ttl = t,
                    Err(_) => {
                        eprintln!("cida ledger lease: invalid --ttl '{v}'");
                        return 2;
                    }
                },
                Err(c) => return c,
            },
            "--state-dir" | "--ledger-dir" => match next_val(args, &mut i, "--state-dir") {
                Ok(v) => state_dir = Some(PathBuf::from(v)),
                Err(c) => return c,
            },
            "--json" => json = true,
            other if other.starts_with('-') => {
                eprintln!("cida ledger lease: unknown flag '{other}'");
                return 2;
            }
            pos => {
                if item_id.is_some() {
                    eprintln!("cida ledger lease: unexpected extra argument '{pos}'");
                    return 2;
                }
                item_id = Some(pos.to_string());
            }
        }
        i += 1;
    }
    let (Some(id), Some(holder)) = (item_id, holder) else {
        eprintln!("cida ledger lease: <item-id> and --holder <name> are required");
        return 2;
    };
    let ledger = open_ledger(state_dir);
    match ledger.acquire_lease(&id, &holder, pid, ttl, current_epoch()) {
        Ok(item) => {
            if json {
                print_json(&item)
            } else {
                let pid = match pid {
                    0 => String::new(),
                    pid => format!(" (pid {pid})"),
                };
                println!("leased {} to {holder}{pid}{}", item.id, until(&item));
                0
            }
        }
        Err(e) => report_err(e),
    }
}

fn cmd_renew(args: &[String]) -> i32 {
    let mut item_id = None;
    let mut holder = None;
    let mut ttl = 300i64;
    let mut state_dir = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--holder" => match next_val(args, &mut i, "--holder") {
                Ok(v) => holder = Some(v),
                Err(c) => return c,
            },
            "--ttl" => match next_val(args, &mut i, "--ttl") {
                Ok(v) => match v.parse::<i64>() {
                    Ok(t) => ttl = t,
                    Err(_) => {
                        eprintln!("cida ledger renew: invalid --ttl '{v}'");
                        return 2;
                    }
                },
                Err(c) => return c,
            },
            "--state-dir" | "--ledger-dir" => match next_val(args, &mut i, "--state-dir") {
                Ok(v) => state_dir = Some(PathBuf::from(v)),
                Err(c) => return c,
            },
            "--json" => json = true,
            other if other.starts_with('-') => {
                eprintln!("cida ledger renew: unknown flag '{other}'");
                return 2;
            }
            pos => {
                if item_id.is_some() {
                    eprintln!("cida ledger renew: unexpected extra argument '{pos}'");
                    return 2;
                }
                item_id = Some(pos.to_string());
            }
        }
        i += 1;
    }
    let (Some(id), Some(holder)) = (item_id, holder) else {
        eprintln!("cida ledger renew: <item-id> and --holder <name> are required");
        return 2;
    };
    let ledger = open_ledger(state_dir);
    match ledger.renew_lease(&id, &holder, ttl, current_epoch()) {
        Ok(item) => {
            if json {
                print_json(&item)
            } else {
                println!("renewed {} for {holder}{}", item.id, until(&item));
                0
            }
        }
        Err(e) => report_err(e),
    }
}

fn cmd_release(args: &[String]) -> i32 {
    let mut item_id = None;
    let mut holder = None;
    let mut state_dir = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--holder" => match next_val(args, &mut i, "--holder") {
                Ok(v) => holder = Some(v),
                Err(c) => return c,
            },
            "--state-dir" | "--ledger-dir" => match next_val(args, &mut i, "--state-dir") {
                Ok(v) => state_dir = Some(PathBuf::from(v)),
                Err(c) => return c,
            },
            "--json" => json = true,
            other if other.starts_with('-') => {
                eprintln!("cida ledger release: unknown flag '{other}'");
                return 2;
            }
            pos => {
                if item_id.is_some() {
                    eprintln!("cida ledger release: unexpected extra argument '{pos}'");
                    return 2;
                }
                item_id = Some(pos.to_string());
            }
        }
        i += 1;
    }
    let (Some(id), Some(holder)) = (item_id, holder) else {
        eprintln!("cida ledger release: <item-id> and --holder <name> are required");
        return 2;
    };
    let ledger = open_ledger(state_dir);
    match ledger.release_lease(&id, &holder, current_epoch()) {
        Ok(item) => {
            if json {
                print_json(&item)
            } else {
                println!("released {} ({})", item.id, item.state);
                0
            }
        }
        Err(e) => report_err(e),
    }
}

fn cmd_hold(args: &[String]) -> i32 {
    let mut item_id = None;
    let mut reason = None;
    let mut owner = None;
    let mut detail = None;
    let mut state_dir = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--reason" => match next_val(args, &mut i, "--reason") {
                Ok(v) => reason = Some(v),
                Err(c) => return c,
            },
            "--owner" => match next_val(args, &mut i, "--owner") {
                Ok(v) => owner = Some(v),
                Err(c) => return c,
            },
            "--detail" => match next_val(args, &mut i, "--detail") {
                Ok(v) => detail = Some(v),
                Err(c) => return c,
            },
            "--state-dir" | "--ledger-dir" => match next_val(args, &mut i, "--state-dir") {
                Ok(v) => state_dir = Some(PathBuf::from(v)),
                Err(c) => return c,
            },
            "--json" => json = true,
            other if other.starts_with('-') => {
                eprintln!("cida ledger hold: unknown flag '{other}'");
                return 2;
            }
            pos => {
                if item_id.is_some() {
                    eprintln!("cida ledger hold: unexpected extra argument '{pos}'");
                    return 2;
                }
                item_id = Some(pos.to_string());
            }
        }
        i += 1;
    }
    let (Some(id), Some(reason)) = (item_id, reason) else {
        eprintln!("cida ledger hold: <item-id> and --reason <text> are required");
        return 2;
    };
    let ledger = open_ledger(state_dir);
    match ledger.hold(
        &id,
        &reason,
        owner.as_deref(),
        detail.as_deref(),
        current_epoch(),
    ) {
        Ok(item) => {
            if json {
                print_json(&item)
            } else if item.state == ItemState::Running {
                println!(
                    "{} is running; held from the end of this run: {reason}",
                    item.id
                );
                0
            } else {
                println!("held {}: {}", item.id, reason);
                say_still_running(&ledger, &item.id);
                0
            }
        }
        Err(e) => report_err(e),
    }
}

/// What a stop order does not reach: the jobs below `id` that run right now.
fn say_still_running(ledger: &Ledger, id: &str) {
    let Ok(state) = ledger.snapshot() else {
        return;
    };
    for item in state.items.values().filter(|item| {
        item.state == ItemState::Running
            && item.kind != ItemKind::Order
            && (item.slice_id.as_deref() == Some(id) || item.order_id.as_deref() == Some(id))
    }) {
        let end = if item.kind == ItemKind::Landing {
            "it may still publish, and the ledger then says landed"
        } else {
            "it ends first"
        };
        println!("{} {} is still running: {end}", item.kind.as_str(), item.id);
    }
}

fn cmd_unhold(args: &[String]) -> i32 {
    let mut item_id = None;
    let mut state_dir = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--state-dir" | "--ledger-dir" => match next_val(args, &mut i, "--state-dir") {
                Ok(v) => state_dir = Some(PathBuf::from(v)),
                Err(c) => return c,
            },
            "--json" => json = true,
            other if other.starts_with('-') => {
                eprintln!("cida ledger unhold: unknown flag '{other}'");
                return 2;
            }
            pos => {
                if item_id.is_some() {
                    eprintln!("cida ledger unhold: unexpected extra argument '{pos}'");
                    return 2;
                }
                item_id = Some(pos.to_string());
            }
        }
        i += 1;
    }
    let Some(id) = item_id else {
        eprintln!("cida ledger unhold: <item-id> is required");
        return 2;
    };
    let ledger = open_ledger(state_dir);
    match ledger.unhold(&id, current_epoch()) {
        Ok(item) => {
            if json {
                print_json(&item)
            } else {
                println!("unheld {} ({})", item.id, item.state);
                0
            }
        }
        Err(e) => report_err(e),
    }
}

fn cmd_plan_empty(args: &[String]) -> i32 {
    let mut order_id = None;
    let mut val = true;
    let mut state_dir = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--value" => match next_val(args, &mut i, "--value") {
                Ok(v) => match v.as_str() {
                    "true" | "1" => val = true,
                    "false" | "0" => val = false,
                    _ => {
                        eprintln!("cida ledger plan-empty: --value must be true or false");
                        return 2;
                    }
                },
                Err(c) => return c,
            },
            "--state-dir" | "--ledger-dir" => match next_val(args, &mut i, "--state-dir") {
                Ok(v) => state_dir = Some(PathBuf::from(v)),
                Err(c) => return c,
            },
            "--json" => json = true,
            other if other.starts_with('-') => {
                eprintln!("cida ledger plan-empty: unknown flag '{other}'");
                return 2;
            }
            pos => {
                if order_id.is_some() {
                    eprintln!("cida ledger plan-empty: unexpected extra argument '{pos}'");
                    return 2;
                }
                order_id = Some(pos.to_string());
            }
        }
        i += 1;
    }
    let Some(oid) = order_id else {
        eprintln!("cida ledger plan-empty: <order-id> is required");
        return 2;
    };
    let ledger = open_ledger(state_dir);
    match ledger.set_order_plan_empty(&oid, val, current_epoch()) {
        Ok(item) => {
            if json {
                print_json(&item)
            } else {
                println!("{} plan_empty={val}", item.id);
                0
            }
        }
        Err(e) => report_err(e),
    }
}

/// Replace a slice by slices that exist already, for example ones added to its replan order.
fn cmd_supersede(args: &[String]) -> i32 {
    let mut slice_id = None;
    let mut by: Vec<String> = Vec::new();
    let mut after_by = false;
    let mut state_dir = None;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--by" => match next_val(args, &mut i, "--by") {
                Ok(v) => {
                    by.push(v);
                    after_by = true;
                }
                Err(c) => return c,
            },
            "--state-dir" | "--ledger-dir" => match next_val(args, &mut i, "--state-dir") {
                Ok(v) => state_dir = Some(PathBuf::from(v)),
                Err(c) => return c,
            },
            "--json" => json = true,
            other if other.starts_with('-') => {
                eprintln!("cida ledger supersede: unknown flag '{other}'");
                return 2;
            }
            pos if after_by => by.push(pos.to_string()),
            pos if slice_id.is_none() => slice_id = Some(pos.to_string()),
            pos => {
                eprintln!("cida ledger supersede: unexpected extra argument '{pos}'");
                return 2;
            }
        }
        i += 1;
    }

    let Some(id) = slice_id.filter(|_| !by.is_empty()) else {
        eprintln!("cida ledger supersede: <slice-id> and --by <slice-id>... are required");
        return 2;
    };
    let ledger = open_ledger(state_dir);
    match ledger.record_outcome(&id, Outcome::Superseded { by }, current_epoch()) {
        Ok(res) => {
            if json {
                print_json(&res.item)
            } else {
                println!(
                    "superseded {} by {}",
                    res.item.id,
                    res.item.successor_ids.join(", ")
                );
                0
            }
        }
        Err(e) => report_err(e),
    }
}

const BUILD_BY_HAND_IN: &str = "a build result comes in by `cida hand-in`, which takes the \
     commit and keeps it";

/// A commit a caller's outcome names has to exist: what is said to have landed on the forge's
/// main, the tip of a verdict kept by a ref. The exit code when not.
fn names_a_kept_commit(ledger: &Ledger, id: &str, outcome: &Outcome) -> Result<(), i32> {
    let commit = match outcome {
        Outcome::Landed { commit_id } => commit_id,
        Outcome::Land { reviewed_tip, .. } | Outcome::Fix { reviewed_tip, .. } => reviewed_tip,
        _ => return Ok(()),
    };
    let item = match ledger.get(id) {
        Ok(Some(item)) => item,
        Ok(None) => return Err(report_err(LedgerError::NotFound(id.to_string()))),
        Err(e) => return Err(report_err(e)),
    };
    let forge_url = std::env::var("CIDA_FORGE_URL")
        .ok()
        .filter(|url| !url.trim().is_empty());
    let work_root = keep::default_work_root();
    let found = match (outcome, &forge_url) {
        (Outcome::Landed { .. }, None) => {
            eprintln!("cida ledger outcome: CIDA_FORGE_URL must name the forge");
            return Err(2);
        }
        (Outcome::Landed { .. }, Some(url)) => keep::on_main(&work_root, &item.repo, url, commit),
        _ => keep::is_kept(&work_root, &item.repo, forge_url.as_deref(), commit),
    };
    match found {
        Ok(true) => Ok(()),
        Ok(false) => {
            let missing = match outcome {
                Outcome::Landed { .. } => "main does not hold",
                _ => "no ref keeps",
            };
            eprintln!(
                "cida ledger outcome: {missing} commit '{commit}' of {}",
                item.repo
            );
            Err(1)
        }
        // Nothing is said about the commit: ask again, as after `take` and `hand-in`.
        Err(why) => {
            eprintln!("cida ledger outcome: {why}");
            Err(match why {
                keep::NotKept::Unreachable(_) => 75,
                keep::NotKept::Refused(_) => 1,
            })
        }
    }
}

fn cmd_outcome(args: &[String]) -> i32 {
    let mut item_id = None;
    let mut outcome_kind = None;
    let mut commit_id = None;
    let mut class = None;
    let mut reason = None;
    let mut reviewer = None;
    let mut reviewer_maker = None;
    let mut reviewer_kind = ReviewerKind::Model;
    let mut reviewed_base = None;
    let mut reviewed_tip = None;
    let mut session = None;
    let mut feedback = None;
    let mut log = None;
    let mut refusal = None;
    let mut queue_ref = None;
    let mut by = None;
    let mut holder = None;
    let mut state_dir = None;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--outcome" => match next_val(args, &mut i, "--outcome") {
                Ok(v) => outcome_kind = Some(v),
                Err(c) => return c,
            },
            "--commit" => match next_val(args, &mut i, "--commit") {
                Ok(v) => commit_id = Some(v),
                Err(c) => return c,
            },
            "--holder" => match next_val(args, &mut i, "--holder") {
                Ok(v) => holder = Some(v),
                Err(c) => return c,
            },
            "--ref" | "--builder" | "--builder-maker" => {
                eprintln!("cida ledger outcome: {BUILD_BY_HAND_IN}");
                return 2;
            }
            "--class" => match next_val(args, &mut i, "--class") {
                Ok(v) => class = Some(v),
                Err(c) => return c,
            },
            "--reason" => match next_val(args, &mut i, "--reason") {
                Ok(v) => reason = Some(v),
                Err(c) => return c,
            },
            "--reviewer" => match next_val(args, &mut i, "--reviewer") {
                Ok(v) => reviewer = Some(v),
                Err(c) => return c,
            },
            "--reviewer-maker" => match next_val(args, &mut i, "--reviewer-maker") {
                Ok(v) => reviewer_maker = Some(v),
                Err(c) => return c,
            },
            "--reviewer-kind" => match next_val(args, &mut i, "--reviewer-kind") {
                Ok(v) => match ReviewerKind::parse(&v) {
                    Some(k) => reviewer_kind = k,
                    None => {
                        eprintln!("cida ledger outcome: --reviewer-kind is person or model");
                        return 2;
                    }
                },
                Err(c) => return c,
            },
            "--base" => match next_val(args, &mut i, "--base") {
                Ok(v) => reviewed_base = Some(v),
                Err(c) => return c,
            },
            "--tip" => match next_val(args, &mut i, "--tip") {
                Ok(v) => reviewed_tip = Some(v),
                Err(c) => return c,
            },
            "--session" => match next_val(args, &mut i, "--session") {
                Ok(v) => session = Some(v),
                Err(c) => return c,
            },
            "--feedback" => match next_val(args, &mut i, "--feedback") {
                Ok(v) => feedback = Some(v),
                Err(c) => return c,
            },
            "--log" => match next_val(args, &mut i, "--log") {
                Ok(v) => log = Some(v),
                Err(c) => return c,
            },
            "--refusal" => match next_val(args, &mut i, "--refusal") {
                Ok(v) => refusal = Some(v),
                Err(c) => return c,
            },
            "--queue-ref" => match next_val(args, &mut i, "--queue-ref") {
                Ok(v) => queue_ref = Some(v),
                Err(c) => return c,
            },
            "--by" => match next_val(args, &mut i, "--by") {
                Ok(v) => by = Some(v),
                Err(c) => return c,
            },
            "--state-dir" | "--ledger-dir" => match next_val(args, &mut i, "--state-dir") {
                Ok(v) => state_dir = Some(PathBuf::from(v)),
                Err(c) => return c,
            },
            "--json" => json = true,
            other if other.starts_with('-') => {
                eprintln!("cida ledger outcome: unknown flag '{other}'");
                return 2;
            }
            pos => {
                if item_id.is_some() {
                    eprintln!("cida ledger outcome: unexpected extra argument '{pos}'");
                    return 2;
                }
                item_id = Some(pos.to_string());
            }
        }
        i += 1;
    }

    let (Some(id), Some(kind)) = (item_id, outcome_kind) else {
        eprintln!("cida ledger outcome: <item-id> and --outcome <kind> are required");
        return 2;
    };

    // A verdict's reviewer is who holds the lease, unless another is named; the reviewed range is
    // the review's.
    if matches!(kind.as_str(), "land" | "fix") {
        reviewer = reviewer.or_else(|| holder.clone());
        if let Ok(Some(item)) = open_ledger(state_dir.clone()).get(&id) {
            if let ItemDetails::Review(review) = item.details {
                reviewed_base = reviewed_base.or(Some(review.base_commit));
                reviewed_tip = reviewed_tip.or(Some(review.tip_commit));
            }
        }
    }

    let outcome = match kind.as_str() {
        "done" => Outcome::Done,
        "landed" => Outcome::Landed {
            commit_id: commit_id.unwrap_or_default(),
        },
        "passed" => {
            eprintln!("cida ledger outcome: {BUILD_BY_HAND_IN}");
            return 2;
        }
        "failed" => {
            let c_str = class.as_deref().unwrap_or("build");
            let Some(fc) = FailureClass::parse(c_str) else {
                eprintln!(
                    "cida ledger outcome: unknown --class '{c_str}' (expected transport|build)"
                );
                return 2;
            };
            Outcome::Failed {
                class: fc,
                reason: reason.unwrap_or_default(),
            }
        }
        "timed_out" | "timed-out" => Outcome::TimedOut {
            reason: reason.unwrap_or_else(|| "timed out".to_string()),
        },
        "land" => Outcome::Land {
            reviewer: reviewer.unwrap_or_default(),
            reviewer_kind,
            reviewer_maker: reviewer_maker.unwrap_or_default(),
            reviewed_base: reviewed_base.unwrap_or_default(),
            reviewed_tip: reviewed_tip.unwrap_or_default(),
            reviewer_session: session,
        },
        "fix" => Outcome::Fix {
            reviewer: reviewer.unwrap_or_default(),
            reviewer_kind,
            reviewer_maker: reviewer_maker.unwrap_or_default(),
            reviewed_base: reviewed_base.unwrap_or_default(),
            reviewed_tip: reviewed_tip.unwrap_or_default(),
            feedback: feedback.unwrap_or_default(),
            reviewer_session: session,
        },
        "invalid" => Outcome::Invalid {
            reason: reason.unwrap_or_else(|| "invalid review".to_string()),
        },
        "green" => Outcome::Green,
        "red" => Outcome::Red {
            log: log.unwrap_or_default(),
        },
        "refused" => {
            let r_str = refusal.as_deref().unwrap_or("check_failed");
            let Some(rr) = RefusalReason::parse(r_str) else {
                eprintln!("cida ledger outcome: unknown --refusal '{r_str}'");
                return 2;
            };
            Outcome::Refused {
                reason: rr,
                log: log.unwrap_or_default(),
            }
        }
        "queued" => Outcome::Queued {
            queue_ref: queue_ref.unwrap_or_default(),
        },
        "abandoned" => Outcome::Abandoned {
            reason: reason.unwrap_or_default(),
            by: by.unwrap_or_default(),
        },
        other => {
            eprintln!("cida ledger outcome: unknown --outcome '{other}'");
            return 2;
        }
    };

    let ledger = open_ledger(state_dir);
    if let Err(code) = names_a_kept_commit(&ledger, &id, &outcome) {
        return code;
    }
    let recorded = match &outcome {
        Outcome::Abandoned { reason, by } => {
            match ledger.request_abandon(&id, reason, by, current_epoch()) {
                Ok(Abandonment::Noted(running)) => {
                    if json {
                        return print_json(&serde_json::json!({
                            "item": id,
                            "abandoning": true,
                            "running": running,
                        }));
                    }
                    let waits = if running.is_empty() {
                        "asks whether its landing is on main".to_string()
                    } else {
                        format!(
                            "waits for {}: it ends its own jobs, lets a landing finish",
                            running.join(", ")
                        )
                    };
                    println!("{id} given up: `cida run` {waits}, then writes it as ended");
                    return 0;
                }
                Ok(Abandonment::Written(res)) => Ok(*res),
                Err(e) => Err(e),
            }
        }
        _ => ledger.record_reported(&id, holder.as_deref(), outcome, current_epoch()),
    };
    match recorded {
        Ok(res) => {
            if json {
                let doc = serde_json::json!({
                    "rule": res.rule_id,
                    "item": res.item,
                    "created": res.created,
                    "released": res.released,
                    "landed_slice": res.landed_slice,
                    "held_at_repair_bound": res.bound_reached.as_ref().map(|b| &b.slice_id),
                });
                print_json(&doc)
            } else {
                let created_ids: Vec<&str> = res.created.iter().map(|c| c.id.as_str()).collect();
                println!(
                    "{} -> {} (rule={}, created={}, released={})",
                    res.item.id,
                    res.item.outcome.as_ref().map(Outcome::label).unwrap_or("-"),
                    res.rule_id,
                    if created_ids.is_empty() {
                        "-".to_string()
                    } else {
                        created_ids.join(",")
                    },
                    if res.released.is_empty() {
                        "-".to_string()
                    } else {
                        res.released.join(",")
                    }
                );
                if let Some(bound) = &res.bound_reached {
                    println!("{} held: {}", bound.slice_id, bound.reason);
                }
                0
            }
        }
        Err(e) => report_err(e),
    }
}
