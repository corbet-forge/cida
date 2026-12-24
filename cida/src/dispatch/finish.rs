//! Turning a finished job into its ledger outcome. Nothing a job did is thrown away: while the
//! ledger cannot take the outcome, the completion is kept and recorded again every tick.

use super::adopt::given_up;
use super::config::{
    item_env_vars, read_result_file, resolve_execution_outcome, KindExecutor, ResultPayload,
};
use super::holds::EngineFaultEvent;
use super::probe::{self, Answer};
use super::{classify_failure_reason, jobs, Dispatcher, JobCompletion, RunningJob};
use crate::admit::peaks;
use crate::admit::reservations::{self, now_epoch};
use crate::ledger::model::{
    FailureClass, ItemDetails, ItemKind, ItemState, LedgerError, Outcome, RefusalReason, WorkItem,
};
use crate::ledger::{abandoning, dropped, OutcomeResult};
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};

/// The outcome could not be stored; try again later.
pub(super) struct NotStored;

/// What the target branch said of a landing that ended with nothing to go by.
pub(super) enum Published {
    Recorded,
    No,
    /// No answer, and nothing else would ever ask again.
    Unanswered,
}

/// A landing's script may end without a word: its log says what came of it and what follows.
fn say_in_log(log: &Path, outcome: &Outcome, result: &OutcomeResult) {
    let next: Vec<String> = result
        .created
        .iter()
        .map(|item| format!("{} {}", item.kind, item.id))
        .chain(result.released.iter().map(|id| format!("{id} is free")))
        .collect();
    let next = if next.is_empty() {
        "nothing".to_string()
    } else {
        next.join(", ")
    };
    let written = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .and_then(|mut log| writeln!(log, "cida: {}; next: {next}", outcome.label()));
    if let Err(e) = written {
        eprintln!("cida run: cannot write to a landing's log: {e}");
    }
}

fn storage(error: &LedgerError) -> bool {
    matches!(error, LedgerError::Io(_) | LedgerError::Corrupt(_))
}

impl Dispatcher {
    pub(super) fn handle_completion(&mut self, done: JobCompletion) {
        let Some(mut job) = self.active_jobs.remove(&done.item_id) else {
            return;
        };
        if let Some(handle) = job.watcher.take() {
            let _ = handle.join();
        }
        self.stats.completed += 1;
        if done.timed_out {
            self.stats.timed_out += 1;
        }
        let now = reservations::now_epoch();
        let unstored = self.finish(&job, &done).is_err();
        // After the outcome is in the ledger: the run time may wait for the gate.
        if done.exit_code == 0 && !done.timed_out {
            if let Err(e) = self
                .places
                .ran(&done.item_id, &self.opts.admit_settings, now)
            {
                eprintln!("cida run: the run time is not recorded: {e}");
            }
        }
        if unstored {
            self.unfinished.push((job, done));
        }
    }

    /// Record again what the ledger could not take.
    pub(super) fn retry_unfinished(&mut self) {
        for (job, done) in std::mem::take(&mut self.unfinished) {
            let wait = job.ask_again_at.get().is_some_and(|at| Instant::now() < at);
            if wait || self.finish(&job, &done).is_err() {
                self.unfinished.push((job, done));
            }
        }
    }

    /// Ask a `landed` or `kept` question about an item.
    pub(super) fn ask(&self, argv: &[String], item: &WorkItem, extra: &[(&str, &str)]) -> Answer {
        let state = self.ledger.snapshot().ok();
        let slice = item
            .slice_id
            .as_deref()
            .and_then(|id| state.as_ref()?.items.get(id));
        let unused = self.opts.state_dir.join("results").join("probe");
        let mut env = item_env_vars(item, slice, &unused, &self.opts.ledger_dir);
        env.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        let timeout = Duration::from_secs(self.opts.config.defaults.probe_timeout_secs);
        probe::ask(argv, &env, timeout)
    }

    /// Release what a job held once its end is dealt with.
    pub(super) fn close_job(&mut self, job: &RunningJob) {
        if job.kind == ItemKind::Landing
            && self.active_publications.get(&job.repo) == Some(&job.record.item_id)
        {
            self.active_publications.remove(&job.repo);
        }
        // Whatever the job left behind in its unit ends with it.
        job.record.stop_unit(&self.opts.systemctl);
        let _ = reservations::remove_id(
            &self.opts.state_dir,
            &self.boot_id,
            &job.record.reservation_id,
        );
        jobs::remove(&self.opts.ledger_dir, &job.record.item_id);
    }

    /// A landing that ran may have published, whatever became of its job or its slice: before it
    /// is counted lost or forgotten, the target branch is asked. A landing of a slice that is
    /// still wanted is asked about again before it starts; one that is given up is not.
    pub(super) fn published_after_all(&mut self, item: &WorkItem) -> Result<Published, NotStored> {
        let Some(landed) = self
            .opts
            .config
            .executor_for(ItemKind::Landing)
            .and_then(|e| e.landed.clone())
        else {
            return Ok(Published::No);
        };
        match self.ask(&landed, item, &[]) {
            Answer::Yes => {}
            Answer::Unknown if self.slice_given_up(item) || self.being_abandoned(item) => {
                return Ok(Published::Unanswered)
            }
            Answer::No | Answer::Unknown => return Ok(Published::No),
        }
        let now = now_epoch();
        match self.ledger.landed_after_all(&item.id, now) {
            Ok(result) => {
                for notice in &result.notices {
                    let fault = event(
                        notice.event,
                        &notice.slice_id,
                        item.kind,
                        &item.repo,
                        &notice.reason,
                        now,
                    );
                    self.emit_fault(&fault);
                }
            }
            Err(e) if storage(&e) => {
                eprintln!("cida run: cannot record {} as landed: {e}", item.id);
                return Err(NotStored);
            }
            Err(e) => eprintln!("cida run: cannot record {} as landed: {e}", item.id),
        }
        Ok(Published::Recorded)
    }

    fn slice_given_up(&self, item: &WorkItem) -> bool {
        item.slice_id
            .as_deref()
            .and_then(|id| self.ledger.get(id).ok().flatten())
            .is_some_and(|slice| dropped(&slice).is_some())
    }

    /// Ask again after a while, longer each time.
    fn ask_later(&self, job: &RunningJob) -> u32 {
        let asked = job.unanswered.get().saturating_add(1);
        job.unanswered.set(asked);
        let wait = self.opts.tick_duration() * (1 << asked.min(6));
        job.ask_again_at.set(Some(Instant::now() + wait));
        asked
    }

    /// A planner run that came to nothing is run once more; after the second in a row its order
    /// waits for a person, because no change of its slices would start it again by itself.
    fn planner_failed(&mut self, item: &WorkItem, why: &str) {
        let now = now_epoch();
        let d = &self.opts.config.defaults;
        let (base, max) = (d.retry_wait_secs, d.retry_wait_max_secs);
        self.memory.planned.remove(&item.id);
        if self.memory.wait(&item.id, &item.id, base, max, now) >= 2 {
            // Lifting the hold grants two new runs.
            self.memory.waits.remove(&item.id);
            let held = "its planner ran twice and came to nothing";
            match self
                .ledger
                .hold(&item.id, held, Some("cida-run"), Some(why), now)
            {
                Ok(_) => {
                    self.stats.faults += 1;
                    let fault = event("planner_failed", &item.id, item.kind, &item.repo, why, now);
                    self.emit_fault(&fault);
                }
                Err(e) => eprintln!("cida run: cannot hold {}: {e}", item.id),
            }
        }
        self.memory.save(&self.opts.ledger_dir);
    }

    /// A job that never ran (its scope could not be confirmed, or systemd did not start it) says
    /// nothing about the item: no verdict and no round, and it is tried again after a growing wait.
    fn not_started(&mut self, job: &RunningJob, item: &WorkItem, done: &JobCompletion) {
        let now = now_epoch();
        self.release(job);
        let why = format!(
            "its job never started (exit status {}), see its log",
            done.exit_code
        );
        eprintln!("cida run: {}: {why}; trying again", item.id);
        let d = &self.opts.config.defaults;
        let (limit, base, max) = (
            d.check_transport_limit,
            d.retry_wait_secs,
            d.retry_wait_max_secs,
        );
        let streak = self.memory.wait(&item.id, &item.id, base, max, now);
        // A planner that never ran has planned nothing.
        self.memory.planned.remove(&item.id);
        self.memory.save(&self.opts.ledger_dir);
        if streak == limit {
            self.stats.faults += 1;
            let fault = event("not_started", &item.id, job.kind, &job.repo, &why, now);
            self.emit_fault(&fault);
        }
    }

    /// Whether the item works for something that is given up and not yet written as ended.
    pub(super) fn being_abandoned(&self, item: &WorkItem) -> bool {
        self.ledger
            .snapshot()
            .is_ok_and(|state| abandoning(&state, item).is_some())
    }

    /// Whether the slice an item works for was abandoned or replaced.
    pub(super) fn slice_dropped(&self, item: &WorkItem) -> bool {
        item.slice_id
            .as_deref()
            .and_then(|id| self.ledger.get(id).ok().flatten())
            .is_some_and(|slice| dropped(&slice).is_some())
    }

    /// The reviewed commit is no longer kept. It is looked for a few times (what keeps it may be
    /// away for a moment); then this slice, and only this one, waits for a person.
    fn commit_lost(&mut self, job: &RunningJob, item: &WorkItem, log: &str) {
        let now = now_epoch();
        self.release(job);
        let d = &self.opts.config.defaults;
        let (limit, base, max) = (
            d.check_transport_limit,
            d.retry_wait_secs,
            d.retry_wait_max_secs,
        );
        let streak = self.memory.wait(&item.id, &item.id, base, max, now);
        if streak >= limit {
            self.memory.waits.remove(&item.id);
            let slice = item.slice_id.as_deref().unwrap_or(&item.id);
            let why = format!("its reviewed commit was not found {streak} times: {log}");
            match self.ledger.hold(slice, &why, Some("cida-run"), None, now) {
                Ok(_) => {
                    self.stats.faults += 1;
                    let fault = event("commit_lost", slice, job.kind, &job.repo, &why, now);
                    self.emit_fault(&fault);
                }
                Err(e) => eprintln!("cida run: cannot hold {slice}: {e}"),
            }
        }
        self.memory.save(&self.opts.ledger_dir);
    }

    /// Record that a run ended without a result.
    pub(super) fn lose(&mut self, item: &WorkItem, holder: &str) -> Result<(), NotStored> {
        let now = now_epoch();
        match self.ledger.lose_run(&item.id, holder, now) {
            Ok((_, Some(bound))) => {
                self.stats.faults += 1;
                let fault = event(
                    "repair_bound",
                    &item.id,
                    item.kind,
                    &item.repo,
                    &bound.reason,
                    now,
                );
                self.emit_fault(&fault);
            }
            Ok(_) => {}
            Err(e) if storage(&e) => {
                eprintln!("cida run: cannot record the lost run of {}: {e}", item.id);
                return Err(NotStored);
            }
            Err(e) => eprintln!("cida run: cannot release {}: {e}", item.id),
        }
        if item.kind == ItemKind::Order {
            self.planner_failed(item, "a run ended without a result");
        }
        Ok(())
    }

    fn release(&mut self, job: &RunningJob) {
        let _ = self
            .ledger
            .release_lease(&job.record.item_id, &job.record.holder, now_epoch());
        self.close_job(job);
    }

    fn finish(&mut self, job: &RunningJob, done: &JobCompletion) -> Result<(), NotStored> {
        let id = job.record.item_id.clone();
        let item = match self.ledger.get(&id) {
            Ok(Some(item)) => item,
            Ok(None) => {
                self.close_job(job);
                return Ok(());
            }
            Err(e) => {
                eprintln!("cida run: cannot read {id}, keeping its result: {e}");
                return Err(NotStored);
            }
        };
        let exec = self.opts.config.executor_for(job.kind).cloned();
        let given_up = given_up(&item);
        let (Some(exec), false) = (exec, item.state == ItemState::Terminal && !given_up) else {
            self.close_job(job);
            return Ok(());
        };
        // Given up while it ran: a job that did not finish is let go without a verdict.
        let unwanted = self.being_abandoned(&item);
        let cut_short = unwanted && done.exit_code != 0;
        if job.kind == ItemKind::Landing && (given_up || done.lost || cut_short) {
            match self.published_after_all(&item)? {
                Published::Unanswered => {
                    self.ask_later(job);
                    return Err(NotStored);
                }
                Published::Recorded => {
                    self.close_job(job);
                    return Ok(());
                }
                Published::No if given_up => {
                    self.close_job(job);
                    return Ok(());
                }
                Published::No if unwanted => {
                    self.release(job);
                    return Ok(());
                }
                Published::No => {}
            }
        }
        // Of a slice that is given up nothing more is wanted: a job of it that was stopped for that,
        // or failed on its own, is only let go. A landing is followed to its end.
        if job.kind != ItemKind::Landing
            && (cut_short || (done.exit_code != 0 && self.slice_dropped(&item)))
        {
            self.release(job);
            return Ok(());
        }
        if job.record.never_started() {
            self.not_started(job, &item, done);
            return Ok(());
        }
        if done.lost {
            // Ended without a trace: run it again.
            eprintln!("cida run: job of {id} ended without an exit status");
            self.lose(&item, &job.record.holder)?;
            self.close_job(job);
            return Ok(());
        }

        // The cgroup peak written by `admit enter` is authoritative.
        let cgroup_peak = fs::read_to_string(&job.record.peak_file)
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|&k| k > 0);
        let payload_res = read_result_file(&job.record.result_file);
        let payload = payload_res.as_ref().ok().and_then(|o| o.as_ref());
        // An executor that ends with status 2 could not do its work and has written why: where it
        // gives no reason itself, the reason names the log that holds it.
        let pointed = (done.exit_code == 2).then(|| pointed(payload, &job.record.log_file()));
        let payload = pointed.as_ref().or(payload);
        let peak_kib = cgroup_peak
            .or_else(|| payload.and_then(|p| p.peak_kib).filter(|&k| k > 0))
            .or_else(|| done.vm_hwm_kib.filter(|&k| k > 0));
        // A job stopped for its size left no peak of its own: what was seen of it is the peak.
        let stopped = job.stopped_for.as_ref().filter(|_| done.exit_code != 0);
        let peak_kib = peak_kib.max(stopped.map(|_| job.seen_kib));

        // "held": the executor refuses to run this item at all. That is no attempt and no verdict.
        if let Some(refusal) =
            payload.filter(|p| done.exit_code == 0 && p.outcome.as_deref() == Some("held"))
        {
            let why = refusal.reason.clone().unwrap_or_default();
            let target = match (refusal.scope.as_deref(), &item.slice_id) {
                (Some("slice"), Some(slice)) => slice,
                _ => &id,
            };
            let now = now_epoch();
            self.release(job);
            match self.ledger.hold(target, &why, Some("cida-run"), None, now) {
                Ok(_) => {
                    self.stats.faults += 1;
                    let fault = event("executor_refused", target, job.kind, &job.repo, &why, now);
                    self.emit_fault(&fault);
                }
                Err(e) => eprintln!("cida run: cannot hold {id}: {e}"),
            }
            return Ok(());
        }

        // A check stopped for its size judged nothing: it is run again.
        let not_run = stopped
            .filter(|_| job.kind == ItemKind::Check)
            .cloned()
            .or_else(|| check_not_run(&item, &exec, done, &payload_res));
        if let Some(reason) = not_run {
            self.check_again(job, &item, &reason);
            return Ok(());
        }
        let outcome = match (&done.wait_error, &payload_res) {
            _ if stopped.is_some() => stopped.map(|why| stopped_outcome(&item, why)),
            (Some(error), _) => unjudged(&item, error, &exec),
            (None, Err(error)) => unjudged(&item, error, &exec),
            (None, Ok(_)) => match resolve_execution_outcome(
                &item,
                &exec,
                done.exit_code,
                done.timed_out,
                payload,
                peak_kib,
            ) {
                Ok(outcome) => Some(outcome),
                Err(error) => unjudged(&item, &error, &exec),
            },
        };
        let Some(outcome) = outcome else {
            self.release(job);
            if job.kind == ItemKind::Order {
                let mut why = format!("its planner ended with exit status {}", done.exit_code);
                if done.exit_code == 2 {
                    why = format!("{why}, see {}", job.record.log_file().display());
                }
                self.planner_failed(&item, &why);
            }
            return Ok(());
        };
        if job.kind == ItemKind::Order && self.memory.waits.remove(&id).is_some() {
            self.memory.save(&self.opts.ledger_dir);
        }
        // No answer to "is the commit kept?" drops nothing: the question is asked again.
        let Some(outcome) = self.verified(job, &item, &exec, outcome) else {
            return Err(NotStored);
        };
        if let (
            ItemKind::Landing,
            Outcome::Refused {
                reason: RefusalReason::Lost,
                log,
            },
        ) = (job.kind, &outcome)
        {
            self.commit_lost(job, &item, log);
            return Ok(());
        }
        if let (ItemKind::Check, Some(suite)) = (job.kind, payload.and_then(|p| p.suite.as_ref())) {
            if let Err(e) = self.ledger.set_check_suite(&id, suite, now_epoch()) {
                eprintln!("cida run: cannot record the suite of {id}: {e}");
                return Err(NotStored);
            }
        }

        let now = now_epoch();
        // What our builder made may be replayed when main moves; the ledger is told it was ours.
        let recorded = if job.kind == ItemKind::Attempt {
            self.ledger
                .record_built(&id, outcome.clone(), peak_kib, now)
        } else {
            self.ledger
                .record_outcome_with_peak(&id, outcome.clone(), peak_kib, now)
        };
        let (outcome, result) = match recorded {
            Err(e @ LedgerError::LandedCommitMismatch { .. }) => {
                // Not this item's commit: refused, or it would be landed again for ever.
                let refused = Outcome::Refused {
                    reason: RefusalReason::Policy,
                    log: e.to_string(),
                };
                let result =
                    self.ledger
                        .record_outcome_with_peak(&id, refused.clone(), peak_kib, now);
                (refused, result)
            }
            Err(
                LedgerError::SameMakerReview { .. }
                | LedgerError::SameSessionReview { .. }
                | LedgerError::ReviewedTipMismatch { .. },
            ) if job.kind == ItemKind::Review => {
                let invalid = Outcome::Invalid {
                    reason: "review verdict rejected by ledger guard (reviewer not independent or \
                             tip mismatch)"
                        .to_string(),
                };
                let result =
                    self.ledger
                        .record_outcome_with_peak(&id, invalid.clone(), peak_kib, now);
                (invalid, result)
            }
            result => (outcome, result),
        };
        match result {
            Ok(result) => {
                self.plan_retry_wait(&id, &outcome, result.created.first(), now);
                if job.kind == ItemKind::Landing {
                    say_in_log(&job.record.log_file(), &outcome, &result);
                }
                if let Some(bound) = &result.bound_reached {
                    self.stats.faults += 1;
                    let fault = event(
                        "repair_bound",
                        &job.record.item_id,
                        job.kind,
                        &job.repo,
                        &bound.reason,
                        now,
                    );
                    self.emit_fault(&fault);
                }
                for notice in &result.notices {
                    let fault = event(
                        notice.event,
                        &notice.slice_id,
                        job.kind,
                        &job.repo,
                        &notice.reason,
                        now,
                    );
                    self.emit_fault(&fault);
                }
                self.record_peak(job, peak_kib, cgroup_peak.is_none());
                if let Some((class, detail)) = classify_failure_reason(job.kind, &outcome) {
                    self.observe_reason(&class, job, &detail, now);
                }
                self.close_job(job);
            }
            Err(e) if storage(&e) => {
                eprintln!("cida run: cannot record the outcome of {id}, keeping it: {e}");
                return Err(NotStored);
            }
            Err(e) => {
                if !matches!(e, LedgerError::OrderNotComplete { .. }) {
                    eprintln!("cida run: failed to record outcome for {id}: {e}");
                }
                self.release(job);
            }
        }
        Ok(())
    }

    /// What a job claims, checked against the world before it is believed.
    fn verified(
        &self,
        job: &RunningJob,
        item: &WorkItem,
        exec: &KindExecutor,
        outcome: Outcome,
    ) -> Option<Outcome> {
        let slice = item
            .slice_id
            .as_deref()
            .and_then(|id| self.ledger.get(id).ok().flatten());
        let may_rewrite = matches!(
            slice.as_ref().map(|s| &s.details),
            Some(ItemDetails::Slice(sd)) if sd.may_rewrite
        );
        let dropped = slice.as_ref().and_then(dropped).is_some();
        match (&item.details, outcome) {
            (ItemDetails::Landing(_), Outcome::Replayed { .. }) if !may_rewrite => {
                Some(Outcome::Refused {
                    reason: RefusalReason::Conflict,
                    log: "main moved, and these commits are not ours to rewrite".to_string(),
                })
            }
            (ItemDetails::Landing(landing), outcome) => {
                let Some(landed) = &exec.landed else {
                    return Some(outcome);
                };
                if matches!(outcome, Outcome::Queued { .. } | Outcome::Abandoned { .. }) {
                    return Some(outcome);
                }
                // The truth about a landing is the target branch, whatever the job said.
                let answer = self.ask(landed, item, &[]);
                // Of a slice that is given up nothing would ask again.
                if answer == Answer::Unknown && dropped && !outcome.is_landed() {
                    self.ask_later(job);
                    return None;
                }
                Some(match answer {
                    Answer::Yes => Outcome::Landed {
                        commit_id: landing.commit_id.clone(),
                    },
                    Answer::No if outcome.is_landed() => Outcome::Refused {
                        reason: RefusalReason::Transport,
                        log: "reported landed, but the target branch does not contain the commit"
                            .to_string(),
                    },
                    Answer::No | Answer::Unknown => outcome,
                })
            }
            (
                ItemDetails::Attempt(_),
                Outcome::Passed {
                    commit_id,
                    commit_ref,
                    base_commit,
                    builder,
                    builder_maker,
                    builder_session,
                    peak_kib,
                },
            ) => {
                if let Some(kept) = &exec.kept {
                    let extra = [
                        ("CIDA_ITEM_COMMIT_ID", commit_id.as_str()),
                        ("CIDA_ITEM_COMMIT_REF", commit_ref.as_str()),
                    ];
                    let answer = self.ask(kept, item, &extra);
                    if answer == Answer::Unknown {
                        // Asked for as long as it takes: a built commit is never dropped unheard.
                        if self.ask_later(job) == self.opts.config.defaults.check_transport_limit {
                            eprintln!(
                                "cida run: ENGINE FAULT [kept_unanswered] item={}: {} times no answer whether {commit_id} is kept; still asking",
                                item.id, job.unanswered.get()
                            );
                        }
                        return None;
                    }
                    if answer != Answer::Yes {
                        return Some(Outcome::Failed {
                            class: FailureClass::Transport,
                            reason: format!("no ref keeps commit {commit_id}"),
                        });
                    }
                }
                Some(Outcome::Passed {
                    commit_id,
                    commit_ref,
                    base_commit,
                    builder,
                    builder_maker,
                    builder_session,
                    peak_kib,
                })
            }
            (_, outcome) => Some(outcome),
        }
    }

    /// A check that did not run says nothing about the commit: wait and run it again, and hold
    /// the item when that keeps happening.
    fn check_again(&mut self, job: &RunningJob, item: &WorkItem, reason: &str) {
        let now = now_epoch();
        self.release(job);
        let d = &self.opts.config.defaults;
        let streak = self.memory.wait(
            &item.id,
            &item.id,
            d.retry_wait_secs,
            d.retry_wait_max_secs,
            now,
        );
        if streak >= d.check_transport_limit {
            self.memory.waits.remove(&item.id);
            let why = format!("check could not run {streak} times: {reason}");
            if let Err(e) = self
                .ledger
                .hold(&item.id, &why, Some("cida-run"), None, now)
            {
                eprintln!("cida run: cannot hold {}: {e}", item.id);
            }
        }
        self.memory.save(&self.opts.ledger_dir);
        self.observe_reason("check:transport", job, reason, now);
    }

    /// Transport failures, invalid verdicts and queued landings are retried after a wait.
    fn plan_retry_wait(
        &mut self,
        id: &str,
        outcome: &Outcome,
        successor: Option<&WorkItem>,
        now: i64,
    ) {
        let waits = matches!(
            outcome,
            Outcome::Failed {
                class: FailureClass::Transport,
                ..
            } | Outcome::Invalid { .. }
                | Outcome::Queued { .. }
                | Outcome::Refused {
                    reason: RefusalReason::Transport,
                    ..
                }
        );
        match successor {
            Some(next) if waits => {
                let d = &self.opts.config.defaults;
                self.memory
                    .wait(id, &next.id, d.retry_wait_secs, d.retry_wait_max_secs, now);
            }
            _ => {
                if self.memory.waits.remove(id).is_none() {
                    return;
                }
            }
        }
        self.memory.save(&self.opts.ledger_dir);
    }

    fn record_peak(&self, job: &RunningJob, peak_kib: Option<u64>, no_cgroup_peak: bool) {
        // In scoped mode `admit enter` already recorded the cgroup peak.
        if let Some(peak) = peak_kib {
            if !self.opts.use_systemd || no_cgroup_peak {
                let mut settings = self.opts.admit_settings.clone();
                settings.peak_window = self.opts.config.defaults.peak_window;
                settings.peak_margin_percent = self.opts.config.defaults.peak_margin_percent;
                let _ = peaks::record_and_save_for(
                    &self.opts.state_dir,
                    job.kind.as_str(),
                    Some(&job.repo),
                    peak,
                    &settings,
                );
            }
        }
    }

    fn observe_reason(&mut self, class: &str, job: &RunningJob, detail: &str, now: i64) {
        if let Some(fault) = self.reason_tracker.observe(
            class,
            &job.record.item_id,
            job.kind.as_str(),
            &job.repo,
            detail,
            now,
        ) {
            self.stats.faults += 1;
            self.emit_fault(&fault);
        }
    }
}

pub(super) fn event(
    code: &str,
    item: &str,
    kind: ItemKind,
    repo: &str,
    detail: &str,
    now: i64,
) -> EngineFaultEvent {
    EngineFaultEvent {
        ts: peaks::format_iso8601_utc(now),
        epoch: now,
        event: "engine_fault".to_string(),
        code: code.to_string(),
        item: item.to_string(),
        kind: kind.as_str().to_string(),
        repo: repo.to_string(),
        unstarted_secs: 0,
        free_bytes: 0,
        reservations_bytes: 0,
        allowance_bytes: 0,
        detail: detail.to_string(),
        reason_class: None,
        class_count: None,
    }
}

/// Why this check gave no verdict about the commit, if it gave none.
fn check_not_run(
    item: &WorkItem,
    exec: &KindExecutor,
    done: &JobCompletion,
    payload: &Result<Option<ResultPayload>, String>,
) -> Option<String> {
    if item.kind != ItemKind::Check {
        return None;
    }
    let payload = match payload {
        Ok(payload) => payload.as_ref(),
        Err(error) => return Some(error.clone()),
    };
    let word = payload.and_then(|p| p.outcome.as_deref());
    // A check over its limit that said nothing judged nothing.
    if done.timed_out && word.is_none() && done.exit_code != 0 && exec.on_timeout.is_none() {
        return Some("over its time limit without a result".to_string());
    }
    let transport = word == Some("failed")
        && payload.and_then(|p| p.class.as_deref()) == Some("transport")
        || word.is_none() && done.exit_code == 75;
    transport.then(|| {
        payload
            .and_then(|p| p.reason.clone())
            .unwrap_or_else(|| "transport failure".to_string())
    })
}

/// A job this engine stopped for its size was an attempt, retried as it was.
fn stopped_outcome(item: &WorkItem, why: &str) -> Outcome {
    let reason = why.to_string();
    if item.kind == ItemKind::Review {
        Outcome::Invalid { reason }
    } else {
        Outcome::Failed {
            class: FailureClass::Transport,
            reason,
        }
    }
}

/// The outcome of a job whose result cannot be read or understood.
fn unjudged(item: &WorkItem, error: &str, exec: &KindExecutor) -> Option<Outcome> {
    let error = error.to_string();
    Some(match item.kind {
        ItemKind::Attempt => Outcome::Failed {
            class: FailureClass::Build,
            reason: error,
        },
        ItemKind::Review => Outcome::Invalid { reason: error },
        ItemKind::Check => Outcome::Red { log: error },
        ItemKind::Landing => Outcome::Refused {
            // With a way to ask the target branch, try again; it is asked first.
            reason: if exec.landed.is_some() {
                RefusalReason::Transport
            } else {
                RefusalReason::CheckFailed
            },
            log: error,
        },
        ItemKind::Order | ItemKind::Slice => return None,
    })
}

/// `payload` with a reason that names the job's log, where it gave neither a reason nor a log.
fn pointed(payload: Option<&ResultPayload>, log: &Path) -> ResultPayload {
    let mut out = payload.cloned().unwrap_or_default();
    let said = |t: &Option<String>| t.as_deref().is_some_and(|t| !t.trim().is_empty());
    if !said(&out.reason) && !said(&out.log) {
        out.reason = Some(format!(
            "executor exited with status 2, see {}",
            log.display()
        ));
    }
    out
}
