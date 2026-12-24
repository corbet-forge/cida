//! Data-driven successor table for the `cida` work-item ledger.
//!
//! Every terminal outcome of every item kind matches one row in [`SUCCESSOR_TABLE`].
//! There is no outcome without a successor except `landed` / `done` and `abandoned(reason, by)`.

use crate::ledger::model::{
    AttemptDetails, CheckDetails, CommitRange, FailureClass, ItemDetails, ItemKind, ItemState,
    LandingDetails, LedgerError, OrderDetails, Outcome, RefusalReason, ReviewDetails, ReviewerKind,
    SourceTier, WorkItem, UNKNOWN_MAKER,
};
use crate::ledger::names;

/// Normalized trigger key indexing [`SUCCESSOR_TABLE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RuleTrigger {
    OrderDone,
    OrderAbandoned,
    SliceLanded,
    SliceSuperseded,
    SliceAbandoned,
    AttemptPassed,
    AttemptFailedTransport,
    AttemptFailedBuildFirst,
    AttemptFailedBuildSecond,
    AttemptFailedBuildThirdOrMore,
    AttemptTimedOutFirst,
    AttemptTimedOutSecond,
    AttemptTimedOutThirdOrMore,
    AttemptAbandoned,
    ReviewLand,
    ReviewFix,
    ReviewInvalid,
    ReviewAbandoned,
    CheckGreen,
    CheckRed,
    CheckReplayed,
    CheckReplayedChanged,
    CheckAbandoned,
    LandingLanded,
    LandingQueued,
    LandingRefusedTransport,
    LandingRefusedConflict,
    LandingRefusedCheckFailed,
    LandingRefusedPolicy,
    LandingRefusedLost,
    LandingRefusedEmptyRepo,
    LandingReplayed,
    LandingReplayedChanged,
    LandingAbandoned,
}

impl RuleTrigger {
    pub const ALL: &'static [RuleTrigger] = &[
        RuleTrigger::OrderDone,
        RuleTrigger::OrderAbandoned,
        RuleTrigger::SliceLanded,
        RuleTrigger::SliceSuperseded,
        RuleTrigger::SliceAbandoned,
        RuleTrigger::AttemptPassed,
        RuleTrigger::AttemptFailedTransport,
        RuleTrigger::AttemptFailedBuildFirst,
        RuleTrigger::AttemptFailedBuildSecond,
        RuleTrigger::AttemptFailedBuildThirdOrMore,
        RuleTrigger::AttemptTimedOutFirst,
        RuleTrigger::AttemptTimedOutSecond,
        RuleTrigger::AttemptTimedOutThirdOrMore,
        RuleTrigger::AttemptAbandoned,
        RuleTrigger::ReviewLand,
        RuleTrigger::ReviewFix,
        RuleTrigger::ReviewInvalid,
        RuleTrigger::ReviewAbandoned,
        RuleTrigger::CheckGreen,
        RuleTrigger::CheckRed,
        RuleTrigger::CheckReplayed,
        RuleTrigger::CheckReplayedChanged,
        RuleTrigger::CheckAbandoned,
        RuleTrigger::LandingLanded,
        RuleTrigger::LandingQueued,
        RuleTrigger::LandingRefusedTransport,
        RuleTrigger::LandingRefusedConflict,
        RuleTrigger::LandingRefusedCheckFailed,
        RuleTrigger::LandingRefusedPolicy,
        RuleTrigger::LandingRefusedLost,
        RuleTrigger::LandingRefusedEmptyRepo,
        RuleTrigger::LandingReplayed,
        RuleTrigger::LandingReplayedChanged,
        RuleTrigger::LandingAbandoned,
    ];
}

/// What the ledger creates atomically when a row of [`SUCCESSOR_TABLE`] fires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuccessorAction {
    /// Truly terminal: no successor item is created (`done` or `abandoned`).
    TerminalNoSuccessor,
    /// Slice landed: no successor item, releases all items waiting on this slice.
    ReleaseDependents,
    /// Landing landed: no successor item, marks owning slice landed and releases dependents.
    LandSliceAndReleaseDependents,
    /// Slice superseded: replaced by the named smaller slices (rewrites dependents).
    SupersededByNamedSlices,
    /// Create a `Review` of the attempt's exact `base..tip`.
    CreateReview,
    /// Re-run the exact same `Attempt` (same tier, failure streak unchanged).
    RetrySameAttempt,
    /// Retry `Attempt` after first failure/timeout (same tier, failure streak incremented).
    RetryAttemptIncrementStreak,
    /// Escalate `Attempt` to a stronger source after second failure/timeout.
    EscalateStrongerAttempt,
    /// Replan the slice smaller after three failures/timeouts (creates a replan `Order`).
    ReplanSliceSmaller,
    /// Create a `Check` on the exact reviewed tip.
    CreateCheck,
    /// Create a repair `Attempt` with the `Review` attached (passes into a NEW `Review`).
    RepairAttemptWithReview,
    /// Create a fresh `Review` on the exact same `base..tip`.
    RetryReview,
    /// Create a `Landing` on the exact reviewed, checked commit.
    CreateLanding,
    /// Create a repair `Attempt` with the check/landing log attached.
    RepairAttemptWithLog,
    /// Create a follow-up `Landing` to watch a queued ref until landed or refused.
    WatchQueuedLanding,
    /// Retry `Landing` of the exact same reviewed, checked commit.
    RetryLanding,
    /// Create a seed `Attempt` to commit a signed first commit on an empty repository.
    SeedEmptyRepoAttempt,
    /// An unchanged replay keeps its verdict: `Check` the new tip.
    CheckReplayed,
    /// A replay that changed something is a new range: `Review` it.
    ReviewReplayed,
}

impl SuccessorAction {
    /// Whether this action creates at least one successor work item (or requires named replacements).
    pub const fn creates_successor(self) -> bool {
        !matches!(
            self,
            SuccessorAction::TerminalNoSuccessor
                | SuccessorAction::ReleaseDependents
                | SuccessorAction::LandSliceAndReleaseDependents
        )
    }

    pub const fn successor_kind(self) -> Option<ItemKind> {
        match self {
            SuccessorAction::TerminalNoSuccessor
            | SuccessorAction::ReleaseDependents
            | SuccessorAction::LandSliceAndReleaseDependents => None,
            SuccessorAction::SupersededByNamedSlices => Some(ItemKind::Slice),
            SuccessorAction::CreateReview
            | SuccessorAction::RetryReview
            | SuccessorAction::ReviewReplayed => Some(ItemKind::Review),
            SuccessorAction::RetrySameAttempt
            | SuccessorAction::RetryAttemptIncrementStreak
            | SuccessorAction::EscalateStrongerAttempt
            | SuccessorAction::RepairAttemptWithReview
            | SuccessorAction::RepairAttemptWithLog
            | SuccessorAction::SeedEmptyRepoAttempt => Some(ItemKind::Attempt),
            SuccessorAction::ReplanSliceSmaller => Some(ItemKind::Order),
            SuccessorAction::CreateCheck | SuccessorAction::CheckReplayed => Some(ItemKind::Check),
            SuccessorAction::CreateLanding
            | SuccessorAction::WatchQueuedLanding
            | SuccessorAction::RetryLanding => Some(ItemKind::Landing),
        }
    }
}

/// One row of the declarative successor table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SuccessorRule {
    pub id: &'static str,
    pub kind: ItemKind,
    pub trigger: RuleTrigger,
    pub outcome_label: &'static str,
    pub action: SuccessorAction,
    pub successor_label: &'static str,
}

/// The complete successor rule table, expressed as static data.
///
/// Every terminal outcome of every item kind matches exactly one row here.
/// Prerequisite gating is enforced alongside: a slice with any unlanded prerequisite stays
/// `Waiting` on that prerequisite and is released to `Ready` atomically by its landing.
pub const SUCCESSOR_TABLE: &[SuccessorRule] = &[
    SuccessorRule {
        id: "order-done",
        kind: ItemKind::Order,
        trigger: RuleTrigger::OrderDone,
        outcome_label: "done (plan empty & all slices landed/abandoned)",
        action: SuccessorAction::TerminalNoSuccessor,
        successor_label: "none (terminal)",
    },
    SuccessorRule {
        id: "order-abandoned",
        kind: ItemKind::Order,
        trigger: RuleTrigger::OrderAbandoned,
        outcome_label: "abandoned(reason, by)",
        action: SuccessorAction::TerminalNoSuccessor,
        successor_label: "none (terminal)",
    },
    SuccessorRule {
        id: "slice-landed",
        kind: ItemKind::Slice,
        trigger: RuleTrigger::SliceLanded,
        outcome_label: "landed",
        action: SuccessorAction::ReleaseDependents,
        successor_label: "none (releases waiting dependents)",
    },
    SuccessorRule {
        id: "slice-superseded",
        kind: ItemKind::Slice,
        trigger: RuleTrigger::SliceSuperseded,
        outcome_label: "superseded(by)",
        action: SuccessorAction::SupersededByNamedSlices,
        successor_label: "named smaller slices (dependents rewritten)",
    },
    SuccessorRule {
        id: "slice-abandoned",
        kind: ItemKind::Slice,
        trigger: RuleTrigger::SliceAbandoned,
        outcome_label: "abandoned(reason, by)",
        action: SuccessorAction::TerminalNoSuccessor,
        successor_label: "none (terminal)",
    },
    SuccessorRule {
        id: "attempt-passed",
        kind: ItemKind::Attempt,
        trigger: RuleTrigger::AttemptPassed,
        outcome_label: "passed(commit, ref)",
        action: SuccessorAction::CreateReview,
        successor_label: "review of exact base..tip",
    },
    SuccessorRule {
        id: "attempt-failed-transport",
        kind: ItemKind::Attempt,
        trigger: RuleTrigger::AttemptFailedTransport,
        outcome_label: "failed(transport)",
        action: SuccessorAction::RetrySameAttempt,
        successor_label: "same attempt again (same tier, streak unchanged)",
    },
    SuccessorRule {
        id: "attempt-failed-build-1",
        kind: ItemKind::Attempt,
        trigger: RuleTrigger::AttemptFailedBuildFirst,
        outcome_label: "failed(build) [1st]",
        action: SuccessorAction::RetryAttemptIncrementStreak,
        successor_label: "retry attempt (same tier, streak=1)",
    },
    SuccessorRule {
        id: "attempt-failed-build-2",
        kind: ItemKind::Attempt,
        trigger: RuleTrigger::AttemptFailedBuildSecond,
        outcome_label: "failed(build) [2nd]",
        action: SuccessorAction::EscalateStrongerAttempt,
        successor_label: "attempt by stronger source (streak=2)",
    },
    SuccessorRule {
        id: "attempt-failed-build-3",
        kind: ItemKind::Attempt,
        trigger: RuleTrigger::AttemptFailedBuildThirdOrMore,
        outcome_label: "failed(build) [3rd+]",
        action: SuccessorAction::ReplanSliceSmaller,
        successor_label: "replan order to split slice smaller",
    },
    SuccessorRule {
        id: "attempt-timed-out-1",
        kind: ItemKind::Attempt,
        trigger: RuleTrigger::AttemptTimedOutFirst,
        outcome_label: "timed_out [1st]",
        action: SuccessorAction::RetryAttemptIncrementStreak,
        successor_label: "retry attempt (same tier, streak=1)",
    },
    SuccessorRule {
        id: "attempt-timed-out-2",
        kind: ItemKind::Attempt,
        trigger: RuleTrigger::AttemptTimedOutSecond,
        outcome_label: "timed_out [2nd]",
        action: SuccessorAction::EscalateStrongerAttempt,
        successor_label: "attempt by stronger source (streak=2)",
    },
    SuccessorRule {
        id: "attempt-timed-out-3",
        kind: ItemKind::Attempt,
        trigger: RuleTrigger::AttemptTimedOutThirdOrMore,
        outcome_label: "timed_out [3rd+]",
        action: SuccessorAction::ReplanSliceSmaller,
        successor_label: "replan order to split slice smaller",
    },
    SuccessorRule {
        id: "attempt-abandoned",
        kind: ItemKind::Attempt,
        trigger: RuleTrigger::AttemptAbandoned,
        outcome_label: "abandoned(reason, by)",
        action: SuccessorAction::TerminalNoSuccessor,
        successor_label: "none (terminal)",
    },
    SuccessorRule {
        id: "review-land",
        kind: ItemKind::Review,
        trigger: RuleTrigger::ReviewLand,
        outcome_label: "land(base..tip, reviewer)",
        action: SuccessorAction::CreateCheck,
        successor_label: "check on exact reviewed tip",
    },
    SuccessorRule {
        id: "review-fix",
        kind: ItemKind::Review,
        trigger: RuleTrigger::ReviewFix,
        outcome_label: "fix(feedback)",
        action: SuccessorAction::RepairAttemptWithReview,
        successor_label: "repair attempt with review attached (then new review)",
    },
    SuccessorRule {
        id: "review-invalid",
        kind: ItemKind::Review,
        trigger: RuleTrigger::ReviewInvalid,
        outcome_label: "invalid(reason)",
        action: SuccessorAction::RetryReview,
        successor_label: "new review of exact base..tip",
    },
    SuccessorRule {
        id: "review-abandoned",
        kind: ItemKind::Review,
        trigger: RuleTrigger::ReviewAbandoned,
        outcome_label: "abandoned(reason, by)",
        action: SuccessorAction::TerminalNoSuccessor,
        successor_label: "none (terminal)",
    },
    SuccessorRule {
        id: "check-green",
        kind: ItemKind::Check,
        trigger: RuleTrigger::CheckGreen,
        outcome_label: "green",
        action: SuccessorAction::CreateLanding,
        successor_label: "landing of exact reviewed, checked tip",
    },
    SuccessorRule {
        id: "check-red",
        kind: ItemKind::Check,
        trigger: RuleTrigger::CheckRed,
        outcome_label: "red(log)",
        action: SuccessorAction::RepairAttemptWithLog,
        successor_label: "repair attempt with check log attached",
    },
    SuccessorRule {
        id: "check-abandoned",
        kind: ItemKind::Check,
        trigger: RuleTrigger::CheckAbandoned,
        outcome_label: "abandoned(reason, by)",
        action: SuccessorAction::TerminalNoSuccessor,
        successor_label: "none (terminal)",
    },
    SuccessorRule {
        id: "landing-landed",
        kind: ItemKind::Landing,
        trigger: RuleTrigger::LandingLanded,
        outcome_label: "landed",
        action: SuccessorAction::LandSliceAndReleaseDependents,
        successor_label: "none (lands slice & releases waiting dependents)",
    },
    SuccessorRule {
        id: "landing-queued",
        kind: ItemKind::Landing,
        trigger: RuleTrigger::LandingQueued,
        outcome_label: "queued(queue_ref)",
        action: SuccessorAction::WatchQueuedLanding,
        successor_label: "follow-up landing to settle queue_ref",
    },
    SuccessorRule {
        id: "landing-refused-transport",
        kind: ItemKind::Landing,
        trigger: RuleTrigger::LandingRefusedTransport,
        outcome_label: "refused(transport)",
        action: SuccessorAction::RetryLanding,
        successor_label: "retry landing of exact tip",
    },
    SuccessorRule {
        id: "landing-refused-conflict",
        kind: ItemKind::Landing,
        trigger: RuleTrigger::LandingRefusedConflict,
        outcome_label: "refused(conflict)",
        action: SuccessorAction::RepairAttemptWithLog,
        successor_label: "rebase/repair attempt with log (then new review & check)",
    },
    SuccessorRule {
        id: "landing-refused-check-failed",
        kind: ItemKind::Landing,
        trigger: RuleTrigger::LandingRefusedCheckFailed,
        outcome_label: "refused(check_failed)",
        action: SuccessorAction::RepairAttemptWithLog,
        successor_label: "repair attempt with check output (then new review & check)",
    },
    SuccessorRule {
        id: "landing-refused-policy",
        kind: ItemKind::Landing,
        trigger: RuleTrigger::LandingRefusedPolicy,
        outcome_label: "refused(policy)",
        action: SuccessorAction::RepairAttemptWithLog,
        successor_label: "repair attempt with policy refusal attached",
    },
    SuccessorRule {
        id: "landing-refused-lost",
        kind: ItemKind::Landing,
        trigger: RuleTrigger::LandingRefusedLost,
        outcome_label: "refused(lost)",
        action: SuccessorAction::RepairAttemptWithLog,
        successor_label: "attempt from main, the reviewed commit being gone",
    },
    SuccessorRule {
        id: "landing-refused-empty-repo",
        kind: ItemKind::Landing,
        trigger: RuleTrigger::LandingRefusedEmptyRepo,
        outcome_label: "refused(empty_repo)",
        action: SuccessorAction::SeedEmptyRepoAttempt,
        successor_label: "seed attempt for signed first commit on empty repo",
    },
    SuccessorRule {
        id: "check-replayed",
        kind: ItemKind::Check,
        trigger: RuleTrigger::CheckReplayed,
        outcome_label: "replayed(unchanged)",
        action: SuccessorAction::CheckReplayed,
        successor_label: "check of the replayed tip (the verdict carries over)",
    },
    SuccessorRule {
        id: "check-replayed-changed",
        kind: ItemKind::Check,
        trigger: RuleTrigger::CheckReplayedChanged,
        outcome_label: "replayed(changed)",
        action: SuccessorAction::ReviewReplayed,
        successor_label: "review of the replayed range (then check)",
    },
    SuccessorRule {
        id: "landing-replayed",
        kind: ItemKind::Landing,
        trigger: RuleTrigger::LandingReplayed,
        outcome_label: "replayed(unchanged)",
        action: SuccessorAction::CheckReplayed,
        successor_label: "check of the replayed tip (the verdict carries over)",
    },
    SuccessorRule {
        id: "landing-replayed-changed",
        kind: ItemKind::Landing,
        trigger: RuleTrigger::LandingReplayedChanged,
        outcome_label: "replayed(changed)",
        action: SuccessorAction::ReviewReplayed,
        successor_label: "review of the replayed range (then check)",
    },
    SuccessorRule {
        id: "landing-abandoned",
        kind: ItemKind::Landing,
        trigger: RuleTrigger::LandingAbandoned,
        outcome_label: "abandoned(reason, by)",
        action: SuccessorAction::TerminalNoSuccessor,
        successor_label: "none (terminal)",
    },
];

/// Look up the rule row in [`SUCCESSOR_TABLE`] for `(kind, trigger)`.
pub fn lookup_rule(kind: ItemKind, trigger: RuleTrigger) -> Option<&'static SuccessorRule> {
    SUCCESSOR_TABLE
        .iter()
        .find(|r| r.kind == kind && r.trigger == trigger)
}

/// Classify an item + terminal outcome into its [`RuleTrigger`], validating that the outcome
/// is legal for the item's kind.
pub fn classify_outcome(item: &WorkItem, outcome: &Outcome) -> Result<RuleTrigger, LedgerError> {
    if let Outcome::Abandoned { reason, by } = outcome {
        if reason.trim().is_empty() || by.trim().is_empty() {
            return Err(LedgerError::InvalidInput(
                "abandoned outcome requires non-empty reason and by".to_string(),
            ));
        }
        return Ok(match item.kind {
            ItemKind::Order => RuleTrigger::OrderAbandoned,
            ItemKind::Slice => RuleTrigger::SliceAbandoned,
            ItemKind::Attempt => RuleTrigger::AttemptAbandoned,
            ItemKind::Review => RuleTrigger::ReviewAbandoned,
            ItemKind::Check => RuleTrigger::CheckAbandoned,
            ItemKind::Landing => RuleTrigger::LandingAbandoned,
        });
    }

    match (item.kind, outcome) {
        (ItemKind::Order, Outcome::Done) => Ok(RuleTrigger::OrderDone),
        (ItemKind::Slice, Outcome::Landed { commit_id }) => {
            if commit_id.trim().is_empty() {
                return Err(LedgerError::InvalidInput(
                    "landed outcome requires non-empty commit_id".to_string(),
                ));
            }
            Ok(RuleTrigger::SliceLanded)
        }
        (ItemKind::Slice, Outcome::Superseded { by }) => {
            if by.is_empty() {
                return Err(LedgerError::InvalidInput(
                    "superseded outcome requires at least one named replacement slice".to_string(),
                ));
            }
            Ok(RuleTrigger::SliceSuperseded)
        }
        (ItemKind::Attempt, Outcome::Passed { commit_id, .. }) => {
            if commit_id.trim().is_empty() {
                return Err(LedgerError::InvalidInput(
                    "attempt passed outcome requires non-empty commit_id".to_string(),
                ));
            }
            Ok(RuleTrigger::AttemptPassed)
        }
        (ItemKind::Attempt, Outcome::Failed { class, .. }) => match class {
            FailureClass::Transport => Ok(RuleTrigger::AttemptFailedTransport),
            FailureClass::Build => {
                let prior = match &item.details {
                    ItemDetails::Attempt(a) => a.failure_streak,
                    _ => 0,
                };
                match prior.saturating_add(1) {
                    1 => Ok(RuleTrigger::AttemptFailedBuildFirst),
                    2 => Ok(RuleTrigger::AttemptFailedBuildSecond),
                    _ => Ok(RuleTrigger::AttemptFailedBuildThirdOrMore),
                }
            }
        },
        (ItemKind::Attempt, Outcome::TimedOut { .. }) => {
            let prior = match &item.details {
                ItemDetails::Attempt(a) => a.failure_streak,
                _ => 0,
            };
            match prior.saturating_add(1) {
                1 => Ok(RuleTrigger::AttemptTimedOutFirst),
                2 => Ok(RuleTrigger::AttemptTimedOutSecond),
                _ => Ok(RuleTrigger::AttemptTimedOutThirdOrMore),
            }
        }
        (
            ItemKind::Review,
            Outcome::Land {
                reviewer,
                reviewer_kind,
                reviewer_maker,
                reviewed_base,
                reviewed_tip,
                reviewer_session,
            },
        ) => {
            check_reviewer("land", reviewer, *reviewer_kind, reviewer_maker)?;
            if let ItemDetails::Review(rev) = &item.details {
                check_reviewed_range(rev, reviewed_base, reviewed_tip)?;
                if reviewer_kind.is_model() {
                    check_independence(rev, reviewer_maker, reviewer_session.as_deref())?;
                }
            }
            Ok(RuleTrigger::ReviewLand)
        }
        (
            ItemKind::Review,
            Outcome::Fix {
                reviewer,
                reviewer_kind,
                reviewer_maker,
                reviewer_session,
                reviewed_base,
                reviewed_tip,
                ..
            },
        ) => {
            check_reviewer("fix", reviewer, *reviewer_kind, reviewer_maker)?;
            if let ItemDetails::Review(rev) = &item.details {
                check_reviewed_range(rev, reviewed_base, reviewed_tip)?;
                if reviewer_kind.is_model() {
                    check_independence(rev, reviewer_maker, reviewer_session.as_deref())?;
                }
            }
            Ok(RuleTrigger::ReviewFix)
        }
        (ItemKind::Review, Outcome::Invalid { .. }) => Ok(RuleTrigger::ReviewInvalid),
        (ItemKind::Check, Outcome::Green) => Ok(RuleTrigger::CheckGreen),
        (ItemKind::Check, Outcome::Red { .. }) => Ok(RuleTrigger::CheckRed),
        (ItemKind::Landing, Outcome::Landed { commit_id }) => {
            if commit_id.trim().is_empty() {
                return Err(LedgerError::InvalidInput(
                    "landing landed outcome requires non-empty commit_id".to_string(),
                ));
            }
            if let ItemDetails::Landing(landing) = &item.details {
                if landing.commit_id != *commit_id {
                    return Err(LedgerError::LandedCommitMismatch {
                        expected: landing.commit_id.clone(),
                        got: commit_id.clone(),
                    });
                }
            }
            Ok(RuleTrigger::LandingLanded)
        }
        (ItemKind::Landing, Outcome::Queued { queue_ref }) => {
            if queue_ref.trim().is_empty() {
                return Err(LedgerError::InvalidInput(
                    "landing queued outcome requires non-empty queue_ref".to_string(),
                ));
            }
            Ok(RuleTrigger::LandingQueued)
        }
        (ItemKind::Check, Outcome::Replayed { identical, .. }) => Ok(if *identical {
            RuleTrigger::CheckReplayed
        } else {
            RuleTrigger::CheckReplayedChanged
        }),
        (ItemKind::Landing, Outcome::Replayed { identical, .. }) => Ok(if *identical {
            RuleTrigger::LandingReplayed
        } else {
            RuleTrigger::LandingReplayedChanged
        }),
        (ItemKind::Landing, Outcome::Refused { reason, .. }) => match reason {
            RefusalReason::Transport => Ok(RuleTrigger::LandingRefusedTransport),
            RefusalReason::Conflict => Ok(RuleTrigger::LandingRefusedConflict),
            RefusalReason::CheckFailed => Ok(RuleTrigger::LandingRefusedCheckFailed),
            RefusalReason::Policy => Ok(RuleTrigger::LandingRefusedPolicy),
            RefusalReason::Lost => Ok(RuleTrigger::LandingRefusedLost),
            RefusalReason::EmptyRepo => Ok(RuleTrigger::LandingRefusedEmptyRepo),
        },
        (kind, other) => Err(LedgerError::InvalidTransition(format!(
            "outcome '{}' is not valid for item kind '{}'",
            other.label(),
            kind.as_str()
        ))),
    }
}

/// The builder's maker where it does not prove the reviewer independent: the reviewer's own, or
/// [`UNKNOWN_MAKER`] because nobody reported one.
pub fn unproven_maker<'a>(review: &'a ReviewDetails, reviewer_maker: &str) -> Option<&'a str> {
    let builder = review.builder_maker.as_deref().map_or("", str::trim);
    if builder.is_empty() || builder.eq_ignore_ascii_case(UNKNOWN_MAKER) {
        return Some(UNKNOWN_MAKER);
    }
    builder
        .eq_ignore_ascii_case(reviewer_maker.trim())
        .then_some(builder)
}

/// A model names itself and its maker; a person is spelled out and has no maker. That a person
/// is not the builder is judged by the ledger, which knows who built.
fn check_reviewer(
    verdict: &str,
    reviewer: &str,
    kind: ReviewerKind,
    maker: &str,
) -> Result<(), LedgerError> {
    match kind {
        ReviewerKind::Model if reviewer.trim().is_empty() || maker.trim().is_empty() => {
            Err(LedgerError::InvalidInput(format!(
                "review {verdict} requires non-empty reviewer and reviewer_maker"
            )))
        }
        ReviewerKind::Model => Ok(()),
        ReviewerKind::Person if !maker.is_empty() => Err(LedgerError::InvalidInput(
            "a person has no reviewer_maker".to_string(),
        )),
        ReviewerKind::Person => names::check_person(reviewer).map_err(LedgerError::InvalidInput),
    }
}

/// A verdict binds to exactly the range that was asked about.
fn check_reviewed_range(rev: &ReviewDetails, base: &str, tip: &str) -> Result<(), LedgerError> {
    if rev.base_commit == base && rev.tip_commit == tip {
        return Ok(());
    }
    Err(LedgerError::ReviewedTipMismatch {
        expected_base: rev.base_commit.clone(),
        expected_tip: rev.tip_commit.clone(),
        got_base: base.to_string(),
        got_tip: tip.to_string(),
    })
}

/// Independence is judged by the session: nobody reviews their own session's work, and one
/// maker may review itself only when two session ids prove that the sessions differ. Without
/// those ids it has to be shown by two makers that are known to differ.
fn check_independence(
    review: &ReviewDetails,
    reviewer_maker: &str,
    reviewer_session: Option<&str>,
) -> Result<(), LedgerError> {
    let known = |s: Option<&str>| {
        s.map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let builder = known(review.builder_session.as_deref());
    let reviewer = known(reviewer_session);
    if let (Some(b), Some(r)) = (&builder, &reviewer) {
        if b.eq_ignore_ascii_case(r) {
            return Err(LedgerError::SameSessionReview { session: r.clone() });
        }
    }
    match unproven_maker(review, reviewer_maker) {
        Some(maker) if builder.is_none() || reviewer.is_none() => {
            Err(LedgerError::SameMakerReview {
                builder_maker: maker.to_string(),
                reviewer_maker: reviewer_maker.to_string(),
            })
        }
        _ => Ok(()),
    }
}

/// Construct the concrete successor [`WorkItem`] for single-successor rules in [`SUCCESSOR_TABLE`].
///
/// Multi-slice supersession (`SupersededByNamedSlices`) and terminal actions return `None`.
pub fn build_single_successor(
    rule: &'static SuccessorRule,
    item: &WorkItem,
    outcome: &Outcome,
    new_id: String,
    now: i64,
    next_attempt_number: u32,
) -> Option<WorkItem> {
    let base = |kind: ItemKind, details: ItemDetails| WorkItem {
        id: new_id.clone(),
        kind,
        repo: item.repo.clone(),
        state: ItemState::Ready,
        parent_id: Some(item.id.clone()),
        order_id: item.order_id.clone(),
        slice_id: item.slice_id.clone(),
        prerequisites: Vec::new(),
        lease: None,
        last_lease: None,
        hold: None,
        outcome: None,
        successor_ids: Vec::new(),
        peak_kib: None,
        abandoning: None,
        created_at: now,
        updated_at: now,
        details,
    };

    match rule.action {
        SuccessorAction::TerminalNoSuccessor
        | SuccessorAction::ReleaseDependents
        | SuccessorAction::LandSliceAndReleaseDependents
        | SuccessorAction::SupersededByNamedSlices => None,

        SuccessorAction::CreateReview => {
            let builder_session = match outcome {
                Outcome::Passed {
                    builder_session, ..
                } => builder_session.clone(),
                _ => None,
            };
            let (commit_id, commit_ref, builder_maker, resolved_base) = match outcome {
                Outcome::Passed {
                    commit_id,
                    commit_ref,
                    builder_maker,
                    base_commit,
                    ..
                } => (
                    commit_id.clone(),
                    commit_ref.clone(),
                    builder_maker.clone(),
                    base_commit.clone(),
                ),
                _ => return None,
            };
            let (base_commit, inherited_maker, first_push) = match &item.details {
                ItemDetails::Attempt(a) => (
                    resolved_base
                        .or_else(|| a.base_commit.clone())
                        .unwrap_or_else(|| "EMPTY".to_string()),
                    builder_maker.or_else(|| a.builder_maker.clone()),
                    a.seed_empty_repo,
                ),
                _ => ("EMPTY".to_string(), builder_maker, false),
            };
            Some(base(
                ItemKind::Review,
                ItemDetails::Review(ReviewDetails {
                    base_commit,
                    tip_commit: commit_id,
                    commit_ref: Some(commit_ref),
                    builder_maker: inherited_maker,
                    builder_session,
                    reviewer: None,
                    reviewer_maker: None,
                    repair_round: 0,
                    first_push,
                }),
            ))
        }

        SuccessorAction::RetrySameAttempt => {
            let prev = match &item.details {
                ItemDetails::Attempt(a) => a,
                _ => return None,
            };
            Some(base(
                ItemKind::Attempt,
                ItemDetails::Attempt(AttemptDetails {
                    attempt_number: next_attempt_number,
                    failure_streak: prev.failure_streak,
                    source_tier: prev.source_tier,
                    builder: None,
                    builder_maker: None,
                    base_commit: None,
                    required_commits: Vec::new(),
                    start_commit: prev.start_commit.clone(),
                    commit_id: None,
                    commit_ref: None,
                    attached_review: prev.attached_review.clone(),
                    attached_log: prev.attached_log.clone(),
                    seed_empty_repo: prev.seed_empty_repo,
                    peak_kib: None,
                }),
            ))
        }

        SuccessorAction::RetryAttemptIncrementStreak => {
            let prev = match &item.details {
                ItemDetails::Attempt(a) => a,
                _ => return None,
            };
            Some(base(
                ItemKind::Attempt,
                ItemDetails::Attempt(AttemptDetails {
                    attempt_number: next_attempt_number,
                    failure_streak: prev.failure_streak.saturating_add(1),
                    source_tier: prev.source_tier,
                    builder: None,
                    builder_maker: None,
                    base_commit: None,
                    required_commits: Vec::new(),
                    start_commit: prev.start_commit.clone(),
                    commit_id: None,
                    commit_ref: None,
                    attached_review: prev.attached_review.clone(),
                    attached_log: prev.attached_log.clone(),
                    seed_empty_repo: prev.seed_empty_repo,
                    peak_kib: None,
                }),
            ))
        }

        SuccessorAction::EscalateStrongerAttempt => {
            let prev = match &item.details {
                ItemDetails::Attempt(a) => a,
                _ => return None,
            };
            Some(base(
                ItemKind::Attempt,
                ItemDetails::Attempt(AttemptDetails {
                    attempt_number: next_attempt_number,
                    failure_streak: prev.failure_streak.saturating_add(1),
                    source_tier: SourceTier::Stronger,
                    builder: None,
                    builder_maker: None,
                    base_commit: None,
                    required_commits: Vec::new(),
                    start_commit: prev.start_commit.clone(),
                    commit_id: None,
                    commit_ref: None,
                    attached_review: prev.attached_review.clone(),
                    attached_log: prev.attached_log.clone(),
                    seed_empty_repo: prev.seed_empty_repo,
                    peak_kib: None,
                }),
            ))
        }

        SuccessorAction::ReplanSliceSmaller => {
            let target_slice = item.slice_id.clone().unwrap_or_else(|| item.id.clone());
            Some(base(
                ItemKind::Order,
                ItemDetails::Order(OrderDetails {
                    title: format!("replan smaller: {target_slice}"),
                    plan_empty: false,
                    commissioned_slices: Vec::new(),
                    slice_bound: None,
                    replan_of: Some(target_slice),
                    // Inherited through the parent order (see `order_requires_other_maker`).
                    require_other_maker: false,
                    requested_by: None,
                }),
            ))
        }

        SuccessorAction::CreateCheck => {
            let rev = match &item.details {
                ItemDetails::Review(r) => r,
                _ => return None,
            };
            Some(base(
                ItemKind::Check,
                ItemDetails::Check(CheckDetails {
                    commit_id: rev.tip_commit.clone(),
                    commit_ref: rev.commit_ref.clone(),
                    base_commit: Some(rev.base_commit.clone()),
                    review_id: Some(item.id.clone()),
                    suite: "default".to_string(),
                    first_push: rev.first_push,
                    replayed_from: None,
                }),
            ))
        }

        SuccessorAction::RepairAttemptWithReview => {
            let feedback = match outcome {
                Outcome::Fix { feedback, .. } => feedback.clone(),
                _ => String::new(),
            };
            let (start_commit, seed_empty_repo) = match &item.details {
                ItemDetails::Review(r) => (Some(r.tip_commit.clone()), r.first_push),
                _ => (None, false),
            };
            let attached = if feedback.is_empty() {
                item.id.clone()
            } else {
                format!("{}: {feedback}", item.id)
            };
            Some(base(
                ItemKind::Attempt,
                ItemDetails::Attempt(AttemptDetails {
                    attempt_number: next_attempt_number,
                    failure_streak: 0,
                    source_tier: SourceTier::Standard,
                    builder: None,
                    builder_maker: None,
                    base_commit: None,
                    required_commits: Vec::new(),
                    start_commit,
                    commit_id: None,
                    commit_ref: None,
                    attached_review: Some(attached),
                    attached_log: None,
                    seed_empty_repo,
                    peak_kib: None,
                }),
            ))
        }

        SuccessorAction::RetryReview => {
            let rev = match &item.details {
                ItemDetails::Review(r) => r,
                _ => return None,
            };
            Some(base(
                ItemKind::Review,
                ItemDetails::Review(ReviewDetails {
                    base_commit: rev.base_commit.clone(),
                    tip_commit: rev.tip_commit.clone(),
                    commit_ref: rev.commit_ref.clone(),
                    builder_maker: rev.builder_maker.clone(),
                    builder_session: rev.builder_session.clone(),
                    reviewer: None,
                    reviewer_maker: None,
                    repair_round: rev.repair_round,
                    first_push: rev.first_push,
                }),
            ))
        }

        SuccessorAction::CheckReplayed | SuccessorAction::ReviewReplayed => {
            // A check finds main moved before it runs, a landing when it publishes.
            let (old_base, old_tip, review_id) = match &item.details {
                ItemDetails::Check(c) => (&c.base_commit, &c.commit_id, &c.review_id),
                ItemDetails::Landing(l) => (&l.base_commit, &l.commit_id, &l.review_id),
                _ => return None,
            };
            let Outcome::Replayed {
                base_commit,
                commit_id,
                ..
            } = outcome
            else {
                return None;
            };
            Some(if rule.action == SuccessorAction::CheckReplayed {
                base(
                    ItemKind::Check,
                    ItemDetails::Check(CheckDetails {
                        commit_id: commit_id.clone(),
                        commit_ref: None,
                        base_commit: Some(base_commit.clone()),
                        review_id: review_id.clone(),
                        suite: "default".to_string(),
                        first_push: false,
                        replayed_from: Some(CommitRange {
                            base_commit: old_base.clone().unwrap_or_default(),
                            tip_commit: old_tip.clone(),
                        }),
                    }),
                )
            } else {
                // Who built it is taken from the review of the range it replaces.
                base(
                    ItemKind::Review,
                    ItemDetails::Review(ReviewDetails {
                        base_commit: base_commit.clone(),
                        tip_commit: commit_id.clone(),
                        commit_ref: None,
                        builder_maker: None,
                        builder_session: None,
                        reviewer: None,
                        reviewer_maker: None,
                        repair_round: 0,
                        first_push: false,
                    }),
                )
            })
        }

        SuccessorAction::CreateLanding => {
            let chk = match &item.details {
                ItemDetails::Check(c) => c,
                _ => return None,
            };
            Some(base(
                ItemKind::Landing,
                ItemDetails::Landing(LandingDetails {
                    commit_id: chk.commit_id.clone(),
                    commit_ref: chk.commit_ref.clone(),
                    base_commit: chk.base_commit.clone(),
                    review_id: chk.review_id.clone(),
                    check_id: Some(item.id.clone()),
                    target_branch: "main".to_string(),
                    queue_ref: None,
                    first_push: chk.first_push,
                    replayed_from: chk.replayed_from.clone(),
                }),
            ))
        }

        SuccessorAction::RepairAttemptWithLog => {
            let log = match outcome {
                Outcome::Red { log } => log.clone(),
                Outcome::Refused { reason, log } => format!("{}: {log}", reason.as_str()),
                _ => String::new(),
            };
            let (start_commit, seed_empty_repo) = match &item.details {
                ItemDetails::Check(c) => (Some(c.commit_id.clone()), c.first_push),
                ItemDetails::Landing(l) => (Some(l.commit_id.clone()), l.first_push),
                _ => (None, false),
            };
            // A commit that is no longer kept cannot be continued from: built again from main.
            let lost = matches!(
                outcome,
                Outcome::Refused {
                    reason: RefusalReason::Lost,
                    ..
                }
            );
            let start_commit = start_commit.filter(|_| !lost);
            Some(base(
                ItemKind::Attempt,
                ItemDetails::Attempt(AttemptDetails {
                    attempt_number: next_attempt_number,
                    failure_streak: 0,
                    source_tier: SourceTier::Standard,
                    builder: None,
                    builder_maker: None,
                    base_commit: None,
                    required_commits: Vec::new(),
                    start_commit,
                    commit_id: None,
                    commit_ref: None,
                    attached_review: None,
                    attached_log: Some(log),
                    seed_empty_repo,
                    peak_kib: None,
                }),
            ))
        }

        SuccessorAction::WatchQueuedLanding => {
            let queue_ref = match outcome {
                Outcome::Queued { queue_ref } => queue_ref.clone(),
                _ => return None,
            };
            let prev = match &item.details {
                ItemDetails::Landing(l) => l,
                _ => return None,
            };
            Some(base(
                ItemKind::Landing,
                ItemDetails::Landing(LandingDetails {
                    commit_id: prev.commit_id.clone(),
                    commit_ref: prev.commit_ref.clone(),
                    base_commit: prev.base_commit.clone(),
                    review_id: prev.review_id.clone(),
                    check_id: prev.check_id.clone(),
                    target_branch: prev.target_branch.clone(),
                    queue_ref: Some(queue_ref),
                    first_push: prev.first_push,
                    replayed_from: prev.replayed_from.clone(),
                }),
            ))
        }

        SuccessorAction::RetryLanding => {
            let prev = match &item.details {
                ItemDetails::Landing(l) => l,
                _ => return None,
            };
            Some(base(
                ItemKind::Landing,
                ItemDetails::Landing(LandingDetails {
                    commit_id: prev.commit_id.clone(),
                    commit_ref: prev.commit_ref.clone(),
                    base_commit: prev.base_commit.clone(),
                    review_id: prev.review_id.clone(),
                    check_id: prev.check_id.clone(),
                    target_branch: prev.target_branch.clone(),
                    queue_ref: None,
                    first_push: prev.first_push,
                    replayed_from: prev.replayed_from.clone(),
                }),
            ))
        }

        SuccessorAction::SeedEmptyRepoAttempt => {
            let log = match outcome {
                Outcome::Refused { log, .. } => log.clone(),
                _ => "empty repository needs initial signed commit".to_string(),
            };
            Some(base(
                ItemKind::Attempt,
                ItemDetails::Attempt(AttemptDetails {
                    attempt_number: next_attempt_number,
                    failure_streak: 0,
                    source_tier: SourceTier::Standard,
                    builder: None,
                    builder_maker: None,
                    base_commit: None,
                    required_commits: Vec::new(),
                    start_commit: None,
                    commit_id: None,
                    commit_ref: None,
                    attached_review: None,
                    attached_log: Some(log),
                    seed_empty_repo: true,
                    peak_kib: None,
                }),
            ))
        }
    }
}

/// Render [`SUCCESSOR_TABLE`] as a Markdown table.
pub fn format_rules_markdown() -> String {
    let mut out = String::from("| Rule | Kind | Outcome | Successor |\n|---|---|---|---|\n");
    for row in SUCCESSOR_TABLE {
        out.push_str(&format!(
            "| `{}` | `{}` | {} | {} |\n",
            row.id,
            row.kind.as_str(),
            row.outcome_label,
            row.successor_label
        ));
    }
    out
}
