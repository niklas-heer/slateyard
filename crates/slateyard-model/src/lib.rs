//! Shared domain types, typed identifiers, lease proofs, events, and clock/ID traits for Slateyard.

use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Default lease duration in seconds (20 minutes).
pub const DEFAULT_LEASE_TTL_SECS: u64 = 1_200;

/// Minimum allowed lease duration in seconds (2 minutes).
pub const MIN_LEASE_TTL_SECS: u64 = 120;

/// Maximum allowed lease duration in seconds (4 hours).
pub const MAX_LEASE_TTL_SECS: u64 = 14_400;

/// Built-in card types shipped in Release 0.1.
pub const BUILTIN_CARD_TYPES: &[&str] = &[
    "note",
    "status",
    "result",
    "question",
    "handoff",
    "policy_denied",
];

/// Maximum length of a thread external key in bytes.
pub const MAX_EXTERNAL_KEY_BYTES: usize = 256;

/// Check a caller-chosen thread external key (for example, `maintenance/2026-w49`).
///
/// A valid key is non-empty, has no leading or trailing whitespace, is at most
/// [`MAX_EXTERNAL_KEY_BYTES`] bytes long, and contains no control characters.
///
/// # Errors
/// Returns [`ModelError::InvalidExternalKey`] describing the first rule the key breaks.
pub fn validate_external_key(key: &str) -> Result<(), ModelError> {
    let reason = if key.is_empty() {
        "must not be empty"
    } else if key.trim() != key {
        "must not start or end with whitespace"
    } else if key.len() > MAX_EXTERNAL_KEY_BYTES {
        "must be at most 256 bytes"
    } else if key.chars().any(char::is_control) {
        "must not contain control characters"
    } else {
        return Ok(());
    };
    Err(ModelError::InvalidExternalKey(reason))
}

/// Progress card types that implicitly renew the active lease when posted with a live proof.
pub const PROGRESS_CARD_TYPES: &[&str] = &["status", "result", "handoff"];

macro_rules! string_id {
    ($name:ident, $doc:literal) => {
        #[doc = $doc]
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            /// Create a new identifier after checking that it is non-empty.
            ///
            /// # Errors
            /// Returns [`ModelError::EmptyIdentifier`] if `value` is blank.
            pub fn new(value: impl Into<String>) -> Result<Self, ModelError> {
                let raw = value.into();
                if raw.trim().is_empty() {
                    return Err(ModelError::EmptyIdentifier(stringify!($name)));
                }
                Ok(Self(raw))
            }

            /// Return the identifier as a string slice.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

string_id!(InstanceId, "Unique daemon database instance identifier.");
string_id!(BoardId, "Unique board identifier (ULID).");
string_id!(ChannelId, "Unique channel identifier (ULID).");
string_id!(ThreadId, "Globally unique thread identifier (ULID).");
string_id!(CardId, "Globally unique card identifier (ULID).");
string_id!(
    AttemptId,
    "Restore-safe ULID identifying a single lease attempt."
);
string_id!(
    SchemaId,
    "Immutable identifier of a registered JSON Schema revision."
);
string_id!(
    EffectId,
    "Unique identifier for a durable external effect intent."
);
string_id!(
    RequestId,
    "Client-supplied idempotency key for deduplicating retries."
);
string_id!(ScriptId, "Unique identifier of a named Lua script package.");
string_id!(
    ScriptRevisionId,
    "Unique identifier of one immutable script package revision."
);
string_id!(HookId, "Unique identifier of an operator-approved hook.");
string_id!(HookRunId, "Unique identifier of a single hook execution.");
string_id!(
    ScheduleId,
    "Unique identifier of an operator-approved schedule."
);
string_id!(
    ScheduleRunId,
    "Unique identifier of one fired schedule tick."
);
string_id!(
    LatchrunAliasId,
    "Unique identifier of an operator-approved Latchrun command alias."
);

/// Short positive board-local thread number (for example, `42`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ThreadNumber(u64);

impl ThreadNumber {
    /// Construct a board-local thread number.
    ///
    /// # Errors
    /// Returns [`ModelError::InvalidThreadNumber`] if `value == 0`.
    pub const fn new(value: u64) -> Result<Self, ModelError> {
        if value == 0 {
            return Err(ModelError::InvalidThreadNumber);
        }
        Ok(Self(value))
    }

    /// Return the underlying integer value.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for ThreadNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Monotonically increasing fencing epoch per thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Epoch(u64);

impl Epoch {
    /// Create a new epoch number.
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Return the raw epoch integer.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }

    /// Return the next epoch using checked arithmetic.
    ///
    /// # Errors
    /// Returns [`ModelError::EpochOverflow`] if the epoch cannot be incremented.
    pub const fn checked_next(self) -> Result<Self, ModelError> {
        match self.0.checked_add(1) {
            Some(next) => Ok(Self(next)),
            None => Err(ModelError::EpochOverflow),
        }
    }
}

impl fmt::Display for Epoch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Strictly increasing sequence number in the append-only event log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EventSeq(u64);

impl EventSeq {
    /// Create an event sequence wrapper.
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Return the raw sequence number.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for EventSeq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Errors produced by `slateyard-model` constructors and validators.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ModelError {
    /// A required identifier was empty or whitespace-only.
    #[error("identifier {0} must not be empty")]
    EmptyIdentifier(&'static str),
    /// Thread numbers start at 1.
    #[error("thread number must be greater than zero")]
    InvalidThreadNumber,
    /// Epoch counter reached `u64::MAX`.
    #[error("lease epoch overflow")]
    EpochOverflow,
    /// A thread external key broke a validation rule.
    #[error("thread external key {0}")]
    InvalidExternalKey(&'static str),
}

/// Stable machine-readable error codes shared across core, daemon, client, and CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// Requested board, channel, thread, schema, or attempt does not exist.
    NotFound,
    /// Caller passed invalid arguments or an invalid name.
    InvalidInput,
    /// Card body failed JSON Schema validation.
    SchemaValidation,
    /// Thread is already held by an active lease.
    LeaseHeld,
    /// Supplied lease proof refers to an expired attempt.
    LeaseExpired,
    /// Supplied lease proof does not match the current attempt, instance, or actor.
    LeaseStale,
    /// Idempotency request ID was reused with different parameters.
    RequestConflict,
    /// Entity with the same unique key already exists.
    AlreadyExists,
    /// Waiting operation timed out before a matching event arrived.
    Timeout,
    /// External dependency (daemon, git, tmux) is unavailable.
    Unavailable,
    /// Underlying I/O or storage error.
    Io,
    /// Unexpected internal failure.
    Internal,
    /// Lua package failed formatting, lint, or dependency checks.
    LintFailed,
    /// Lua script failed at runtime or exceeded a sandbox limit.
    ScriptError,
    /// The caller is not allowed to perform this operation (for example, an agent trying to
    /// approve its own pending hook or schedule).
    PermissionDenied,
}

impl ErrorCode {
    /// Map error codes onto Slateyard's documented CLI exit codes.
    #[must_use]
    pub const fn exit_code(self) -> u8 {
        match self {
            Self::InvalidInput
            | Self::SchemaValidation
            | Self::LintFailed
            | Self::PermissionDenied => 2,
            Self::LeaseHeld
            | Self::LeaseExpired
            | Self::LeaseStale
            | Self::RequestConflict
            | Self::AlreadyExists => 3,
            Self::Timeout => 4,
            Self::NotFound | Self::Unavailable | Self::Io | Self::Internal | Self::ScriptError => 1,
        }
    }
}

/// Lifecycle state of a thread. "Claimed" is derived from an active [`LeaseAttempt`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadState {
    /// Thread is open and eligible to be claimed.
    Open,
    /// Thread is complete.
    Done,
    /// Thread was cancelled.
    Cancelled,
}

impl ThreadState {
    /// Stable database string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Done => "done",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Terminal or active state of a single [`LeaseAttempt`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptDisposition {
    /// Lease is currently active (subject to clock identity and deadline check).
    Active,
    /// Holder explicitly released the thread without completing it.
    Released,
    /// Holder completed the thread (`release --done`).
    Completed,
    /// Lease passed its deadline and was closed by sweep or takeover.
    Expired,
    /// Lease was invalidated across a reboot or backup restore.
    Invalidated,
}

impl AttemptDisposition {
    /// Stable database string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Released => "released",
            Self::Completed => "completed",
            Self::Expired => "expired",
            Self::Invalidated => "invalidated",
        }
    }
}

/// Terminal session runner backend kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunnerKind {
    /// Self-managed agent working in the worktree without Slateyard spawning a terminal.
    #[default]
    None,
    /// Dedicated tmux server (`-L slateyard`) managed by Slateyard.
    Tmux,
    /// A T3 Code thread started and steered through the `t3` CLI.
    T3,
}

impl RunnerKind {
    /// Stable string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Tmux => "tmux",
            Self::T3 => "t3",
        }
    }
}

/// Observed state of a managed runner session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SessionState {
    /// Process / pane is alive.
    Alive,
    /// Process / pane exited with an optional exit status.
    Exited {
        /// Exit code if known.
        code: Option<i32>,
    },
    /// Session or pane no longer exists in the backend.
    Missing,
    /// Backend could not be reached or returned an ambiguous answer.
    Unknown {
        /// Human-readable explanation.
        reason: String,
    },
}

/// Handle identifying a managed runner session for one attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHandle {
    /// Runner kind that owns this session.
    pub kind: RunnerKind,
    /// Unique attempt identifier bound to this session.
    pub attempt_id: AttemptId,
    /// Backend-specific session identifier (for tmux, the session name or ID).
    pub session_id: String,
    /// Optional pane identifier (for tmux, `%N`).
    pub pane_id: Option<String>,
    /// Optional clickable link to the session (for T3 Code, the thread's app URL).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

/// Runner-specific launch options. Only the T3 Code runner uses them today.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RunnerOptions {
    /// Provider instance id (for T3 Code, for example `claudeAgent` or `codex`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Model slug (for example `claude-opus-5-5`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Model options as `id=value` pairs (for example `effort=high`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
}

impl RunnerOptions {
    /// Whether no option is set.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.provider.is_none() && self.model.is_none() && self.options.is_empty()
    }
}

/// Command invocation to attach a user's terminal to a managed runner session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachSpec {
    /// Executable program to run (for example, `tmux`).
    pub program: String,
    /// Literal argument vector.
    pub args: Vec<String>,
}

/// Worktree metadata bound to a lease attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeBinding {
    /// Absolute path to the Slateyard-managed worktree directory.
    pub path: String,
    /// Dedicated branch created for this attempt.
    pub branch: String,
    /// Commit SHA the worktree was created from.
    pub base_commit: String,
    /// Absolute path to the linked Git common directory.
    pub git_common_dir: String,
}

/// Proof issued on `claim` and required on lease-guarded mutations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseProof {
    /// Daemon database instance ID (rotated on backup restore).
    pub instance_id: InstanceId,
    /// Board ID.
    pub board_id: BoardId,
    /// Globally unique thread ID.
    pub thread_id: ThreadId,
    /// Board-local thread number.
    pub thread_number: ThreadNumber,
    /// Unique ULID of this attempt.
    pub attempt_id: AttemptId,
    /// Monotonic fencing epoch on this thread.
    pub epoch: Epoch,
    /// Actor holding the lease.
    pub actor: String,
    /// Random unguessable secret bound to this attempt in `SQLite`.
    pub token: String,
}

/// Top-level coordination board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Board {
    /// Board ULID.
    pub id: BoardId,
    /// Human-readable board name (usually the repository directory name).
    pub name: String,
    /// Optional repository root path.
    pub repo_root: Option<String>,
    /// Optional canonical Git common directory path.
    pub git_common_dir: Option<String>,
    /// Creation timestamp (UTC epoch milliseconds).
    pub created_at_ms: i64,
}

/// Named channel inside a board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Channel {
    /// Channel ULID.
    pub id: ChannelId,
    /// Parent board ULID.
    pub board_id: BoardId,
    /// Channel name (for example, `general`, `backend`).
    pub name: String,
    /// Optional default schema ID for posts in this channel.
    pub default_schema_id: Option<SchemaId>,
    /// Creation timestamp (UTC epoch milliseconds).
    pub created_at_ms: i64,
}

/// Registered immutable JSON Schema revision for a card type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardSchema {
    /// Immutable schema revision ID.
    pub id: SchemaId,
    /// Board ID (`None` for global built-in schemas).
    pub board_id: Option<BoardId>,
    /// Card type name (for example, `result`, `bench`).
    pub card_type: String,
    /// Monotonic revision number per `(board, card_type)`.
    pub revision: u32,
    /// JSON Schema Draft 2020-12 document.
    pub schema: serde_json::Value,
    /// Creation timestamp (UTC epoch milliseconds).
    pub created_at_ms: i64,
}

/// Active lease summary exposed to CLI, UI, and status queries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseSummary {
    /// Unique attempt ULID.
    pub attempt_id: AttemptId,
    /// Actor currently holding the lease.
    pub actor: String,
    /// Monotonic fencing epoch.
    pub epoch: Epoch,
    /// Remaining time in milliseconds computed from the daemon's monotonic clock.
    pub remaining_ms: u64,
    /// Approximate civil UTC expiry timestamp in milliseconds for display.
    pub expires_at_ms: i64,
    /// Bound worktree if provisioned.
    pub worktree: Option<WorktreeBinding>,
    /// Bound runner session if active.
    pub session: Option<SessionHandle>,
}

/// Full record of a lease attempt stored in `SQLite`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseAttempt {
    /// Unique attempt ULID.
    pub attempt_id: AttemptId,
    /// Parent board ULID.
    pub board_id: BoardId,
    /// Parent thread ULID.
    pub thread_id: ThreadId,
    /// Board-local thread number.
    pub thread_number: ThreadNumber,
    /// Actor that claimed this attempt.
    pub actor: String,
    /// Monotonic epoch number.
    pub epoch: Epoch,
    /// Boot/monotonic clock identity that `deadline_ns` belongs to.
    pub clock_id: String,
    /// Monotonic deadline in nanoseconds.
    pub deadline_ns: u64,
    /// Approximate civil UTC expiry timestamp in milliseconds for display.
    pub expires_at_ms: i64,
    /// Current disposition.
    pub disposition: AttemptDisposition,
    /// Bound worktree if provisioned.
    pub worktree: Option<WorktreeBinding>,
    /// Bound runner session if provisioned.
    pub session: Option<SessionHandle>,
    /// Creation timestamp (UTC epoch milliseconds).
    pub created_at_ms: i64,
    /// Timestamp when the grant was revoked, if closed.
    pub grant_revoked_at_ms: Option<i64>,
}

/// Thread metadata and current lease state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Thread {
    /// Globally unique thread ULID.
    pub id: ThreadId,
    /// Parent board ULID.
    pub board_id: BoardId,
    /// Parent channel ULID.
    pub channel_id: ChannelId,
    /// Parent channel name.
    pub channel_name: String,
    /// Board-local short thread number.
    pub number: ThreadNumber,
    /// Short task title.
    pub title: String,
    /// Caller-chosen key, unique among the board's open threads, that makes creation
    /// idempotent across runs (for example, one thread per weekly maintenance cycle).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_key: Option<String>,
    /// Lifecycle state (`open`, `done`, or `cancelled`).
    pub state: ThreadState,
    /// Latest fencing epoch allocated for this thread.
    pub last_epoch: Epoch,
    /// Active lease summary, if currently claimed and unexpired.
    pub active_lease: Option<LeaseSummary>,
    /// Attached labels.
    pub labels: Vec<String>,
    /// Creation timestamp (UTC epoch milliseconds).
    pub created_at_ms: i64,
    /// Last update timestamp (UTC epoch milliseconds).
    pub updated_at_ms: i64,
}

/// Typed card posted to a thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Card {
    /// Card ULID.
    pub id: CardId,
    /// Parent board ULID.
    pub board_id: BoardId,
    /// Parent thread ULID.
    pub thread_id: ThreadId,
    /// Board-local thread number.
    pub thread_number: ThreadNumber,
    /// Card type (for example, `note`, `result`, `question`, `handoff`).
    pub card_type: String,
    /// Pinned schema revision ID validated when this card was posted.
    pub schema_id: SchemaId,
    /// Actor who posted the card.
    pub actor: String,
    /// Optional attempt ID if posted under a lease proof.
    pub attempt_id: Option<AttemptId>,
    /// Schema-validated JSON body.
    pub data: serde_json::Value,
    /// Creation timestamp (UTC epoch milliseconds).
    pub created_at_ms: i64,
}

/// Durable external effect intent kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectKind {
    /// Provision a Git worktree for an attempt.
    WorktreeProvision,
    /// Start a managed runner session.
    RunnerStart,
    /// Request stop of a managed runner session.
    RunnerStop,
    /// Clean up a verified, clean, preserved worktree.
    WorktreeCleanup,
    /// Run one approved command through a Latchrun credential session.
    LatchrunExec,
}

impl EffectKind {
    /// Stable string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WorktreeProvision => "worktree_provision",
            Self::RunnerStart => "runner_start",
            Self::RunnerStop => "runner_stop",
            Self::WorktreeCleanup => "worktree_cleanup",
            Self::LatchrunExec => "latchrun_exec",
        }
    }
}

/// Durable status of an external effect intent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectStatus {
    /// Persisted before external I/O.
    Pending,
    /// Admitted for dispatch.
    Admitted,
    /// Completed and reconciled.
    Succeeded,
    /// Failed with a known error.
    Failed,
    /// Outcome could not be verified after a crash or lost reply.
    Unresolved,
}

impl EffectStatus {
    /// Stable string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Admitted => "admitted",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Unresolved => "unresolved",
        }
    }
}

/// Durable external effect intent persisted before touching Git or tmux.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectIntent {
    /// Unique intent ULID.
    pub id: EffectId,
    /// Parent board ULID.
    pub board_id: BoardId,
    /// Parent thread ULID.
    pub thread_id: ThreadId,
    /// Associated lease attempt ULID.
    pub attempt_id: AttemptId,
    /// Kind of external action.
    pub kind: EffectKind,
    /// Current intent status.
    pub status: EffectStatus,
    /// Structured parameters and reconciliation metadata.
    pub payload: serde_json::Value,
    /// Creation timestamp (UTC epoch milliseconds).
    pub created_at_ms: i64,
    /// Last update timestamp (UTC epoch milliseconds).
    pub updated_at_ms: i64,
}

/// Entry in the append-only board event log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardEvent {
    /// Monotonically increasing log sequence number.
    pub seq: EventSeq,
    /// Schema version of this event envelope.
    pub event_version: u32,
    /// Dot-separated event kind (for example, `thread.opened`, `lease.claimed`, `lease.expired`).
    pub kind: String,
    /// Board ULID, or `None` for a fleet-wide event that belongs to no board (for example,
    /// the `schedule.tick` of a schedule added with `--all`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_id: Option<BoardId>,
    /// Optional channel name for filtering.
    pub channel_name: Option<String>,
    /// Optional thread number for filtering.
    pub thread_number: Option<ThreadNumber>,
    /// Actor that caused the event.
    pub actor: String,
    /// Primary entity identifier (thread ID, card ID, attempt ID, etc.).
    pub entity_id: String,
    /// Optional causal ID linking triggered jobs and follow-on events.
    pub causal_id: Option<String>,
    /// Structured event payload.
    pub payload: serde_json::Value,
    /// Event timestamp (UTC epoch milliseconds).
    pub created_at_ms: i64,
}

/// Repository-local `.slateyard.toml` configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoConfig {
    /// Board name associated with this repository.
    pub board: String,
    /// Optional default channel name.
    pub default_channel: Option<String>,
    /// Optional worktree configuration.
    #[serde(default)]
    pub worktree: WorktreeConfig,
}

/// Worktree bootstrap settings inside `.slateyard.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeConfig {
    /// Optional setup command executed via argv or script when bootstrapping a fresh worktree.
    pub setup: Option<Vec<String>>,
}

/// Role of a published Lua script package.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptKind {
    /// Entry point returning `function(args)` or `function(event)`.
    Runnable,
    /// Module imported by other packages through `require("name")`.
    Library,
}

impl ScriptKind {
    /// Stable database string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Runnable => "runnable",
            Self::Library => "library",
        }
    }
}

/// Structured formatting, lint, or dependency finding for a Lua package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptDiagnostic {
    /// 1-based line number.
    pub line: u32,
    /// 1-based column, counted in Unicode scalar values.
    pub col: u32,
    /// Rule that produced the finding (for example, `unused_variable`, `stylua`).
    pub rule: String,
    /// Severity (`error` or `warning`).
    pub severity: String,
    /// Human-readable explanation.
    pub message: String,
}

/// Prefix that addresses a project-local package (for example, `local:helper`).
///
/// A bare name always means a workspace-shared package, so a project-local package can
/// never silently shadow shared code.
pub const LOCAL_SCRIPT_PREFIX: &str = "local:";

/// Prefix of the built-in starter packages the daemon seeds. Nobody else may publish into it.
pub const STD_SCRIPT_PREFIX: &str = "std.";

/// Named Lua package; its source lives in immutable revisions.
///
/// A package is either workspace-shared (`board_id: None`, addressed by its bare name) or
/// local to one project (`board_id: Some(..)`, addressed as `local:<name>` from that project).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptPackage {
    /// Package identifier.
    pub id: ScriptId,
    /// Owning project, or `None` for a workspace-shared package.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_id: Option<BoardId>,
    /// Owning project name, or `None` for a workspace-shared package.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board: Option<String>,
    /// Package name without any `local:` prefix (for example, `review.handoff`).
    pub name: String,
    /// Runnable entry point or importable library.
    pub kind: ScriptKind,
    /// Highest published revision number.
    pub latest_revision: u32,
    /// Creation timestamp (UTC epoch milliseconds).
    pub created_at_ms: i64,
}

impl ScriptPackage {
    /// The name other scripts and commands use to address this package: the bare name for
    /// a workspace package, or `local:<name>` for a project-local one.
    #[must_use]
    pub fn address(&self) -> String {
        if self.board_id.is_some() {
            format!("{LOCAL_SCRIPT_PREFIX}{}", self.name)
        } else {
            self.name.clone()
        }
    }
}

/// Exact package revision a dependent package was locked against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockedDependency {
    /// Dependency address as written in `require(...)`: a bare workspace name or
    /// `local:<name>`.
    pub name: String,
    /// Locked revision number.
    pub revision: u32,
    /// SHA-256 hex digest of the locked revision source.
    pub digest: String,
    /// Exact locked revision. Locks written before workspace packages existed have none and
    /// are resolved by name inside the owning project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_id: Option<ScriptRevisionId>,
}

/// Immutable published revision of a Lua package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptRevision {
    /// Revision identifier.
    pub id: ScriptRevisionId,
    /// Parent package.
    pub script_id: ScriptId,
    /// Package name.
    pub name: String,
    /// Monotonic revision number per package, starting at 1.
    pub revision: u32,
    /// Runnable entry point or importable library.
    pub kind: ScriptKind,
    /// SHA-256 hex digest of the exact submitted source bytes.
    pub digest: String,
    /// Lua 5.4 source exactly as submitted.
    pub source: String,
    /// Digest-locked transitive dependency graph.
    pub dependencies: Vec<LockedDependency>,
    /// Actor who published the revision.
    pub author: String,
    /// Creation timestamp (UTC epoch milliseconds).
    pub created_at_ms: i64,
}

/// Approval state of an operator-approved hook or schedule: [`APPROVAL_APPROVED`] or
/// [`APPROVAL_PENDING`].
pub const APPROVAL_APPROVED: &str = "approved";

/// A hook or schedule added by a non-operator (for example, an agent) waits in this state,
/// disabled, until an operator enables it.
pub const APPROVAL_PENDING: &str = "pending";

/// Operator-approved binding of a pinned script revision to board events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hook {
    /// Hook identifier.
    pub id: HookId,
    /// Owning project, or `None` for a workspace hook that listens on every project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_id: Option<BoardId>,
    /// Owning project name, or `None` for a workspace hook.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board: Option<String>,
    /// Unique live hook name per project (or among workspace hooks).
    pub name: String,
    /// Projects a workspace hook is limited to (empty means every project).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub board_filter: Vec<String>,
    /// Address of the pinned script (a workspace name or `local:<name>`).
    pub script_name: String,
    /// Pinned revision number.
    pub script_revision: u32,
    /// Exact pinned revision.
    pub script_revision_id: ScriptRevisionId,
    /// Digest of the pinned revision, checked before every run.
    pub script_digest: String,
    /// Event kind that triggers the hook (for example, `lease.released`).
    pub event_kind: String,
    /// Optional channel name the triggering event must match.
    pub channel_filter: Option<String>,
    /// Only `card.posted` events whose `card_type` equals this, checked before any Lua runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_type_filter: Option<String>,
    /// Only events whose payload `label` equals this, checked before any Lua runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_filter: Option<String>,
    /// Whether the hook currently runs.
    pub enabled: bool,
    /// [`APPROVAL_APPROVED`] or [`APPROVAL_PENDING`].
    pub approval_status: String,
    /// Failed runs since the last success; the hook disables itself at the circuit
    /// breaker threshold.
    #[serde(default)]
    pub consecutive_failures: u32,
    /// Why the hook was disabled automatically, if it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
    /// Operator who approved the hook (or the agent that proposed it, while pending).
    pub approved_by: String,
    /// Creation timestamp (UTC epoch milliseconds).
    pub created_at_ms: i64,
}

/// Operator-approved name for one exact command in one Latchrun session.
///
/// Agents invoke the alias by name; they never choose the argv. The argv is shown to
/// operators who list aliases but is never copied into cards, events, or effect outcomes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatchrunAliasRecord {
    /// Alias identifier.
    pub id: LatchrunAliasId,
    /// Owning board.
    pub board_id: BoardId,
    /// Unique alias name per board.
    pub name: String,
    /// Latchrun session name or ID.
    pub session: String,
    /// Exact argv; the first element is the absolute executable.
    pub argv: Vec<String>,
    /// The board's Git common directory, which a submitting worktree must belong to.
    pub repo_common_dir: Option<String>,
    /// Absolute directory that must contain a submitting worktree.
    pub worktree_root_prefix: Option<String>,
    /// Operator who approved the alias.
    pub approved_by: String,
    /// Creation timestamp (UTC epoch milliseconds).
    pub created_at_ms: i64,
}

/// Secret-free metadata about one Latchrun session, for status displays.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatchrunSessionInfo {
    /// Operator-chosen session name.
    pub name: String,
    /// Latchrun's status word: `active`, `stopped`, `expired`, or `interrupted`.
    pub state: String,
    /// Whether the operator granted unattended access.
    pub unattended: bool,
    /// `exact`, `any_args`, or `any_command`.
    pub command_scope: String,
    /// Credential cache expiry as decimal Unix seconds, if credentials are cached.
    pub cache_expires_at: Option<String>,
    /// `enabled` or `disabled`, if Latchrun reported it.
    pub sandbox_state: Option<String>,
}

/// Status-only outcome of one Latchrun command. Command output is never part of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum LatchrunExecResult {
    /// The command ran to completion.
    Completed {
        /// Process exit code.
        exit_code: i32,
    },
    /// Latchrun's allowlist refused the command; a `policy_denied` card was posted.
    PolicyDenied {
        /// Explanation without argv or output.
        reason: String,
    },
    /// The command may or may not have run. The effect is `unresolved` and needs manual
    /// reconciliation; it is never replayed.
    UnknownOutcome {
        /// Explanation without argv or output.
        reason: String,
    },
}

/// Record of one hook execution for one triggering event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookRun {
    /// Run identifier.
    pub id: HookRunId,
    /// Hook that ran.
    pub hook_id: HookId,
    /// Triggering event sequence number.
    pub event_seq: EventSeq,
    /// Project of the triggering event, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board: Option<String>,
    /// Outcome (for example, `succeeded`, `failed`, `rejected`).
    pub status: String,
    /// Error message when the run failed or its plan was rejected.
    pub error: Option<String>,
    /// Number of mutations committed from the plan.
    pub mutations_applied: u32,
    /// Creation timestamp (UTC epoch milliseconds).
    pub created_at_ms: i64,
}

/// When a schedule fires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScheduleSpec {
    /// Fire every `seconds` seconds.
    Every {
        /// Interval in seconds.
        seconds: u64,
    },
    /// Fire on a standard 5-field cron expression evaluated in `timezone`.
    Cron {
        /// Cron expression (`minute hour day-of-month month day-of-week`).
        expr: String,
        /// `UTC`, `local`, or an IANA time zone name.
        timezone: String,
    },
}

/// How a schedule with a script runs on each tick.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleMode {
    /// No script: the tick only emits `schedule.tick`.
    #[default]
    Event,
    /// Run the pinned script once per project: the schedule's own project, or every
    /// registered project for a workspace schedule.
    ProjectFanout,
    /// Run the pinned workspace script once, read-only, across every project, and keep its
    /// JSON result as the run's output.
    WorkspaceDigest,
}

impl ScheduleMode {
    /// Stable database string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Event => "event",
            Self::ProjectFanout => "project_fanout",
            Self::WorkspaceDigest => "workspace_digest",
        }
    }
}

/// Operator-approved schedule that emits `schedule.tick` events and may run a pinned script.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schedule {
    /// Schedule identifier.
    pub id: ScheduleId,
    /// Owning board, or `None` for a fleet-wide schedule.
    pub board_id: Option<BoardId>,
    /// Owning board name, or `None` for a fleet-wide schedule.
    pub board: Option<String>,
    /// Unique live name per board (or among fleet-wide schedules).
    pub name: String,
    /// When the schedule fires.
    pub spec: ScheduleSpec,
    /// How the pinned script runs on each tick.
    #[serde(default)]
    pub mode: ScheduleMode,
    /// Address of the pinned runnable script, if any.
    pub script_name: Option<String>,
    /// Pinned script revision, if any.
    pub script_revision: Option<u32>,
    /// Exact pinned revision, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script_revision_id: Option<ScriptRevisionId>,
    /// Digest of the pinned revision, checked before every run.
    pub script_digest: Option<String>,
    /// Whether the schedule currently fires.
    pub enabled: bool,
    /// [`APPROVAL_APPROVED`] or [`APPROVAL_PENDING`].
    #[serde(default = "approved")]
    pub approval_status: String,
    /// Failed ticks since the last success; the schedule disables itself at the circuit
    /// breaker threshold.
    #[serde(default)]
    pub consecutive_failures: u32,
    /// Why the schedule was disabled automatically, if it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
    /// Next due time (UTC epoch milliseconds).
    pub next_run_at_ms: i64,
    /// Slot time of the last fired tick (UTC epoch milliseconds).
    pub last_tick_at_ms: Option<i64>,
    /// Status of the last run (`emitted`, `succeeded`, or `failed`).
    pub last_run_status: Option<String>,
    /// Error of the last run when it failed.
    pub last_error: Option<String>,
    /// Operator who approved the schedule (or the agent that proposed it, while pending).
    pub approved_by: String,
    /// Creation timestamp (UTC epoch milliseconds).
    pub created_at_ms: i64,
}

fn approved() -> String {
    APPROVAL_APPROVED.to_owned()
}

/// Record of one fired schedule tick (one per project for a fan-out schedule).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleRun {
    /// Run identifier.
    pub id: ScheduleRunId,
    /// Schedule that fired.
    pub schedule_id: ScheduleId,
    /// Project this run acts on (fan-out runs), or `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_id: Option<BoardId>,
    /// Name of the project this run acts on, or `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board: Option<String>,
    /// Due slot the tick stands for (UTC epoch milliseconds).
    pub tick_slot_ms: i64,
    /// Sequence number of the `schedule.tick` event.
    pub event_seq: EventSeq,
    /// `emitted` (no script, or script still running), `succeeded`, or `failed`.
    pub status: String,
    /// Error message when the pinned script failed.
    pub error: Option<String>,
    /// Number of mutations the pinned script committed.
    pub mutations_applied: u32,
    /// JSON value the pinned script returned (for example, a workspace digest report).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<serde_json::Value>,
    /// Creation timestamp (UTC epoch milliseconds).
    pub created_at_ms: i64,
}

/// A thread together with the name of its project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetThread {
    /// Board (project) name.
    pub board: String,
    /// Thread summary (including any active lease).
    pub thread: Thread,
}

/// Days of daily activity [`WorkspaceStats`] covers when the caller names none.
pub const DEFAULT_STATS_DAYS: u32 = 14;

/// Most days of daily activity [`WorkspaceStats`] covers.
pub const MAX_STATS_DAYS: u32 = 90;

/// Most actors listed in [`WorkspaceStats::actors`].
pub const MAX_STATS_ACTORS: usize = 20;

/// Most scripts listed in [`WorkspaceStats::top_scripts`].
pub const MAX_STATS_SCRIPTS: usize = 15;

/// Workspace statistics, read from one snapshot.
///
/// Every count covers the whole history of the selected projects except
/// [`Self::daily`], which covers the last [`Self::days`] UTC days (today included).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceStats {
    /// Days covered by [`Self::daily`] (clamped to `1..=90`).
    pub days: u32,
    /// Workspace totals.
    pub totals: StatsTotals,
    /// One row per selected project, most recently active first.
    #[serde(default)]
    pub projects: Vec<ProjectStats>,
    /// Most active actors (at most 20), by completed leases plus posted cards.
    #[serde(default)]
    pub actors: Vec<ActorStats>,
    /// Cards per card type, most used first.
    #[serde(default)]
    pub card_types: Vec<NamedCount>,
    /// Daily activity, oldest day first, one entry per day (zero-filled).
    #[serde(default)]
    pub daily: Vec<DailyActivity>,
    /// Scripts run most by hooks and schedules (at most 15).
    #[serde(default)]
    pub top_scripts: Vec<ScriptStats>,
}

/// Totals of [`WorkspaceStats`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsTotals {
    /// Open threads.
    pub threads_open: u64,
    /// Done threads.
    pub threads_done: u64,
    /// Cancelled threads.
    pub threads_cancelled: u64,
    /// Cards posted.
    pub cards_total: u64,
    /// Leases still active.
    pub leases_active: u64,
    /// Leases that completed their thread.
    pub leases_completed: u64,
    /// Leases that expired.
    pub leases_expired: u64,
    /// Leases released without completing.
    pub leases_released: u64,
    /// Leases invalidated (for example, by a reboot).
    pub leases_invalidated: u64,
    /// Hook runs that succeeded.
    pub hook_runs_succeeded: u64,
    /// Hook runs that failed.
    pub hook_runs_failed: u64,
    /// Hook runs that were skipped.
    pub hook_runs_skipped: u64,
    /// Schedule runs whose script succeeded.
    pub schedule_runs_succeeded: u64,
    /// Schedule runs whose script failed.
    pub schedule_runs_failed: u64,
    /// Schedule runs skipped because their schedule was paused.
    pub schedule_runs_skipped: u64,
    /// Mutations committed by hook and schedule runs.
    pub automation_mutations_applied: u64,
    /// Script revisions published (built-in seeds excluded).
    pub scripts_published: u64,
    /// Enabled, approved hooks.
    pub hooks_active: u64,
    /// Enabled, approved schedules.
    pub schedules_active: u64,
}

/// Per-project row of [`WorkspaceStats`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectStats {
    /// Project (board) name.
    pub board: String,
    /// Open threads.
    pub threads_open: u64,
    /// Done threads.
    pub threads_done: u64,
    /// Cancelled threads.
    pub threads_cancelled: u64,
    /// Cards posted.
    pub cards_total: u64,
    /// Leases still active.
    pub leases_active: u64,
    /// Leases that completed their thread.
    pub leases_completed: u64,
    /// Leases that expired.
    pub leases_expired: u64,
    /// Time of the project's newest event (UTC epoch milliseconds), if it has any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity_ms: Option<i64>,
}

/// Per-actor row of [`WorkspaceStats`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActorStats {
    /// Actor label.
    pub actor: String,
    /// Cards the actor posted.
    pub cards_posted: u64,
    /// Leases the actor claimed.
    pub leases_claimed: u64,
    /// Leases the actor completed.
    pub leases_completed: u64,
    /// Leases of the actor that expired.
    pub leases_expired: u64,
    /// Average time from claim to close of the actor's closed leases, in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg_lease_secs: Option<u64>,
}

/// A name with a count, such as a card type and its number of cards.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamedCount {
    /// Name.
    pub name: String,
    /// Count.
    pub count: u64,
}

/// Activity on one UTC day.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DailyActivity {
    /// UTC date (`YYYY-MM-DD`).
    pub date: String,
    /// Threads opened that day.
    pub threads_opened: u64,
    /// Cards posted that day.
    pub cards_posted: u64,
    /// Leases completed that day.
    pub leases_completed: u64,
    /// Hook and schedule runs that succeeded or failed that day.
    pub automation_runs: u64,
}

impl DailyActivity {
    /// Sum of the day's counts, for scaling a chart.
    #[must_use]
    pub const fn total(&self) -> u64 {
        self.threads_opened
            .saturating_add(self.cards_posted)
            .saturating_add(self.leases_completed)
            .saturating_add(self.automation_runs)
    }
}

/// Runs of one script by hooks and schedules.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptStats {
    /// Package address the hooks and schedules pin.
    pub script_name: String,
    /// Runs that succeeded.
    pub runs_succeeded: u64,
    /// Runs that failed.
    pub runs_failed: u64,
    /// Mutations the runs committed.
    pub mutations_applied: u64,
}

/// What a starter automation is: a script to run by hand, a hook, or a schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StarterKind {
    /// A runnable an agent or person runs with `slateyard script run`.
    Manual,
    /// A hook template: enable it with `slateyard hook add`.
    Hook,
    /// A schedule template: enable it with `slateyard schedule add`.
    Schedule,
}

/// Metadata of one built-in `std.*` starter package and how it is meant to be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct StarterAutomation {
    /// Workspace package name (always `std.*`).
    pub name: &'static str,
    /// Short human title.
    pub title: &'static str,
    /// One-paragraph description.
    pub description: &'static str,
    /// How the package is meant to run.
    pub kind: StarterKind,
    /// Recommended hook trigger, for hook templates.
    pub event_kind: Option<&'static str>,
    /// Recommended `card_type` pre-filter, for hook templates on `card.posted`.
    pub card_type_filter: Option<&'static str>,
    /// Recommended cron expression, for schedule templates.
    pub cron: Option<&'static str>,
    /// Recommended schedule mode, for schedule templates.
    pub schedule_mode: Option<ScheduleMode>,
}

/// The built-in starter catalog, in recommended order. The daemon seeds one immutable
/// workspace package per entry at startup.
pub const STARTER_AUTOMATIONS: &[StarterAutomation] = &[
    StarterAutomation {
        name: "std.finish",
        title: "Finish a thread",
        description: "Post a result card, an optional handoff card, and release the lease as \
                      done in one atomic transaction using the caller's lease proof.",
        kind: StarterKind::Manual,
        event_kind: None,
        card_type_filter: None,
        cron: None,
        schedule_mode: None,
    },
    StarterAutomation {
        name: "std.result_gate",
        title: "Flag completions without a result",
        description: "When a lease completes, label the thread missing-result and leave a note \
                      if nobody recorded a result card.",
        kind: StarterKind::Hook,
        event_kind: Some("lease.completed"),
        card_type_filter: None,
        cron: None,
        schedule_mode: None,
    },
    StarterAutomation {
        name: "std.review_flag",
        title: "Request review for results",
        description: "When a result card is posted, label its thread needs-review (once).",
        kind: StarterKind::Hook,
        event_kind: Some("card.posted"),
        card_type_filter: Some("result"),
        cron: None,
        schedule_mode: None,
    },
    StarterAutomation {
        name: "std.lease_expired_triage",
        title: "Triage expired leases",
        description: "When a lease expires, label the thread needs-pickup and summarize the \
                      expired attempt so the next agent can resume cleanly.",
        kind: StarterKind::Hook,
        event_kind: Some("lease.expired"),
        card_type_filter: None,
        cron: None,
        schedule_mode: None,
    },
    StarterAutomation {
        name: "std.stale_sweep",
        title: "Sweep stale threads",
        description: "Every day, label open, unleased threads untouched for a week as stale, in \
                      every project.",
        kind: StarterKind::Schedule,
        event_kind: None,
        card_type_filter: None,
        cron: Some("0 9 * * *"),
        schedule_mode: Some(ScheduleMode::ProjectFanout),
    },
    StarterAutomation {
        name: "std.maintenance_digest",
        title: "Weekly maintenance digest",
        description: "Every week, read every project and report open threads, active leases, \
                      and threads that need review, pickup, or a result.",
        kind: StarterKind::Schedule,
        event_kind: None,
        card_type_filter: None,
        cron: Some("0 8 * * 1"),
        schedule_mode: Some(ScheduleMode::WorkspaceDigest),
    },
    StarterAutomation {
        name: "std.automation_audit",
        title: "Weekly automation audit",
        description: "Every week, read every project and report recurring labels and channels, \
                      flagged threads, and done threads with unresolved flags, as concrete \
                      opportunities for a hook, schedule, or workspace script.",
        kind: StarterKind::Schedule,
        event_kind: None,
        card_type_filter: None,
        cron: Some("0 10 * * 0"),
        schedule_mode: Some(ScheduleMode::WorkspaceDigest),
    },
];

/// Board mutation proposed by a Lua script, validated and committed by the daemon.
///
/// Release 0.2 has no `Claim` mutation: claiming returns a new lease proof and
/// provisions a worktree, so it stays a CLI/API operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProposedMutation {
    /// Post a typed card to a thread.
    PostCard {
        /// Target thread.
        thread: ThreadNumber,
        /// Card type (validated against its schema at commit time).
        card_type: String,
        /// Card body.
        data: serde_json::Value,
    },
    /// Attach a label to a thread.
    AddLabel {
        /// Target thread.
        thread: ThreadNumber,
        /// Label name.
        label: String,
    },
    /// Remove a label from a thread.
    RemoveLabel {
        /// Target thread.
        thread: ThreadNumber,
        /// Label name.
        label: String,
    },
    /// Renew the caller's active lease.
    RenewLease {
        /// Target thread.
        thread: ThreadNumber,
        /// Optional new TTL in seconds.
        ttl_secs: Option<u64>,
    },
    /// Release the caller's active lease.
    ReleaseLease {
        /// Target thread.
        thread: ThreadNumber,
        /// Mark the thread done.
        done: bool,
        /// Keep the managed runner session alive.
        keep_session: bool,
    },
}

/// Result value plus proposed mutations returned by one script run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptPlan {
    /// JSON value returned by the script function.
    pub result: serde_json::Value,
    /// Mutations to validate and commit atomically.
    pub mutations: Vec<ProposedMutation>,
}

/// Snapshot of both the suspend-aware monotonic clock and civil UTC time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClockReading {
    /// Boot/monotonic clock identity (changes on reboot or backup restore).
    pub clock_id: String,
    /// Monotonic nanoseconds since boot (advances across suspend where supported).
    pub monotonic_ns: u64,
    /// Civil UTC time in milliseconds since the Unix epoch.
    pub utc_ms: i64,
}

/// Injected clock abstraction enabling deterministic simulation testing.
pub trait Clock: Send + Sync {
    /// Sample both monotonic and civil time.
    fn now(&self) -> ClockReading;
}

/// Injected identifier generator enabling deterministic simulation testing.
pub trait IdSource: Send + Sync {
    /// Generate a fresh ULID string.
    fn next_ulid(&self) -> String;

    /// Generate a fresh lease proof token.
    fn next_token(&self) -> String;
}

/// Default ULID-based ID source for production runs.
#[derive(Debug, Default)]
pub struct SystemIdSource;

impl IdSource for SystemIdSource {
    fn next_ulid(&self) -> String {
        ulid::Ulid::new().to_string()
    }

    fn next_token(&self) -> String {
        let a = ulid::Ulid::new();
        let b = ulid::Ulid::new();
        format!("{a}{b}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_keys_must_be_trimmed_short_printable_text() {
        assert_eq!(validate_external_key("maintenance/2026-w49"), Ok(()));
        assert_eq!(
            validate_external_key(&"k".repeat(MAX_EXTERNAL_KEY_BYTES)),
            Ok(())
        );
        for bad in [
            String::new(),
            " padded".to_owned(),
            "padded\t".to_owned(),
            "k".repeat(MAX_EXTERNAL_KEY_BYTES + 1),
            "line\nbreak".to_owned(),
            "bell\u{7}".to_owned(),
        ] {
            assert!(
                matches!(
                    validate_external_key(&bad),
                    Err(ModelError::InvalidExternalKey(_))
                ),
                "{bad:?} should be rejected"
            );
        }
    }
}
