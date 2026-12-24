//! Data model for the durable `cida` work-item ledger.

use serde::{Deserialize, Serialize};
use std::fmt;

/// The six kinds of work items tracked by the ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    Order,
    Slice,
    Attempt,
    Review,
    Check,
    Landing,
}

impl ItemKind {
    pub const ALL: &'static [ItemKind] = &[
        ItemKind::Order,
        ItemKind::Slice,
        ItemKind::Attempt,
        ItemKind::Review,
        ItemKind::Check,
        ItemKind::Landing,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            ItemKind::Order => "order",
            ItemKind::Slice => "slice",
            ItemKind::Attempt => "attempt",
            ItemKind::Review => "review",
            ItemKind::Check => "check",
            ItemKind::Landing => "landing",
        }
    }

    pub const fn prefix(self) -> &'static str {
        match self {
            ItemKind::Order => "ord",
            ItemKind::Slice => "slc",
            ItemKind::Attempt => "att",
            ItemKind::Review => "rev",
            ItemKind::Check => "chk",
            ItemKind::Landing => "lnd",
        }
    }

    pub fn parse(s: &str) -> Option<ItemKind> {
        match s {
            "order" => Some(ItemKind::Order),
            "slice" => Some(ItemKind::Slice),
            "attempt" => Some(ItemKind::Attempt),
            "review" => Some(ItemKind::Review),
            "check" => Some(ItemKind::Check),
            "landing" => Some(ItemKind::Landing),
            _ => None,
        }
    }
}

impl fmt::Display for ItemKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Lifecycle state of a work item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemState {
    /// Blocked on unmet prerequisites or an active child work item.
    Waiting,
    /// Eligible to run immediately (prerequisites met, unheld, unleased).
    Ready,
    /// Currently leased by a worker process.
    Running,
    /// Explicitly paused with a recorded hold reason.
    Held,
    /// Reached a terminal outcome.
    Terminal,
}

impl ItemState {
    pub const fn as_str(self) -> &'static str {
        match self {
            ItemState::Waiting => "waiting",
            ItemState::Ready => "ready",
            ItemState::Running => "running",
            ItemState::Held => "held",
            ItemState::Terminal => "terminal",
        }
    }

    pub fn parse(s: &str) -> Option<ItemState> {
        match s {
            "waiting" => Some(ItemState::Waiting),
            "ready" => Some(ItemState::Ready),
            "running" => Some(ItemState::Running),
            "held" => Some(ItemState::Held),
            "terminal" => Some(ItemState::Terminal),
            _ => None,
        }
    }
}

impl fmt::Display for ItemState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Strength tier of the builder source used for an attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceTier {
    Standard,
    Stronger,
}

impl SourceTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            SourceTier::Standard => "standard",
            SourceTier::Stronger => "stronger",
        }
    }
}

impl fmt::Display for SourceTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Reason class for a failed builder attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    /// Transient transport/network/clone/provider error; retried without escalating.
    Transport,
    /// Build, gate, or code failure; counts toward escalation and replanning.
    Build,
}

impl FailureClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            FailureClass::Transport => "transport",
            FailureClass::Build => "build",
        }
    }

    pub fn parse(s: &str) -> Option<FailureClass> {
        match s {
            "transport" => Some(FailureClass::Transport),
            "build" => Some(FailureClass::Build),
            _ => None,
        }
    }
}

impl fmt::Display for FailureClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Who gave a verdict. A model is told apart from the builder by its maker and its session, a
/// person only by not being the builder.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReviewerKind {
    #[default]
    Model,
    Person,
}

impl ReviewerKind {
    pub fn parse(s: &str) -> Option<ReviewerKind> {
        match s {
            "model" => Some(ReviewerKind::Model),
            "person" => Some(ReviewerKind::Person),
            _ => None,
        }
    }

    pub fn is_model(&self) -> bool {
        *self == ReviewerKind::Model
    }
}

/// Reason a landing publication was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalReason {
    /// Transient network or forge transport failure: retry landing the same tip.
    Transport,
    /// Target branch moved / merge conflict: rebase/repair attempt, then fresh review & check.
    Conflict,
    /// Forge landing check failed or generated file drifted: repair attempt with log attached.
    CheckFailed,
    /// Policy refusal (e.g. secret pattern, unsigned commit): repair attempt with detail attached.
    Policy,
    /// Empty repository with no main branch yet: seed signed first commit and first-push.
    EmptyRepo,
    /// The reviewed commit is no longer kept: build again from main.
    Lost,
}

impl RefusalReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            RefusalReason::Transport => "transport",
            RefusalReason::Conflict => "conflict",
            RefusalReason::CheckFailed => "check_failed",
            RefusalReason::Policy => "policy",
            RefusalReason::EmptyRepo => "empty_repo",
            RefusalReason::Lost => "lost",
        }
    }

    pub fn parse(s: &str) -> Option<RefusalReason> {
        match s {
            "transport" => Some(RefusalReason::Transport),
            "conflict" => Some(RefusalReason::Conflict),
            "check_failed" | "check-failed" => Some(RefusalReason::CheckFailed),
            "policy" => Some(RefusalReason::Policy),
            "empty_repo" | "empty-repo" => Some(RefusalReason::EmptyRepo),
            "lost" => Some(RefusalReason::Lost),
            _ => None,
        }
    }
}

impl fmt::Display for RefusalReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Stands for a builder or reviewer whose maker nobody reported.
pub const UNKNOWN_MAKER: &str = "unknown";

/// Terminal outcome recorded for a work item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Outcome {
    /// Order completed (plan empty and every commissioned slice landed or abandoned).
    Done,
    /// Slice or landing published into the target branch.
    Landed { commit_id: String },
    /// Slice replaced by named smaller slices.
    Superseded { by: Vec<String> },
    /// Attempt succeeded with an immutable commit under its own ref.
    Passed {
        commit_id: String,
        commit_ref: String,
        /// Base the builder actually worked from, when the executor resolved it (no slice base,
        /// or a repair rebased onto a moved target branch). The review covers `base..commit_id`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_commit: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        builder: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        builder_maker: Option<String>,
        /// Session that built the commit; a review from the same session is refused.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        builder_session: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        peak_kib: Option<u64>,
    },
    /// Attempt failed with a classified reason.
    Failed { class: FailureClass, reason: String },
    /// Attempt exceeded its execution timeout.
    TimedOut { reason: String },
    /// Review approved an exact `base..tip` by a named reviewer independent of the builder.
    Land {
        /// A model's name, or a person as `<login>@<forge host>`.
        reviewer: String,
        #[serde(default, skip_serializing_if = "ReviewerKind::is_model")]
        reviewer_kind: ReviewerKind,
        /// Of a model only; empty for a person.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        reviewer_maker: String,
        reviewed_base: String,
        reviewed_tip: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reviewer_session: Option<String>,
    },
    /// Review requested changes; triggers a repair attempt with the review attached.
    Fix {
        reviewer: String,
        #[serde(default, skip_serializing_if = "ReviewerKind::is_model")]
        reviewer_kind: ReviewerKind,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        reviewer_maker: String,
        feedback: String,
        /// The range that was judged, as in `Land`. Empty only in records written before it
        /// was demanded.
        #[serde(default)]
        reviewed_base: String,
        #[serde(default)]
        reviewed_tip: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reviewer_session: Option<String>,
    },
    /// Review verdict could not be accepted (malformed, wrong tip, or same maker).
    Invalid { reason: String },
    /// Check suite passed on the exact commit.
    Green,
    /// Check suite failed on the exact commit; triggers a repair attempt with the log attached.
    Red { log: String },
    /// Landing was refused for a specific reason.
    Refused { reason: RefusalReason, log: String },
    /// The target moved under a reviewed change, which was replayed on it without a session.
    Replayed {
        /// The target's main it now stands on, and the new tip.
        base_commit: String,
        commit_id: String,
        /// Every commit's change is the one that was reviewed.
        identical: bool,
    },
    /// Landing entered a merge/push queue and requires settlement follow-up.
    Queued { queue_ref: String },
    /// Explicitly abandoned with a mandatory reason and actor.
    Abandoned { reason: String, by: String },
}

impl Outcome {
    pub fn label(&self) -> &'static str {
        match self {
            Outcome::Done => "done",
            Outcome::Landed { .. } => "landed",
            Outcome::Superseded { .. } => "superseded",
            Outcome::Passed { .. } => "passed",
            Outcome::Failed { .. } => "failed",
            Outcome::TimedOut { .. } => "timed_out",
            Outcome::Land { .. } => "land",
            Outcome::Fix { .. } => "fix",
            Outcome::Invalid { .. } => "invalid",
            Outcome::Green => "green",
            Outcome::Red { .. } => "red",
            Outcome::Refused { .. } => "refused",
            Outcome::Replayed { .. } => "replayed",
            Outcome::Queued { .. } => "queued",
            Outcome::Abandoned { .. } => "abandoned",
        }
    }

    pub fn is_landed(&self) -> bool {
        matches!(self, Outcome::Landed { .. })
    }

    pub fn is_abandoned(&self) -> bool {
        matches!(self, Outcome::Abandoned { .. })
    }
}

/// Renewable lease held by a running worker process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    pub holder: String,
    pub pid: u32,
    pub boot_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_starttime: Option<u64>,
    pub acquired_at: i64,
    pub renewed_at: i64,
    pub expires_at: i64,
}

/// Recorded reason why an item is explicitly held.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldRecord {
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub since: i64,
    #[serde(default)]
    pub cause: HoldCause,
}

/// Where a hold comes from, which decides what lifts it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldCause {
    /// Put on this very item.
    #[default]
    Manual,
    /// Taken over from the held slice the item works for; lifted with it.
    Slice,
    /// A prerequisite was abandoned; lifted only by superseding or abandoning the dependent.
    AbandonedPrerequisite,
    /// The slice's repair rounds are used up; lifting it grants new ones.
    RepairBound,
    /// The slice says neither who may compute it nor what kind of work it is; lifted only by
    /// superseding or abandoning it.
    Unclassified,
    /// The owner held the order the item belongs to; lifted with that order's hold.
    Order,
}

/// Details specific to an `Order` item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderDetails {
    pub title: String,
    pub plan_empty: bool,
    pub commissioned_slices: Vec<String>,
    /// The most slices that may be added to this order; set before its planner is started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slice_bound: Option<u32>,
    /// When set, this order was created to replan a slice into smaller slices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replan_of: Option<String>,
    /// Critical work: its reviews must come from another maker than the builder's, whatever the
    /// session ids say.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_other_maker: bool,
    /// Who asked for the work, as `<login>@<forge host>`; a replan order has its order's. Absent
    /// in records written before it was asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_by: Option<String>,
}

/// Who may compute a piece of work, from the widest circle to the narrowest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Zone {
    Public,
    Private,
    Confidential,
}

impl Zone {
    pub const fn as_str(self) -> &'static str {
        match self {
            Zone::Public => "public",
            Zone::Private => "private",
            Zone::Confidential => "confidential",
        }
    }

    pub fn parse(s: &str) -> Option<Zone> {
        [Zone::Public, Zone::Private, Zone::Confidential]
            .into_iter()
            .find(|z| z.as_str() == s)
    }
}

/// The kind of work a model is asked to do, by the ids of the model profiles (corbet-ai/caip).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkKind {
    Act,
    AgenticCoding,
    ClosedSetDecision,
    CodeReview,
    Planning,
}

impl WorkKind {
    pub const ALL: [WorkKind; 5] = [
        WorkKind::Act,
        WorkKind::AgenticCoding,
        WorkKind::ClosedSetDecision,
        WorkKind::CodeReview,
        WorkKind::Planning,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            WorkKind::Act => "act",
            WorkKind::AgenticCoding => "agentic-coding",
            WorkKind::ClosedSetDecision => "closed-set-decision",
            WorkKind::CodeReview => "code-review",
            WorkKind::Planning => "planning",
        }
    }

    pub fn parse(s: &str) -> Option<WorkKind> {
        WorkKind::ALL.into_iter().find(|k| k.as_str() == s)
    }
}

/// What every new slice says about itself. There is no default for either.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SliceClass {
    pub zone: Zone,
    pub work_kind: WorkKind,
}

/// Replays after which a slice is the next one to land in its repository.
pub const REPLAYS_BEFORE_FIRST: u32 = 3;

/// Details specific to a `Slice` item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SliceDetails {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brief: Option<String>,
    pub failure_streak: u32,
    pub current_tier: SourceTier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_work_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_ref: Option<String>,
    #[serde(default)]
    pub superseded_by: Vec<String>,
    /// The paths of the repository this slice works on; none when it was not said.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    /// Its commits were all made by our own builders, so they may be rewritten onto a moved
    /// main. Anybody else's commits are never rewritten.
    #[serde(default)]
    pub may_rewrite: bool,
    /// How often its change was replayed because main had moved. From [`REPLAYS_BEFORE_FIRST`]
    /// on it lands first in its repository.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub replays: u32,
    /// The red commit of the main branch this slice repairs: it alone may land on that commit.
    /// Set by a person when the slice is added; no replacement and no replan carries it over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repairs: Option<String>,
    /// The commit a landing of this slice still got onto main after it was superseded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landed_commit: Option<String>,
    /// Retries and repairs so far, over all paths; bounded.
    #[serde(default)]
    pub repair_rounds: u32,
    /// Who may compute this slice. None only in records written before it was demanded; such a
    /// slice is held.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zone: Option<Zone>,
    /// What kind of work building it is. None as for `zone`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_kind: Option<WorkKind>,
}

/// Details specific to an `Attempt` item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptDetails {
    pub attempt_number: u32,
    /// Consecutive non-transport failure count on the slice prior to this attempt.
    pub failure_streak: u32,
    pub source_tier: SourceTier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builder_maker: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// The base the builder reported. None until it passed: an attempt is built on the target's
    /// main as it is when the attempt starts.
    pub base_commit: Option<String>,
    /// Landed commits of the slice's prerequisites in the same repository; that main must
    /// contain them.
    #[serde(default)]
    pub required_commits: Vec<String>,
    /// Commit a repair attempt starts from (the reviewed or checked tip); `None` for a first build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_id: Option<String>,
    /// Immutable ref keeping `commit_id` reachable (never reset away).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_ref: Option<String>,
    /// Review item ID / feedback attached when repairing a `Review::Fix`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attached_review: Option<String>,
    /// Check or landing log attached when repairing a `Check::Red` or `Landing::Refused`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attached_log: Option<String>,
    /// True when creating a signed first commit on an empty repository.
    #[serde(default)]
    pub seed_empty_repo: bool,
    /// Measured peak memory in KiB (used by the dispatcher to refine future allowances).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_kib: Option<u64>,
}

/// Details specific to a `Review` item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewDetails {
    pub base_commit: String,
    pub tip_commit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builder_maker: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builder_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer_maker: Option<String>,
    pub repair_round: u32,
    #[serde(default)]
    pub first_push: bool,
}

/// Details specific to a `Check` item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckDetails {
    pub commit_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_id: Option<String>,
    pub suite: String,
    #[serde(default)]
    pub first_push: bool,
    /// The reviewed range this one is an unchanged replay of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replayed_from: Option<CommitRange>,
}

/// Details specific to a `Landing` item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandingDetails {
    pub commit_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_id: Option<String>,
    pub target_branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_ref: Option<String>,
    #[serde(default)]
    pub first_push: bool,
    /// The reviewed range this one is an unchanged replay of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replayed_from: Option<CommitRange>,
}

/// A range of commits, `base..tip`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitRange {
    pub base_commit: String,
    pub tip_commit: String,
}

/// Kind-specific payload of a [`WorkItem`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ItemDetails {
    Order(OrderDetails),
    Slice(SliceDetails),
    Attempt(AttemptDetails),
    Review(ReviewDetails),
    Check(CheckDetails),
    Landing(LandingDetails),
}

impl ItemDetails {
    pub const fn kind(&self) -> ItemKind {
        match self {
            ItemDetails::Order(_) => ItemKind::Order,
            ItemDetails::Slice(_) => ItemKind::Slice,
            ItemDetails::Attempt(_) => ItemKind::Attempt,
            ItemDetails::Review(_) => ItemKind::Review,
            ItemDetails::Check(_) => ItemKind::Check,
            ItemDetails::Landing(_) => ItemKind::Landing,
        }
    }
}

/// A request to give an item up, noted while a job of it still runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbandonRequest {
    pub reason: String,
    pub by: String,
    pub since: i64,
}

/// One durable work item in the ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkItem {
    pub id: String,
    pub kind: ItemKind,
    pub repo: String,
    pub state: ItemState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slice_id: Option<String>,
    #[serde(default)]
    pub prerequisites: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<Lease>,
    /// The latest lease as it was taken or renewed. It stays when the lease ends, so that a
    /// reader sees who held the item and until when.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_lease: Option<Lease>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold: Option<HoldRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Outcome>,
    #[serde(default)]
    pub successor_ids: Vec<String>,
    /// Measured peak memory (KiB) of this job's cgroup when it finished (used to refine future
    /// allowances for the same kind of job).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_kib: Option<u64>,
    /// Given up while a job of it ran: nothing more of it is started, what runs is ended, and
    /// then the end is written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abandoning: Option<AbandonRequest>,
    pub created_at: i64,
    pub updated_at: i64,
    pub details: ItemDetails,
}

/// Specification of a replacement slice when superseding a larger slice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewSliceSpec {
    pub id: Option<String>,
    pub title: String,
    pub brief: Option<String>,
    pub prerequisites: Vec<String>,
}

/// Status of a single prerequisite reported by `why`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrereqStatus {
    pub id: String,
    pub kind: ItemKind,
    pub repo: String,
    pub state: ItemState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
}

/// Structured answer to `cida ledger why <item>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum WhyReason {
    WaitingOnPrerequisites {
        unmet: Vec<PrereqStatus>,
    },
    WaitingOnActiveWork {
        child_id: String,
        child_kind: ItemKind,
        child_state: ItemState,
        detail: String,
    },
    Held {
        hold: HoldRecord,
    },
    Running {
        lease: Lease,
        expired: bool,
        process_alive: bool,
    },
    Ready {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        order_blockers: Option<OrderBlockers>,
    },
    Terminal {
        outcome: String,
        successor_ids: Vec<String>,
    },
}

/// Why an open `Order` cannot yet become `done`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderBlockers {
    pub plan_empty: bool,
    pub unlanded_slices: Vec<String>,
}

/// Full report returned by `Ledger::why`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhyReport {
    pub id: String,
    pub kind: ItemKind,
    pub repo: String,
    pub state: ItemState,
    pub reason: WhyReason,
    pub summary: String,
}

/// Summary of repairs performed by [`crate::ledger::Ledger::reconcile`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileReport {
    pub reclaimed_expired: Vec<String>,
    pub reclaimed_dead_pid: Vec<String>,
    pub created_missing_successors: Vec<String>,
    pub landed_slices: Vec<String>,
    pub released_waiting: Vec<String>,
}

impl ReconcileReport {
    pub fn is_empty(&self) -> bool {
        self.reclaimed_expired.is_empty()
            && self.reclaimed_dead_pid.is_empty()
            && self.created_missing_successors.is_empty()
            && self.landed_slices.is_empty()
            && self.released_waiting.is_empty()
    }
}

/// Errors returned by ledger operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LedgerError {
    Io(String),
    Corrupt(String),
    NotFound(String),
    DuplicateId(String),
    InvalidInput(String),
    InvalidTransition(String),
    CycleDetected(String),
    AlreadyLeased {
        id: String,
        holder: String,
        pid: u32,
        expires_at: i64,
    },
    LeaseMismatch {
        id: String,
        expected: String,
        actual: String,
    },
    OrderNotComplete {
        order_id: String,
        plan_empty: bool,
        unlanded_slices: Vec<String>,
    },
    SameMakerReview {
        builder_maker: String,
        reviewer_maker: String,
    },
    SameSessionReview {
        session: String,
    },
    ReviewedTipMismatch {
        expected_base: String,
        expected_tip: String,
        got_base: String,
        got_tip: String,
    },
    /// A landing reported a commit other than the reviewed and checked one.
    LandedCommitMismatch {
        expected: String,
        got: String,
    },
}

impl fmt::Display for LedgerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LedgerError::Io(m) => write!(f, "ledger I/O error: {m}"),
            LedgerError::Corrupt(m) => write!(f, "corrupt ledger: {m}"),
            LedgerError::NotFound(id) => write!(f, "item not found: {id}"),
            LedgerError::DuplicateId(id) => write!(f, "item id already exists: {id}"),
            LedgerError::InvalidInput(m) => write!(f, "invalid input: {m}"),
            LedgerError::InvalidTransition(m) => write!(f, "invalid transition: {m}"),
            LedgerError::CycleDetected(m) => write!(f, "prerequisite cycle detected: {m}"),
            LedgerError::AlreadyLeased {
                id,
                holder,
                pid,
                expires_at,
            } => write!(
                f,
                "item {id} is already leased by {holder} (pid {pid}, expires at {expires_at})"
            ),
            LedgerError::LeaseMismatch {
                id,
                expected,
                actual,
            } => write!(
                f,
                "lease holder mismatch for {id}: held by {expected}, got {actual}"
            ),
            LedgerError::OrderNotComplete {
                order_id,
                plan_empty,
                unlanded_slices,
            } => write!(
                f,
                "order {order_id} cannot become done (plan_empty={plan_empty}, unlanded_slices={})",
                if unlanded_slices.is_empty() {
                    "none".to_string()
                } else {
                    unlanded_slices.join(",")
                }
            ),
            LedgerError::SameMakerReview {
                builder_maker,
                reviewer_maker,
            } if builder_maker == UNKNOWN_MAKER => write!(
                f,
                "review cannot land: the builder's maker is unknown, so reviewer maker '{reviewer_maker}' cannot be shown independent"
            ),
            LedgerError::SameMakerReview {
                builder_maker,
                reviewer_maker,
            } => write!(
                f,
                "review refused: reviewer maker '{reviewer_maker}' matches builder maker '{builder_maker}' \
                 without two different session ids, or the order demands another maker"
            ),
            LedgerError::SameSessionReview { session } => write!(
                f,
                "review refused: session '{session}' built the work it reviews"
            ),
            LedgerError::ReviewedTipMismatch {
                expected_base,
                expected_tip,
                got_base,
                got_tip,
            } => write!(
                f,
                "review tip mismatch: expected {expected_base}..{expected_tip}, got {got_base}..{got_tip}"
            ),
            LedgerError::LandedCommitMismatch { expected, got } => write!(
                f,
                "landing of {expected} cannot be recorded as landed with {got}"
            ),
        }
    }
}

impl std::error::Error for LedgerError {}

fn is_zero(n: &u32) -> bool {
    *n == 0
}
