//! Preemption: the second decision of the dispatcher's job order.
//!
//! [`order`](super::order) says which waiting job is served next. This module says when a waiting
//! job must not wait for a slot to fall free by itself: a job of a higher class takes the slot of
//! a class-3 run. A pure function of the waiting jobs, the running runs and the number of free
//! slots; no I/O, no clock reads (the start time of a run comes in as an argument).
//!
//! There is no concurrency cap for class 3: the pool stays full of class-3 runs when nothing better
//! waits, so no resource limit is added. Class 3 gives way only when a better job waits.
//!
//! # The rule
//!
//! * A job of class 0, 1 or 2 that waits while no slot is free for it makes the dispatcher cancel
//!   a class-3 run and give the slot to it. The better class is served first: free slots (and the
//!   slots of runs already being cancelled) go to the waiting jobs in class order, so a class-1
//!   job is covered before a class-2 job, and only the jobs that remain uncovered cancel a run.
//! * The run that is cancelled is the one that STARTED MOST RECENTLY (the least work is lost). Its
//!   job is put back at the head of class 3 ([`Preemption::requeue`]; see
//!   [`order_requeued`](super::order_requeued)).
//! * One cancellation per waiting job. A run that is already being cancelled
//!   ([`Running::cancelling`]) owes its slot to a waiting job, so that job causes no second
//!   cancellation while the slot is not yet free.
//! * Never a run of class 0, 1 or 2, and never a release (a tag or a release workflow, whatever
//!   its class, [`Running::release`]).
//! * A run that was preempted before ([`Running::preempted`]) is not chosen again while another
//!   run that may be preempted is running, so nothing is preempted for ever. When every one of the
//!   runs that may be preempted was preempted before, the youngest of them is chosen. Runs that
//!   may never be preempted (above) do not count as "another run".
//!
//! A waiting job of class 0 ranks before class 1, so it takes a slot the same way; the rule names
//! no class below 2 as an exception.

/// A waiting job, as the dispatcher's order serves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    /// What the caller returns to find the job again.
    pub handle: String,
    /// Its class after promotion ([`effective_class`](super::effective_class)).
    pub class: u8,
}

/// A run that holds a slot.
#[derive(Debug, Clone, PartialEq)]
pub struct Running {
    /// What the caller returns to find the run (and its job) again.
    pub handle: String,
    /// The class the run was started with, after promotion.
    pub class: u8,
    /// When the run started: any monotone number, only the comparison counts. Larger is younger.
    pub started: f64,
    /// A release (a tag or a release workflow): never preempted, whatever its class.
    pub release: bool,
    /// The run was preempted before and has been started again.
    pub preempted: bool,
    /// The run is being cancelled already; its slot is owed to a waiting job.
    pub cancelling: bool,
}

/// What the dispatcher does about the waiting jobs this turn.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Preemption {
    /// The runs to cancel, in the order to cancel them (the most recently started first).
    pub cancel: Vec<String>,
    /// The cancelled runs in the order they take their place at the head of class 3: the reverse
    /// of `cancel`, as if each were put at the head one after the other, so the run that had
    /// started first goes first.
    pub requeue: Vec<String>,
}

/// Which runs to cancel so that waiting jobs of class 0, 1 or 2 get a slot.
///
/// `waiting` need not be sorted, but within a class its order is kept (the caller passes the
/// service order of [`order`](super::order)). `free_slots` counts the slots no run holds.
///
/// It knows no runner pools: the caller calls it once per pool, with only the waiting jobs and the
/// running runs of that pool, and passes as `free_slots` what the dispatcher may still start in that
/// pool now (its own target, not the pool's size). Otherwise a job waiting for one pool cancels runs
/// of another.
pub fn preempt(waiting: &[Waiting], running: &[Running], free_slots: usize) -> Preemption {
    let owed = running.iter().filter(|run| run.cancelling).count();
    let covered = free_slots + owed;
    let mut classes: Vec<u8> = waiting.iter().map(|job| job.class).collect();
    classes.sort_unstable();
    let uncovered = classes
        .iter()
        .skip(covered)
        .filter(|&&class| class <= 2)
        .count();

    let eligible = |run: &&Running| run.class == 3 && !run.release && !run.cancelling;
    let youngest = |a: &&Running, b: &&Running| {
        a.started
            .total_cmp(&b.started)
            .then_with(|| a.handle.cmp(&b.handle))
    };
    let mut fresh: Vec<&Running> = running
        .iter()
        .filter(eligible)
        .filter(|run| !run.preempted)
        .collect();
    let mut again: Vec<&Running> = running
        .iter()
        .filter(eligible)
        .filter(|run| run.preempted)
        .collect();
    fresh.sort_by(youngest);
    again.sort_by(youngest);

    let mut cancel = Vec::new();
    for _ in 0..uncovered {
        match fresh.pop().or_else(|| again.pop()) {
            Some(run) => cancel.push(run.handle.clone()),
            None => break,
        }
    }
    let requeue = cancel.iter().rev().cloned().collect();
    Preemption { cancel, requeue }
}
