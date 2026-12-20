//! `cida-order-replay`: the old dispatcher order next to the new one, over recorded queues.
//!
//! # Input
//!
//! A JSONL file, one line per dispatcher cycle (blank lines are skipped):
//!
//! ```text
//! {"time": "2026-12-20T12:31:40Z",
//!  "served": {"organization:some-org": 1766233900.0},
//!  "jobs": [ <job>, ... ]}
//! ```
//!
//! * `time` (optional, a label printed as is): when the snapshot was taken.
//! * `served` (optional): the time each scope was last served, keyed `<kind>:<name>`; any number,
//!   only the comparison counts. A scope that is absent was never served.
//! * `slots` and `running` (optional, together): the pool at that cycle, for the preemption
//!   report. `slots` (integer) is the number of slots; `running` lists the runs that hold one,
//!   each an object with `handle` (string), `class` (integer 0..3, the class it was started
//!   with), `started` (number, any monotone number; larger is younger), and the optional booleans
//!   `release` (a tag or a release workflow), `preempted` (it was preempted before) and
//!   `cancelling` (it is being cancelled; its slot is owed). The free slots are `slots` minus the
//!   runs listed. A line without them gets no preemption report.
//! * `jobs`: the waiting jobs of that cycle, each an object with
//!   * `handle` (string): any id the report prints; unique within the snapshot.
//!   * `scope_kind`, `scope_name` (strings): the scope the job is served under (`organization`
//!     or `user`, and its login).
//!   * `owner`, `repo` (strings): the repository, without the `owner/` prefix in `repo`.
//!   * `job_id` (integer): the forge's job id; larger is younger.
//!   * `event` (string): `push`, `workflow_dispatch`, `schedule`, `pull_request`, ...
//!   * `ref` (string): the full ref (`refs/heads/main`, `refs/tags/v1`, `refs/pull/3/head`).
//!   * `workflow` (string): the workflow file, or a path ending in it.
//!   * `head_sha` (string): the commit of the run.
//!   * `waited` (integer): seconds the job had waited in this snapshot.
//!   * `class_old` (integer 0..3): the class the old dispatcher gave the job.
//!   * `default_branch` (string, optional, default `main`).
//!
//! # Output
//!
//! Per snapshot: the old order (by `class_old`, then the fair order of [`super::fair_order`]),
//! the new order ([`super::order`]), and every job whose position changed with its old and new
//! class. At the end: the longest class-3 wait seen under the new classes and under the old
//! ones, so the starvation risk is measured.
//!
//! For a line with a pool the report adds one dispatcher turn of preemption
//! ([`super::preempt::preempt`]): the runs cancelled and put back at the head of class 3, and
//! the jobs that start in this turn. The replay assumes a cancelled run frees its slot within the
//! turn, so a job that is owed a slot starts in the turn that cancels for it (a dispatcher that
//! sees the slot free only one turn later starts it one turn later; a run that is still being
//! cancelled when the next turn begins is `cancelling`, and no second run is cancelled for the
//! same job). The end of the report counts the runs preempted over all lines.

use super::preempt::{preempt, Preemption, Running, Waiting};
use super::{classify, effective_class, fair_order, order, order_requeued, Job, Policy, Scope};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write;

/// One recorded dispatcher cycle.
#[derive(Debug, Clone)]
pub struct Snapshot {
    /// The `time` label, or `line <n>` when the line has none.
    pub label: String,
    pub jobs: Vec<Job>,
    /// The class the old dispatcher gave each job, by position in `jobs`.
    pub class_old: Vec<u8>,
    pub served: HashMap<Scope, f64>,
    /// The pool of that cycle, when the line has one.
    pub pool: Option<Pool>,
}

/// The slots of a cycle and the runs that hold them.
#[derive(Debug, Clone, PartialEq)]
pub struct Pool {
    pub slots: usize,
    pub running: Vec<Running>,
}

/// One dispatcher turn of preemption over a snapshot with a pool.
#[derive(Debug, Clone, PartialEq)]
pub struct Turn {
    /// The cancellations and the requeue order.
    pub preemption: Preemption,
    /// The waiting jobs that start in this turn, in the order they take the slots.
    pub started: Vec<String>,
}

/// A job whose position differs between the two orders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub handle: String,
    /// 1-based positions.
    pub old_position: usize,
    pub new_position: usize,
    pub old_class: u8,
    pub new_class: u8,
}

/// The two orders of one snapshot and what moved.
#[derive(Debug, Clone, PartialEq)]
pub struct Comparison {
    pub old: Vec<String>,
    pub new: Vec<String>,
    pub changes: Vec<Change>,
    /// The longest wait of a job that is class 3 under the new rule, and of one that was class 3
    /// under the old rule (seconds; 0 when there is none).
    pub longest_class3_new: u64,
    pub longest_class3_old: u64,
    /// The preemption turn, when the snapshot has a pool.
    pub turn: Option<Turn>,
}

fn string(v: &Value, key: &str) -> Result<String, String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("job field `{key}` is missing or not a string"))
}

fn number(v: &Value, key: &str) -> Result<u64, String> {
    v.get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("job field `{key}` is missing or not a non-negative integer"))
}

fn parse_job(v: &Value) -> Result<(Job, u8), String> {
    let class_old = number(v, "class_old")?;
    if class_old > 3 {
        return Err(format!("job field `class_old` is {class_old}, not 0..3"));
    }
    let default_branch = match v.get("default_branch") {
        None | Some(Value::Null) => "main".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(_) => return Err("job field `default_branch` is not a string".to_string()),
    };
    let job = Job {
        handle: string(v, "handle")?,
        scope: Scope {
            kind: string(v, "scope_kind")?,
            name: string(v, "scope_name")?,
        },
        owner: string(v, "owner")?,
        repo: string(v, "repo")?,
        job_id: number(v, "job_id")?,
        event: string(v, "event")?,
        git_ref: string(v, "ref")?,
        workflow: string(v, "workflow")?,
        head_sha: string(v, "head_sha")?,
        waited: number(v, "waited")?,
        default_branch,
    };
    Ok((job, class_old as u8))
}

fn parse_running(v: &Value) -> Result<Running, String> {
    let class = number(v, "class")?;
    if class > 3 {
        return Err(format!("run field `class` is {class}, not 0..3"));
    }
    let flag = |key: &str| match v.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(format!("run field `{key}` is not a boolean")),
    };
    Ok(Running {
        handle: string(v, "handle")?,
        class: class as u8,
        started: v
            .get("started")
            .and_then(Value::as_f64)
            .ok_or_else(|| "run field `started` is missing or not a number".to_string())?,
        release: flag("release")?,
        preempted: flag("preempted")?,
        cancelling: flag("cancelling")?,
    })
}

fn parse_pool(value: &Value) -> Result<Option<Pool>, String> {
    let (slots, running) = (value.get("slots"), value.get("running"));
    if slots.is_none() && running.is_none() {
        return Ok(None);
    }
    let slots = slots
        .and_then(Value::as_u64)
        .ok_or("`slots` is missing or not a non-negative integer (it comes with `running`)")?;
    let running = running
        .and_then(Value::as_array)
        .ok_or("`running` is missing or not a list (it comes with `slots`)")?
        .iter()
        .map(parse_running)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Some(Pool {
        slots: slots as usize,
        running,
    }))
}

/// Parse the JSONL input described in the module documentation.
pub fn parse(input: &str) -> Result<Vec<Snapshot>, String> {
    let mut out = Vec::new();
    for (index, line) in input.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let at = |e: String| format!("line {}: {e}", index + 1);
        let value: Value = serde_json::from_str(line).map_err(|e| at(e.to_string()))?;
        let label = value
            .get("time")
            .and_then(Value::as_str)
            .map_or_else(|| format!("line {}", index + 1), str::to_string);
        let raw = value
            .get("jobs")
            .and_then(Value::as_array)
            .ok_or_else(|| at("`jobs` is missing or not a list".to_string()))?;
        let mut jobs = Vec::new();
        let mut class_old = Vec::new();
        for item in raw {
            let (job, old) = parse_job(item).map_err(&at)?;
            jobs.push(job);
            class_old.push(old);
        }
        let mut served = HashMap::new();
        if let Some(map) = value.get("served").and_then(Value::as_object) {
            for (key, time) in map {
                let (kind, name) = key
                    .split_once(':')
                    .ok_or_else(|| at(format!("`served` key `{key}` is not <kind>:<name>")))?;
                let time = time
                    .as_f64()
                    .ok_or_else(|| at(format!("`served` value of `{key}` is not a number")))?;
                served.insert(Scope::new(kind, name), time);
            }
        }
        let pool = parse_pool(&value).map_err(&at)?;
        out.push(Snapshot {
            label,
            jobs,
            class_old,
            served,
            pool,
        });
    }
    Ok(out)
}

/// The old order: by `class_old`, then the fair order within each class.
pub fn old_order(snapshot: &Snapshot) -> Vec<String> {
    let mut groups: BTreeMap<u8, Vec<&Job>> = BTreeMap::new();
    for (job, class) in snapshot.jobs.iter().zip(&snapshot.class_old) {
        groups.entry(*class).or_default().push(job);
    }
    groups
        .values()
        .flat_map(|group| fair_order(group, &snapshot.served))
        .collect()
}

/// Both orders of one snapshot and the jobs that moved.
pub fn compare(snapshot: &Snapshot, policy: &Policy) -> Comparison {
    let old = old_order(snapshot);
    let new = order(&snapshot.jobs, policy, &snapshot.served);
    let position =
        |list: &[String], handle: &str| list.iter().position(|h| h == handle).map_or(0, |p| p + 1);
    let mut changes = Vec::new();
    let mut longest_class3_new = 0;
    let mut longest_class3_old = 0;
    for (job, old_class) in snapshot.jobs.iter().zip(&snapshot.class_old) {
        let new_class = effective_class(job, policy);
        let old_position = position(&old, &job.handle);
        let new_position = position(&new, &job.handle);
        if old_position != new_position {
            changes.push(Change {
                handle: job.handle.clone(),
                old_position,
                new_position,
                old_class: *old_class,
                new_class,
            });
        }
        if classify(job, policy) == 3 {
            longest_class3_new = longest_class3_new.max(job.waited);
        }
        if *old_class == 3 {
            longest_class3_old = longest_class3_old.max(job.waited);
        }
    }
    changes.sort_by_key(|c| c.new_position);
    let turn = snapshot
        .pool
        .as_ref()
        .map(|pool| turn(snapshot, pool, policy));
    Comparison {
        old,
        new,
        changes,
        longest_class3_new,
        longest_class3_old,
        turn,
    }
}

/// One dispatcher turn: the preemption, then the waiting jobs take the free slots in the new
/// order (the slots of the cancelled runs and of the runs already being cancelled included).
fn turn(snapshot: &Snapshot, pool: &Pool, policy: &Policy) -> Turn {
    let first = order(&snapshot.jobs, policy, &snapshot.served);
    let class_of: HashMap<&str, u8> = snapshot
        .jobs
        .iter()
        .map(|job| (job.handle.as_str(), effective_class(job, policy)))
        .collect();
    let waiting: Vec<Waiting> = first
        .iter()
        .map(|handle| Waiting {
            handle: handle.clone(),
            class: class_of[handle.as_str()],
        })
        .collect();
    let free = pool.slots.saturating_sub(pool.running.len());
    let preemption = preempt(&waiting, &pool.running, free);
    let owed = pool.running.iter().filter(|run| run.cancelling).count();
    let slots = free + owed + preemption.cancel.len();
    let started = order_requeued(
        &snapshot.jobs,
        policy,
        &snapshot.served,
        &preemption.requeue,
    )
    .into_iter()
    .take(slots)
    .collect();
    Turn {
        preemption,
        started,
    }
}

/// Parse `input` and print the report for every snapshot.
pub fn run(input: &str, policy: &Policy) -> Result<String, String> {
    let snapshots = parse(input)?;
    let mut text = String::new();
    let mut longest_new = (0, String::new());
    let mut longest_old = (0, String::new());
    let mut preempted_total = 0;
    let mut turns = 0;
    for (index, snapshot) in snapshots.iter().enumerate() {
        let cmp = compare(snapshot, policy);
        let _ = writeln!(
            text,
            "snapshot {} ({}): {} waiting",
            index + 1,
            snapshot.label,
            snapshot.jobs.len()
        );
        let _ = writeln!(text, "  old order: {}", cmp.old.join(" "));
        let _ = writeln!(text, "  new order: {}", cmp.new.join(" "));
        if cmp.changes.is_empty() {
            let _ = writeln!(text, "  no job changed its position");
        }
        for c in &cmp.changes {
            let _ = writeln!(
                text,
                "  {}: position {} -> {}, class {} -> {}",
                c.handle, c.old_position, c.new_position, c.old_class, c.new_class
            );
        }
        if let Some(turn) = &cmp.turn {
            turns += 1;
            preempted_total += turn.preemption.cancel.len();
            let _ = writeln!(
                text,
                "  preempted: {}",
                list_or_none(&turn.preemption.cancel)
            );
            let _ = writeln!(
                text,
                "  put back at the head of class 3: {}",
                list_or_none(&turn.preemption.requeue)
            );
            let _ = writeln!(text, "  started this turn: {}", list_or_none(&turn.started));
        }
        if cmp.longest_class3_new > longest_new.0 {
            longest_new = (cmp.longest_class3_new, snapshot.label.clone());
        }
        if cmp.longest_class3_old > longest_old.0 {
            longest_old = (cmp.longest_class3_old, snapshot.label.clone());
        }
    }
    let _ = writeln!(
        text,
        "longest class-3 wait seen, new classes: {} s (snapshot {})",
        longest_new.0,
        or_none(&longest_new.1)
    );
    let _ = writeln!(
        text,
        "longest class-3 wait seen, old classes: {} s (snapshot {})",
        longest_old.0,
        or_none(&longest_old.1)
    );
    if turns > 0 {
        let _ = writeln!(
            text,
            "preempted runs: {preempted_total} (over {turns} snapshots with a pool)"
        );
    }
    Ok(text)
}

fn list_or_none(list: &[String]) -> String {
    if list.is_empty() {
        "none".to_string()
    } else {
        list.join(" ")
    }
}

fn or_none(label: &str) -> &str {
    if label.is_empty() {
        "none"
    } else {
        label
    }
}
