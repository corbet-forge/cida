//! `cida::order`: the job order of the runner dispatcher, "landing checks first".
//!
//! A pure function of the waiting jobs: no I/O and no clock reads. The wait of a job comes in as
//! an argument ([`Job::waited`], seconds).
//!
//! # Classes
//!
//! [`classify`] gives every waiting job a class from 0 (served first) to 3:
//!
//! | Class | What |
//! |---|---|
//! | 0 | delivery of an infrastructure repository ([`Policy::infra_repositories`]): its default-branch events, `queue/` and `queue-batch/` refs, dispatches, schedules and releases, and a run that cannot be read; its other jobs fall through to the rules below |
//! | 1 | a landing waits on it: a push to the default branch, a queue batch (`queue-batch/...`), a release (a tag, or a `release.yml` / `release.yaml` workflow, however it was started) |
//! | 2 | any other push run of a priority organisation ([`Policy::priority_organisations`]), and any `workflow_dispatch` run in such an organisation (a landing can wait on one, for example a probe) |
//! | 3 | everything else: every other `workflow_dispatch` (first runs, census runs), schedules, pushes of other organisations, the update bot's `renovate/` branches and pull requests |
//!
//! The dispatch-class vectors describe the first step, applied to the current dispatcher (only its
//! dispatch rule changes there); this module implements the full rule of the slice, so a schedule
//! and a push to another branch outside the priority organisations are class 3 here.
//!
//! An infrastructure repository's job is class 0 only for a delivery event: any event on the
//! default branch, a ref under `queue/` or `queue-batch/`, a `workflow_dispatch`, a `schedule`, a
//! release (a tag or a `release.yml` / `release.yaml` workflow), or a run that cannot be read (a
//! [`Job`] whose `event` is empty). Its other jobs are ranked like any other repository's: a push
//! to another branch is class 2 when its organisation is a priority organisation, a pull request
//! or the update bot's `renovate/` branch is class 3.
//!
//! A first run is a dispatch like the check a landing waits on; nothing in the event tells them
//! apart. A dispatch therefore never reaches class 1 (unless it is a release), and the
//! priority organisations decide how far up it goes.
//!
//! Pull requests keep their place at the bottom of class 3: [`order`] serves every other class-3
//! job before the first pull request.
//!
//! # Promotion
//!
//! With `promotion_age = Some(a)`, a class-3 job that waited more than `a` seconds is ranked as
//! class 2 (never higher). A promoted job is an ordinary member of class 2; the pull request rule
//! applies to unpromoted class-3 jobs only. `None` means no promotion. The age is derived, not
//! given: [`promotion_age_from`] takes the class-1 waits of a recorded window.
//!
//! # Order
//!
//! [`order`] serves class by class (after promotion). Within a class the scopes take turns
//! (round-robin); each scope serves its jobs oldest first by job id; the scopes are ranked by the
//! time they were last served (a scope never served first), ties by their oldest job.
//!
//! # Preemption
//!
//! The second decision is [`preempt::preempt`]: when a job of class 0, 1 or 2 waits and no slot is
//! free, the class-3 run that started most recently is cancelled and its job goes back to the head
//! of class 3 ([`order_requeued`]). The rule and its limits are in the docs of [`preempt`].
//!
//! [`replay`] reads recorded queue snapshots and puts the old order next to the new one.

pub mod preempt;
pub mod replay;

use std::collections::{BTreeMap, BTreeSet, HashMap};

/// The shortest recorded window, in seconds, from which a promotion age is derived (six hours).
pub const MIN_WINDOW_SECS: u64 = 6 * 60 * 60;

/// The unit that is served in turn: the account or organisation a job's repository belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Scope {
    /// `user` or `organization`, as the forge names the kind.
    pub kind: String,
    /// The login of the account or organisation.
    pub name: String,
}

impl Scope {
    /// A scope from its kind and name.
    pub fn new(kind: &str, name: &str) -> Scope {
        Scope {
            kind: kind.to_string(),
            name: name.to_string(),
        }
    }
}

/// One waiting job.
#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    /// What the caller returns to find the job again; [`order`] hands these back.
    pub handle: String,
    pub scope: Scope,
    /// The owner of the repository (an organisation or an account).
    pub owner: String,
    /// The repository name without its owner.
    pub repo: String,
    /// The forge's id of the job; a larger id is a younger job.
    pub job_id: u64,
    /// The event of its run: `push`, `workflow_dispatch`, `schedule`, `pull_request`, ...
    /// Empty when the run could not be read.
    pub event: String,
    /// The full ref of the run: `refs/heads/main`, `refs/tags/v1`, `refs/pull/3/head`.
    pub git_ref: String,
    /// The workflow file: `ci.yml`, or a path ending in it.
    pub workflow: String,
    /// The commit the run is for.
    pub head_sha: String,
    /// Seconds the job has waited so far.
    pub waited: u64,
    /// The name of the repository's default branch. The caller fills it in: an empty name means
    /// no branch is the default, so a push to `main` then gets neither class 1 nor class 0; there is
    /// no fallback to `main` or `master` here.
    pub default_branch: String,
}

impl Job {
    /// `owner/name` of the repository.
    pub fn repository(&self) -> String {
        format!("{}/{}", self.owner, self.repo)
    }

    fn is_pull_request(&self) -> bool {
        self.event.starts_with("pull_request")
    }

    fn is_unreadable(&self) -> bool {
        self.event.is_empty()
    }

    /// The branch of the ref, empty for any other kind of ref.
    fn branch(&self) -> &str {
        self.git_ref.strip_prefix("refs/heads/").unwrap_or("")
    }

    fn is_on_default_branch(&self) -> bool {
        !self.branch().is_empty() && self.branch() == self.default_branch
    }

    fn is_queue_ref(&self) -> bool {
        self.branch().starts_with("queue/") || self.branch().starts_with("queue-batch/")
    }

    fn is_release(&self) -> bool {
        self.git_ref.starts_with("refs/tags/") || self.is_release_workflow()
    }

    /// An infrastructure repository's job that is delivery: class 0.
    fn is_delivery(&self) -> bool {
        if self.is_unreadable() {
            return true;
        }
        if self.is_pull_request() {
            return false;
        }
        self.is_on_default_branch()
            || self.is_queue_ref()
            || self.is_release()
            || matches!(self.event.as_str(), "workflow_dispatch" | "schedule")
    }

    fn is_release_workflow(&self) -> bool {
        let file = self.workflow.rsplit('/').next().unwrap_or("");
        file == "release.yml" || file == "release.yaml"
    }
}

/// What the order needs to know besides the jobs. The caller reads these from its declaration.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Policy {
    /// Repositories of the infrastructure, as `owner/name`: their delivery jobs are class 0.
    pub infra_repositories: BTreeSet<String>,
    /// Organisations whose ordinary push runs are class 2.
    pub priority_organisations: BTreeSet<String>,
    /// Seconds after which a class-3 job is ranked as class 2; `None` = no promotion.
    pub promotion_age: Option<u64>,
}

/// The class of a job, 0 (first) to 3, before any promotion.
pub fn classify(job: &Job, policy: &Policy) -> u8 {
    if job.is_delivery() && policy.infra_repositories.contains(&job.repository()) {
        return 0;
    }
    if job.is_pull_request() {
        return 3;
    }
    if job.is_release_workflow() {
        return 1;
    }
    match job.event.as_str() {
        "push" => classify_push(job, policy),
        "workflow_dispatch" if policy.priority_organisations.contains(&job.owner) => 2,
        _ => 3,
    }
}

fn classify_push(job: &Job, policy: &Policy) -> u8 {
    if job.git_ref.starts_with("refs/tags/") {
        return 1;
    }
    let branch = job.branch();
    if branch.starts_with("queue-batch/") || job.is_on_default_branch() {
        return 1;
    }
    if branch.starts_with("renovate/") {
        return 3;
    }
    if policy.priority_organisations.contains(&job.owner) {
        2
    } else {
        3
    }
}

/// The class a job is ranked by: [`classify`], then the promotion of an old class-3 job to 2.
pub fn effective_class(job: &Job, policy: &Policy) -> u8 {
    let class = classify(job, policy);
    match policy.promotion_age {
        Some(age) if class == 3 && job.waited > age => 2,
        _ => class,
    }
}

/// The promotion age from a recorded window: the longest wait a class-1 job had in it.
///
/// `class1_waits` are the waits, in seconds, of the class-1 jobs seen in the window;
/// `window_secs` is the length of the recorded window. `None` while the window holds less than
/// [`MIN_WINDOW_SECS`] (six hours), and when the window saw no class-1 job.
pub fn promotion_age_from(class1_waits: &[u64], window_secs: u64) -> Option<u64> {
    if window_secs < MIN_WINDOW_SECS {
        return None;
    }
    class1_waits.iter().copied().max()
}

/// Round-robin across scopes: each scope serves its jobs oldest first (by job id); the scopes
/// are ranked by the time they were last served (never served first), ties by their oldest job.
/// Returns the handles in service order.
pub fn fair_order(jobs: &[&Job], served: &HashMap<Scope, f64>) -> Vec<String> {
    let mut by_scope: BTreeMap<&Scope, Vec<&Job>> = BTreeMap::new();
    for job in jobs {
        by_scope.entry(&job.scope).or_default().push(job);
    }
    for list in by_scope.values_mut() {
        list.sort_by_key(|job| job.job_id);
    }
    let mut scopes: Vec<(&Scope, Vec<&Job>)> = by_scope.into_iter().collect();
    scopes.sort_by(|(a, a_jobs), (b, b_jobs)| {
        let a_served = served.get(*a).copied().unwrap_or(f64::NEG_INFINITY);
        let b_served = served.get(*b).copied().unwrap_or(f64::NEG_INFINITY);
        a_served
            .total_cmp(&b_served)
            .then(a_jobs[0].job_id.cmp(&b_jobs[0].job_id))
    });
    let longest = scopes.iter().map(|(_, list)| list.len()).max().unwrap_or(0);
    let mut out = Vec::with_capacity(jobs.len());
    for round in 0..longest {
        for (_, list) in &scopes {
            if let Some(job) = list.get(round) {
                out.push(job.handle.clone());
            }
        }
    }
    out
}

/// The order the dispatcher serves the waiting jobs in, as their handles.
///
/// Class by class (after promotion); in class 3, pull requests after every other job; within
/// each of those groups [`fair_order`]. `served` maps a scope to the time it was last served
/// (any monotone number: only the comparison counts).
pub fn order(jobs: &[Job], policy: &Policy, served: &HashMap<Scope, f64>) -> Vec<String> {
    order_requeued(jobs, policy, served, &[])
}

/// [`order`] with the runs a preemption cancelled put back: the jobs of `requeued` that are
/// waiting in class 3 (and are not pull requests) are served first within class 3, in the order
/// of `requeued` ([`preempt::Preemption::requeue`]); everything else is as in [`order`].
pub fn order_requeued(
    jobs: &[Job],
    policy: &Policy,
    served: &HashMap<Scope, f64>,
    requeued: &[String],
) -> Vec<String> {
    let mut groups: BTreeMap<(u8, u8), Vec<&Job>> = BTreeMap::new();
    for job in jobs {
        let class = effective_class(job, policy);
        let bottom = u8::from(class == 3 && job.is_pull_request());
        groups.entry((class, bottom)).or_default().push(job);
    }
    let mut out = Vec::with_capacity(jobs.len());
    for ((class, bottom), group) in &groups {
        if (*class, *bottom) != (3, 0) {
            out.extend(fair_order(group, served));
            continue;
        }
        let head: Vec<&String> = requeued
            .iter()
            .filter(|handle| group.iter().any(|job| &job.handle == *handle))
            .collect();
        out.extend(head.iter().map(|handle| (*handle).clone()));
        let rest: Vec<&Job> = group
            .iter()
            .copied()
            .filter(|job| !head.contains(&&job.handle))
            .collect();
        out.extend(fair_order(&rest, served));
    }
    out
}
