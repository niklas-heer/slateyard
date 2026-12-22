//! Inputs and outputs of [`crate::BoardStore`] operations.
//!
//! Inputs are serializable so idempotency receipts can fingerprint them. Outputs are
//! serializable so an identical retry can return the saved response unchanged.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use slateyard_model::{
    AttemptId, Board, BoardEvent, Card, Channel, EffectId, EffectIntent, Epoch, EventSeq, Hook,
    HookId, HookRun, InstanceId, LatchrunAliasRecord, LeaseAttempt, LeaseProof, LockedDependency,
    ProposedMutation, RequestId, RunnerKind, RunnerOptions, Schedule, ScheduleId, ScheduleMode,
    ScheduleRun, ScheduleRunId, SchemaId, ScriptKind, ScriptPackage, ScriptPlan, ScriptRevision,
    ScriptRevisionId, Thread, ThreadNumber, ThreadState,
};

pub use slateyard_model::FleetThread;

use crate::error::{CoreError, CoreResult};

/// Actor label used for events written by the store itself (sweeps, recovery, restore).
pub const SYSTEM_ACTOR: &str = "slateyard";

/// Consecutive failed runs after which a hook or schedule disables itself.
pub const CIRCUIT_BREAKER_THRESHOLD: u32 = 5;

/// Maximum byte length of actor labels.
pub const MAX_ACTOR_BYTES: usize = 128;

/// Who is writing, plus an optional idempotency key.
///
/// When a request ID is present, the store saves the response under `(actor, request_id)`.
/// An identical retry returns the saved response without re-running the mutation; a retry
/// with different arguments fails with [`slateyard_model::ErrorCode::RequestConflict`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteContext {
    actor: String,
    request_id: Option<RequestId>,
}

impl WriteContext {
    /// Create a context for `actor`.
    ///
    /// # Errors
    /// Returns [`CoreError::InvalidInput`] if the actor is blank, too long, or contains
    /// control characters.
    pub fn new(actor: impl Into<String>) -> CoreResult<Self> {
        let actor = actor.into();
        validate_actor(&actor)?;
        Ok(Self {
            actor,
            request_id: None,
        })
    }

    /// Attach an idempotency request ID.
    #[must_use]
    pub fn with_request_id(mut self, request_id: RequestId) -> Self {
        self.request_id = Some(request_id);
        self
    }

    /// Acting participant.
    #[must_use]
    pub fn actor(&self) -> &str {
        &self.actor
    }

    /// Optional idempotency key.
    #[must_use]
    pub const fn request_id(&self) -> Option<&RequestId> {
        self.request_id.as_ref()
    }
}

pub(crate) fn validate_actor(actor: &str) -> CoreResult<()> {
    if actor.trim().is_empty() {
        return Err(CoreError::invalid("actor must not be empty"));
    }
    if actor.len() > MAX_ACTOR_BYTES || actor.chars().any(char::is_control) {
        return Err(CoreError::invalid(format!(
            "actor must be at most {MAX_ACTOR_BYTES} bytes without control characters"
        )));
    }
    Ok(())
}

/// Create or ensure a board exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitBoard {
    /// Board name.
    pub name: String,
    /// Optional repository root path.
    pub repo_root: Option<String>,
    /// Optional canonical Git common directory.
    pub git_common_dir: Option<String>,
    /// Initial channel name (defaults to `general`).
    pub default_channel: Option<String>,
}

/// Result of [`InitBoard`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardInit {
    /// Board metadata.
    pub board: Board,
    /// Initial channel.
    pub default_channel: Channel,
    /// Whether the board was created by this call.
    pub created: bool,
}

/// Add a channel to a board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateChannel {
    /// Board name.
    pub board: String,
    /// Channel name.
    pub name: String,
    /// Optional default schema revision for the channel.
    pub default_schema_id: Option<SchemaId>,
}

/// Register an immutable custom schema revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddSchema {
    /// Board name.
    pub board: String,
    /// Custom card type name (built-in names are reserved).
    pub card_type: String,
    /// JSON Schema Draft 2020-12 document.
    pub schema: serde_json::Value,
}

/// Open a new thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateThread {
    /// Board name.
    pub board: String,
    /// Channel name.
    pub channel: String,
    /// Thread title.
    pub title: String,
    /// Initial labels.
    pub labels: Vec<String>,
    /// Optional key that makes creation create-or-get: while an open thread on the board
    /// carries the same key, that thread is returned instead of a new one.
    ///
    /// Skipped when absent so idempotency fingerprints of keyless requests stay stable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_key: Option<String>,
}

/// Result of [`BoardStore::create_thread`](crate::BoardStore::create_thread).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "CreateThreadReceipt")]
pub struct CreateThreadResult {
    /// The new thread, or the open thread that already carried the external key.
    pub thread: Thread,
    /// Whether this call created the thread (`false` when an open thread was returned).
    pub created: bool,
}

/// Saved `create_thread` receipts: the current shape, or the bare thread saved by builds
/// before external keys, which always created a thread.
#[derive(Deserialize)]
#[serde(untagged)]
enum CreateThreadReceipt {
    Current { thread: Thread, created: bool },
    Legacy(Thread),
}

impl From<CreateThreadReceipt> for CreateThreadResult {
    fn from(receipt: CreateThreadReceipt) -> Self {
        match receipt {
            CreateThreadReceipt::Current { thread, created } => Self { thread, created },
            CreateThreadReceipt::Legacy(thread) => Self {
                thread,
                created: true,
            },
        }
    }
}

/// Filters for listing threads.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadFilter {
    /// Optional channel name.
    pub channel: Option<String>,
    /// Optional lifecycle state.
    pub state: Option<ThreadState>,
    /// Optional label.
    pub label: Option<String>,
    /// Optional external key (matches threads in any state).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_key: Option<String>,
}

/// Threads plus the event cursor from the same read snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadList {
    /// Matching threads ordered by number.
    pub threads: Vec<Thread>,
    /// Event cursor of the snapshot.
    pub cursor: EventSeq,
}

/// Thread, cards, attempts, and the event cursor from one read snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadDetail {
    /// Thread metadata.
    pub thread: Thread,
    /// Cards in posting order.
    pub cards: Vec<Card>,
    /// Lease attempts in epoch order.
    pub attempts: Vec<LeaseAttempt>,
    /// Event cursor of the snapshot.
    pub cursor: EventSeq,
}

/// Add or remove a thread label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelThread {
    /// Board name.
    pub board: String,
    /// Thread number.
    pub thread: ThreadNumber,
    /// Label text.
    pub label: String,
    /// `true` adds, `false` removes.
    pub add: bool,
}

/// Close an open thread as cancelled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelThread {
    /// Board name.
    pub board: String,
    /// Thread number.
    pub thread: ThreadNumber,
    /// Why the thread is cancelled, recorded in the `thread.cancelled` event.
    pub reason: Option<String>,
}

/// Result of cancelling a thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cancelled {
    /// The cancelled thread.
    pub thread: Thread,
    /// Dead attempt that the cancellation expired inline first.
    pub expired: Option<LeaseAttempt>,
    /// Runner stop persisted by that expiry.
    pub effects: Vec<EffectIntent>,
}

/// Open a done or cancelled thread again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReopenThread {
    /// Board name.
    pub board: String,
    /// Thread number.
    pub thread: ThreadNumber,
}

/// Post a typed card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostCard {
    /// Board name.
    pub board: String,
    /// Thread number.
    pub thread: ThreadNumber,
    /// Card type.
    pub card_type: String,
    /// Card payload.
    pub data: serde_json::Value,
    /// Lease proof; required for progress card types and renews the lease when present.
    pub proof: Option<LeaseProof>,
}

/// Result of posting a card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardPosted {
    /// Created card.
    pub card: Card,
    /// Whether the post renewed the caller's lease.
    pub renewed: bool,
    /// Remaining lease time after renewal.
    pub remaining_ms: Option<u64>,
}

/// Claim a specific thread or the oldest open unclaimed match. The claimant is the
/// [`WriteContext`] actor.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimThread {
    /// Board name.
    pub board: String,
    /// Specific thread, or `None` for the oldest open unclaimed thread.
    pub thread: Option<ThreadNumber>,
    /// Channel filter when `thread` is `None`.
    pub channel: Option<String>,
    /// Label filter when `thread` is `None`.
    pub label: Option<String>,
    /// Lease TTL in seconds (defaults to [`slateyard_model::DEFAULT_LEASE_TTL_SECS`]).
    pub ttl_secs: Option<u64>,
    /// Request a worktree when the board is Git-backed.
    pub worktree: bool,
    /// Runner backend.
    pub runner: RunnerKind,
    /// Command to launch in the runner.
    pub command: Vec<String>,
    /// Runner-specific launch options (T3 Code provider, model, and model options). Left out
    /// of the fingerprint when empty, so receipts written before the field existed still match.
    #[serde(default, skip_serializing_if = "RunnerOptions::is_empty")]
    pub runner_options: RunnerOptions,
    /// Explicit base commit for the worktree, as the caller requested it.
    pub base_commit: Option<String>,
    /// Commit the daemon resolved for the worktree (the requested commit, a prior attempt's
    /// `HEAD`, or the repository `HEAD`). It is stored on the worktree intent but left out
    /// of the idempotency fingerprint, so an identical retry still matches its receipt after
    /// the repository `HEAD` moves.
    #[serde(skip)]
    pub resolved_base_commit: Option<String>,
    /// Prior attempt whose commits to carry forward.
    pub from_attempt: Option<AttemptId>,
    /// Resume from the caller's own immediately prior expired or invalidated attempt.
    pub resume: bool,
}

/// Result of a successful claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claimed {
    /// Claimed thread number.
    pub thread: ThreadNumber,
    /// Claimant.
    pub actor: String,
    /// Issued lease proof.
    pub proof: LeaseProof,
    /// Remaining lease time in milliseconds.
    pub remaining_ms: u64,
    /// Approximate UTC expiry in milliseconds.
    pub expires_at_ms: i64,
    /// The new attempt record.
    pub attempt: LeaseAttempt,
    /// Effect intents persisted by the claim (worktree provision, runner start, and any
    /// runner stop from an inline takeover).
    pub effects: Vec<EffectIntent>,
    /// Dead attempt that this claim expired inline before taking over.
    pub took_over: Option<LeaseAttempt>,
    /// Prior attempt referenced by `resume` or `from_attempt`.
    pub prior_attempt: Option<LeaseAttempt>,
}

/// Explicitly renew a live lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenewLease {
    /// Board name.
    pub board: String,
    /// Thread number.
    pub thread: ThreadNumber,
    /// Live lease proof.
    pub proof: LeaseProof,
    /// New TTL in seconds (defaults to the attempt's current TTL).
    pub ttl_secs: Option<u64>,
}

/// Result of renewing a lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Renewed {
    /// Thread number.
    pub thread: ThreadNumber,
    /// Attempt epoch.
    pub epoch: Epoch,
    /// Remaining lease time in milliseconds.
    pub remaining_ms: u64,
    /// Approximate UTC expiry in milliseconds.
    pub expires_at_ms: i64,
}

/// Release or complete a live lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseLease {
    /// Board name.
    pub board: String,
    /// Thread number.
    pub thread: ThreadNumber,
    /// Live lease proof.
    pub proof: LeaseProof,
    /// Mark the thread `done`.
    pub done: bool,
    /// Keep the runner session alive for inspection.
    pub keep_session: bool,
}

/// Result of releasing a lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Released {
    /// Thread number.
    pub thread: ThreadNumber,
    /// Thread lifecycle state after release.
    pub state: ThreadState,
    /// Closed attempt.
    pub attempt: LeaseAttempt,
    /// Effect intents enqueued by the release.
    pub effects: Vec<EffectIntent>,
}

/// Attempts closed by an expiry sweep and the intents it enqueued.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SweepReport {
    /// Attempts marked `expired`.
    pub expired: Vec<LeaseAttempt>,
    /// Runner stop intents enqueued.
    pub effects: Vec<EffectIntent>,
}

/// Startup reconciliation report.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileReport {
    /// Attempts from a previous boot marked `invalidated`.
    pub invalidated: Vec<LeaseAttempt>,
    /// Intents enqueued while invalidating.
    pub effects: Vec<EffectIntent>,
    /// All open intents (pending, admitted, unresolved) needing external reconciliation.
    pub open_effects: Vec<EffectIntent>,
    /// Identity rotation applied because the database was restored from a backup.
    pub restored: Option<RestoreReport>,
}

/// Result of rotating the instance identity after restoring a backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreReport {
    /// Identity before rotation.
    pub previous_instance_id: InstanceId,
    /// New identity.
    pub instance_id: InstanceId,
    /// Attempts marked `invalidated`.
    pub invalidated: Vec<LeaseAttempt>,
    /// Intents moved from pending/admitted to unresolved.
    pub unresolved: Vec<EffectIntent>,
    /// Intents enqueued while invalidating.
    pub effects: Vec<EffectIntent>,
}

/// Outcome of [`crate::BoardStore::admit_effect`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "admission", content = "effect", rename_all = "snake_case")]
pub enum Admission {
    /// The intent moved from `pending` to `admitted`; the caller now owns its dispatch.
    Admitted(EffectIntent),
    /// A prerequisite intent is still in flight; the intent stays `pending`.
    Waiting(EffectIntent),
    /// The intent can never run and was marked `failed`.
    Rejected(EffectIntent),
    /// The intent was not pending; nothing changed.
    Unchanged(EffectIntent),
}

impl Admission {
    /// The intent as it is after admission.
    #[must_use]
    pub const fn effect(&self) -> &EffectIntent {
        match self {
            Self::Admitted(effect)
            | Self::Waiting(effect)
            | Self::Rejected(effect)
            | Self::Unchanged(effect) => effect,
        }
    }
}

/// An attempt together with the name of its board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptRecord {
    /// Board name.
    pub board: String,
    /// Attempt record.
    pub attempt: LeaseAttempt,
}

/// A thread with a live lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveLease {
    /// Board name.
    pub board: String,
    /// Thread including its active lease summary.
    pub thread: Thread,
}

/// Category of an item waiting for a human.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionKind {
    /// A `question` card nobody else has replied to yet.
    Question,
    /// An external effect whose outcome could not be verified.
    UnresolvedEffect,
    /// A hook run failed or its plan was rejected.
    HookFailed,
    /// Latchrun refused an alias and nobody else has replied in the thread since.
    PolicyDenied,
    /// The last finished run of a live schedule's pinned script failed.
    ScheduleFailed,
    /// A hook or schedule proposed by a non-operator waits for an operator to enable it.
    ApprovalPending,
}

impl AttentionKind {
    /// Stable string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Question => "question",
            Self::UnresolvedEffect => "unresolved_effect",
            Self::HookFailed => "hook_failed",
            Self::PolicyDenied => "policy_denied",
            Self::ScheduleFailed => "schedule_failed",
            Self::ApprovalPending => "approval_pending",
        }
    }
}

/// An item waiting for human attention.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttentionItem {
    /// Board name, or `None` for a workspace-wide item (a fleet schedule or a workspace hook).
    pub board: Option<String>,
    /// Thread number, when the item belongs to a thread.
    pub thread: Option<ThreadNumber>,
    /// Category.
    pub kind: AttentionKind,
    /// Human-readable summary.
    pub summary: String,
    /// Creation timestamp (UTC epoch milliseconds).
    pub created_at_ms: i64,
    /// Who asked the question, proposed the automation, or was refused.
    pub actor: Option<String>,
    /// Answers the asker offered (`choices` of a `question` card), if any.
    pub choices: Option<Vec<String>>,
    /// Name of the hook or schedule the item concerns.
    pub target_name: Option<String>,
    /// `hook` or `schedule`, when the item concerns one.
    pub target_kind: Option<String>,
}

impl AttentionItem {
    /// An item with no actor, choices, or automation target.
    #[must_use]
    pub const fn new(
        board: Option<String>,
        thread: Option<ThreadNumber>,
        kind: AttentionKind,
        summary: String,
        created_at_ms: i64,
    ) -> Self {
        Self {
            board,
            thread,
            kind,
            summary,
            created_at_ms,
            actor: None,
            choices: None,
            target_name: None,
            target_kind: None,
        }
    }
}

/// Active leases, attention items, and the event cursor from one read snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusSnapshot {
    /// Event cursor of the snapshot.
    pub cursor: EventSeq,
    /// Threads with live leases.
    pub active: Vec<ActiveLease>,
    /// Items waiting for a human.
    pub attention: Vec<AttentionItem>,
}

/// Event log query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventQuery {
    /// Optional board name filter.
    pub board: Option<String>,
    /// Optional channel name filter.
    pub channel: Option<String>,
    /// Event kinds to match (empty matches all).
    pub kinds: Vec<String>,
    /// Event kinds to leave out (empty leaves out none).
    pub exclude_kinds: Vec<String>,
    /// Return events strictly after this cursor.
    pub since: Option<EventSeq>,
    /// Maximum number of events (clamped to `1..=1000`).
    pub limit: usize,
}

impl Default for EventQuery {
    fn default() -> Self {
        Self {
            board: None,
            channel: None,
            kinds: Vec::new(),
            exclude_kinds: Vec::new(),
            since: None,
            limit: 100,
        }
    }
}

/// Publish a checked Lua package revision.
///
/// The caller (the daemon) runs the formatting, lint, and dependency checks from
/// `slateyard-lua` first; the store re-verifies the digest and every locked dependency
/// before allocating the next revision number.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishScript {
    /// Project for a project-local package, or `None` for a workspace-shared package.
    pub board: Option<String>,
    /// Package name without any `local:` prefix.
    pub name: String,
    /// Runnable entry point or importable library.
    pub kind: ScriptKind,
    /// Exact Lua source.
    pub source: String,
    /// SHA-256 hex digest of `source`.
    pub digest: String,
    /// Digest-locked transitive dependencies, sorted by name.
    pub dependencies: Vec<LockedDependency>,
}

/// Outcome of seeding one built-in package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeededScript {
    /// The package's latest revision after seeding.
    pub revision: ScriptRevision,
    /// Whether seeding published a new revision (`false` when the latest already matched).
    pub published: bool,
}

/// A package and one of its revisions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptDetail {
    /// Package metadata.
    pub package: ScriptPackage,
    /// Requested revision.
    pub revision: ScriptRevision,
}

/// A runnable revision with the exact library revisions it was locked against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptBundle {
    /// Package metadata.
    pub package: ScriptPackage,
    /// Entry revision.
    pub revision: ScriptRevision,
    /// Locked library revisions, in the order of `revision.dependencies`.
    pub libraries: Vec<ScriptRevision>,
}

/// Approve a hook pinned to an exact runnable revision.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddHook {
    /// Project name, or `None` for a workspace hook that listens on every project.
    pub board: Option<String>,
    /// Unique live hook name per project (or among workspace hooks).
    pub name: String,
    /// Runnable package address (a workspace name or `local:<name>`).
    pub script_name: String,
    /// Revision to pin, or `None` for the latest.
    pub script_revision: Option<u32>,
    /// Event kind that triggers the hook.
    pub event_kind: String,
    /// Optional channel the triggering event must belong to.
    pub channel_filter: Option<String>,
    /// Projects a workspace hook is limited to (empty means every project).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub board_filter: Vec<String>,
    /// Only `card.posted` events with this `card_type`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_type_filter: Option<String>,
    /// Only events whose payload `label` equals this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_filter: Option<String>,
    /// Add the hook as `pending` and disabled until an operator enables it (the daemon sets
    /// this for every caller that is not an operator).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending_approval: bool,
}

/// Hooks on a board and their most recent runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookList {
    /// Active hooks ordered by name.
    pub hooks: Vec<Hook>,
    /// Most recent runs, newest first.
    pub recent_runs: Vec<HookRun>,
}

/// Which hooks caused an event, through how many hook runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CausalAncestry {
    /// Number of hook runs in the causal chain (`0` for events caused directly by a caller).
    pub depth: u32,
    /// Hooks along the causal chain, oldest first.
    pub hooks: Vec<HookId>,
}

/// An event together with its causal ancestry, as seen by the hook dispatcher.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookEvent {
    /// The event.
    pub event: BoardEvent,
    /// Hooks that led to it.
    pub ancestry: CausalAncestry,
}

/// The hook run a plan belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookTrigger {
    /// Hook being run.
    pub hook_id: HookId,
    /// Triggering event.
    pub event_seq: EventSeq,
    /// Ancestry of the triggering event; the plan's events extend it with this hook.
    pub ancestry: CausalAncestry,
}

/// Commit a script plan atomically.
///
/// The serialized fields identify the caller's request and form the idempotency fingerprint,
/// so a retry with the same request ID returns the first outcome even though a re-run of the
/// script may produce a different plan. The skipped fields carry the plan itself.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyScriptPlan {
    /// Board name.
    pub board: String,
    /// Package name.
    pub script_name: String,
    /// Revision the caller asked for (`None` meant the latest).
    pub requested_revision: Option<u32>,
    /// Arguments the script ran with.
    pub args: serde_json::Value,
    /// Caller lease proof, used only for mutations on the proof's thread.
    pub proof: Option<LeaseProof>,
    /// Revision that actually ran.
    #[serde(skip)]
    pub script_revision: u32,
    /// Exact revision row that ran, checked against a hook's or schedule's pin.
    #[serde(skip)]
    pub script_revision_id: Option<ScriptRevisionId>,
    /// Digest of the revision that ran.
    #[serde(skip)]
    pub script_digest: String,
    /// JSON value the script returned.
    #[serde(skip)]
    pub result: serde_json::Value,
    /// Proposed mutations, committed in order.
    #[serde(skip)]
    pub mutations: Vec<ProposedMutation>,
    /// Schema revision each card type was validated against before the write lock; a
    /// mismatch inside the transaction rejects the plan so the caller can retry.
    #[serde(skip)]
    pub pinned_schemas: BTreeMap<String, SchemaId>,
    /// Set when a hook runs the plan: it then acts as a non-holder identity that can never
    /// renew or release a lease.
    #[serde(skip)]
    pub hook: Option<HookTrigger>,
    /// Set when a schedule tick runs the plan: like a hook, it acts as a non-holder identity,
    /// and the schedule run is marked `succeeded` in the plan's transaction.
    #[serde(skip)]
    pub schedule: Option<ScheduleTrigger>,
    /// Event cursor of the read-only snapshot the script evaluated against. When the plan
    /// proposes mutations, the commit fails with a conflict if any newer event on the board
    /// committed after it, so two concurrent runs cannot both act on the same stale view.
    #[serde(skip)]
    pub expected_board_seq: Option<EventSeq>,
}

impl ApplyScriptPlan {
    /// Whether the plan runs as a non-holder identity (a hook or a schedule).
    #[must_use]
    pub const fn is_hook(&self) -> bool {
        self.hook.is_some() || self.schedule.is_some()
    }
}

/// Outcome of a committed plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanApplied {
    /// Package name.
    pub script_name: String,
    /// Revision that ran.
    pub script_revision: u32,
    /// The committed plan.
    pub plan: ScriptPlan,
    /// Cards created by the plan, in order.
    pub cards: Vec<Card>,
    /// Attempts closed by `ReleaseLease` mutations.
    pub released: Vec<LeaseAttempt>,
    /// Effect intents enqueued by those releases (runner stops) for the caller to dispatch.
    pub effects: Vec<EffectIntent>,
    /// Causal ID stamped on every event the plan emitted.
    pub causal_id: String,
    /// The recorded hook run, when the plan ran as a hook.
    pub hook_run: Option<HookRun>,
    /// The finished schedule run, when a schedule tick ran the plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_run: Option<ScheduleRun>,
}

/// Approve a Latchrun alias: one exact command in one Latchrun session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddLatchrunAlias {
    /// Board name.
    pub board: String,
    /// Unique alias name on the board.
    pub name: String,
    /// Latchrun session name or ID.
    pub session: String,
    /// Exact argv; the first element is the absolute executable.
    pub argv: Vec<String>,
    /// Absolute directory that must contain a submitting worktree.
    pub worktree_root_prefix: Option<String>,
}

/// Admit one Latchrun command for the holder of a live lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmitLatchrunExec {
    /// Board name.
    pub board: String,
    /// Thread the lease guards.
    pub thread: ThreadNumber,
    /// Alias to run.
    pub alias: String,
    /// The caller's live lease proof for `thread`.
    pub proof: LeaseProof,
}

/// An admitted Latchrun command, persisted before anything is submitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatchrunAdmission {
    /// The alias, with the exact argv to submit.
    pub alias: LatchrunAliasRecord,
    /// The `admitted` `latchrun_exec` intent.
    pub effect: EffectIntent,
    /// Fresh operation ID Latchrun uses to deduplicate the submission.
    pub operation_id: String,
}

/// How a submitted Latchrun command ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum LatchrunCompletion {
    /// It ran to completion: the intent succeeds.
    Completed {
        /// Process exit code.
        exit_code: i32,
    },
    /// Latchrun refused it: the intent fails and a `policy_denied` card is posted.
    PolicyDenied {
        /// Explanation without argv or output.
        reason: String,
    },
    /// It may or may not have run: the intent becomes `unresolved` and is never replayed.
    Unknown {
        /// Explanation without argv or output.
        reason: String,
    },
    /// Nothing ran (inactive session or unavailable service): the intent fails.
    Failed {
        /// Explanation without argv or output.
        reason: String,
    },
}

/// Record the outcome of an admitted Latchrun command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompleteLatchrunExec {
    /// The admitted `latchrun_exec` intent.
    pub effect_id: EffectId,
    /// How the command ended.
    pub completion: LatchrunCompletion,
}

/// The finished intent and, for a refusal, the `policy_denied` card posted with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatchrunCompleted {
    /// The updated intent.
    pub effect: EffectIntent,
    /// The secret-free card posted when Latchrun refused the command.
    pub policy_denied_card: Option<Card>,
}

/// The schedule run a plan belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleTrigger {
    /// Schedule that fired.
    pub schedule_id: ScheduleId,
    /// Run recorded for the tick.
    pub run_id: ScheduleRunId,
}

/// Approve a schedule that emits `schedule.tick` events and may run a pinned script.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddSchedule {
    /// Board name, or `None` for a workspace schedule.
    pub board: Option<String>,
    /// Unique live name per board (or among fleet-wide schedules).
    pub name: String,
    /// Fire every this many seconds (`1..=31_622_400`). Exclusive with `cron`.
    pub every_secs: Option<u64>,
    /// Fire on this 5-field cron expression. Exclusive with `every_secs`.
    pub cron: Option<String>,
    /// Cron time zone: `UTC` (the default), `local`, or an IANA name.
    pub timezone: Option<String>,
    /// Runnable package address to run on every tick.
    pub script_name: Option<String>,
    /// Revision to pin, or `None` for the latest.
    pub script_revision: Option<u32>,
    /// How the script runs; defaults to [`ScheduleMode::ProjectFanout`] with a script and
    /// [`ScheduleMode::Event`] without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<ScheduleMode>,
    /// Add the schedule as `pending` and paused until an operator resumes it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending_approval: bool,
}

/// Schedules and their most recent runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleList {
    /// Live schedules ordered by board, then name.
    pub schedules: Vec<Schedule>,
    /// Most recent runs, newest first.
    pub recent_runs: Vec<ScheduleRun>,
}

/// A fired schedule tick whose pinned script (if any) still has to run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DueScheduleTick {
    /// The schedule, as it is after the tick.
    pub schedule: Schedule,
    /// The recorded run (`emitted`).
    pub run: ScheduleRun,
    /// The `schedule.tick` event.
    pub event: BoardEvent,
}

/// Threads across every board plus the event cursor from the same read snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetThreadList {
    /// Threads, most recently updated first.
    pub threads: Vec<FleetThread>,
    /// Number of threads matching the filters before the limit.
    pub total: u64,
    /// Event cursor of the snapshot.
    pub cursor: EventSeq,
}

/// An event together with the name of its board (`None` for a fleet-wide event).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetEvent {
    /// Board name, or `None` for a fleet-wide event.
    pub board: Option<String>,
    /// The event.
    pub event: BoardEvent,
}

/// Events across the fleet plus the event cursor from the same read snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetEventList {
    /// Matching events (newest first without `since`, oldest first with it).
    pub events: Vec<FleetEvent>,
    /// Event cursor of the snapshot.
    pub cursor: EventSeq,
}
