//! Inputs and outputs of [`crate::BoardStore`] operations.
//!
//! Inputs are serializable so idempotency receipts can fingerprint them. Outputs are
//! serializable so an identical retry can return the saved response unchanged.

use serde::{Deserialize, Serialize};
use slateyard_model::{
    AttemptId, Board, Card, Channel, EffectIntent, Epoch, EventSeq, InstanceId, LeaseAttempt,
    LeaseProof, RequestId, RunnerKind, SchemaId, Thread, ThreadNumber, ThreadState,
};

use crate::error::{CoreError, CoreResult};

/// Actor label used for events written by the store itself (sweeps, recovery, restore).
pub const SYSTEM_ACTOR: &str = "slateyard";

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
}

impl AttentionKind {
    /// Stable string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Question => "question",
            Self::UnresolvedEffect => "unresolved_effect",
        }
    }
}

/// An item waiting for human attention.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttentionItem {
    /// Board name.
    pub board: String,
    /// Thread number.
    pub thread: ThreadNumber,
    /// Category.
    pub kind: AttentionKind,
    /// Human-readable summary.
    pub summary: String,
    /// Creation timestamp (UTC epoch milliseconds).
    pub created_at_ms: i64,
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
            since: None,
            limit: 100,
        }
    }
}
