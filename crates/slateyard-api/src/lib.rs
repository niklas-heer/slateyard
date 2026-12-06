//! Versioned wire protocol envelopes, requests, responses, and errors for Slateyard.

use serde::{Deserialize, Serialize};
use slateyard_model::{
    AttachSpec, AttemptId, Board, BoardEvent, Card, CardSchema, Channel, ErrorCode, EventSeq, Hook,
    HookRun, InstanceId, LatchrunAliasRecord, LatchrunExecResult, LatchrunSessionInfo,
    LeaseAttempt, LeaseProof, RequestId, RunnerKind, RunnerOptions, Schedule, ScheduleRun,
    SchemaId, ScriptKind, ScriptPackage, ScriptPlan, ScriptRevision, SessionHandle, SessionState,
    Thread, ThreadNumber, ThreadState, WorktreeBinding,
};

/// Wire protocol version.
pub const PROTOCOL_VERSION: u32 = 1;

/// Request envelope sent as a single JSON line over the local Unix socket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestEnvelope {
    /// Wire protocol version (`PROTOCOL_VERSION`).
    pub version: u32,
    /// Optional client idempotency key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<RequestId>,
    /// Optional caller actor label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    /// Concrete RPC request payload.
    pub request: Request,
}

impl RequestEnvelope {
    /// Construct a protocol-v1 request envelope.
    #[must_use]
    pub const fn new(
        request: Request,
        actor: Option<String>,
        request_id: Option<RequestId>,
    ) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            request_id,
            actor,
            request,
        }
    }
}

/// Response envelope returned as a single JSON line over the local Unix socket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseEnvelope {
    /// Wire protocol version (`PROTOCOL_VERSION`).
    pub version: u32,
    /// Successful response payload or structured error.
    pub result: Result<Response, ApiError>,
}

impl ResponseEnvelope {
    /// Construct a successful response envelope.
    #[must_use]
    pub const fn ok(response: Response) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            result: Ok(response),
        }
    }

    /// Construct an error response envelope.
    #[must_use]
    pub const fn err(error: ApiError) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            result: Err(error),
        }
    }
}

/// Structured wire error with stable error code and optional machine-readable details.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiError {
    /// Machine-readable error code.
    pub code: ErrorCode,
    /// Human-readable error message.
    pub message: String,
    /// Optional structured context (for example, current lease holder and expiry).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
}

impl ApiError {
    /// Create a new API error without extra details.
    #[must_use]
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: None,
        }
    }

    /// Attach structured JSON details to this error.
    #[must_use]
    pub fn with_details(mut self, details: serde_json::Value) -> Self {
        self.details = Some(details);
        self
    }
}

/// Wire RPC request variants for Releases 0.1 and 0.2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// Check daemon health and instance identity.
    Ping,
    /// Create or ensure a board exists.
    InitBoard {
        /// Board name.
        name: String,
        /// Optional repository root path.
        repo_root: Option<String>,
        /// Optional canonical Git common directory.
        git_common_dir: Option<String>,
        /// Initial channel name (defaults to `"general"`).
        default_channel: Option<String>,
    },
    /// List all boards.
    ListBoards,
    /// Add a channel to a board.
    CreateChannel {
        /// Board name.
        board: String,
        /// Channel name.
        name: String,
        /// Optional default schema ID.
        default_schema_id: Option<SchemaId>,
    },
    /// List channels in a board.
    ListChannels {
        /// Board name.
        board: String,
    },
    /// Register an immutable custom JSON Schema revision for a card type.
    AddSchema {
        /// Board name.
        board: String,
        /// Card type name.
        card_type: String,
        /// JSON Schema Draft 2020-12 document.
        schema: serde_json::Value,
    },
    /// List built-in and board-registered schemas.
    ListSchemas {
        /// Board name.
        board: String,
    },
    /// Open a new thread in a channel.
    CreateThread {
        /// Board name.
        board: String,
        /// Channel name.
        channel: String,
        /// Thread title.
        title: String,
        /// Initial labels.
        #[serde(default)]
        labels: Vec<String>,
        /// Optional board-scoped key: while an open thread carries it, that thread is
        /// returned (`created: false`) instead of opening a duplicate.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        external_key: Option<String>,
    },
    /// List threads in a board with optional filters.
    ListThreads {
        /// Board name.
        board: String,
        /// Optional channel name filter.
        channel: Option<String>,
        /// Optional lifecycle state filter.
        state: Option<ThreadState>,
        /// Optional label filter.
        label: Option<String>,
        /// Optional external key filter.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        external_key: Option<String>,
    },
    /// Fetch a thread, its cards, and its attempt history.
    GetThread {
        /// Board name.
        board: String,
        /// Board-local thread number.
        thread: ThreadNumber,
    },
    /// Post a typed card to a thread.
    PostCard {
        /// Board name.
        board: String,
        /// Board-local thread number.
        thread: ThreadNumber,
        /// Card type (`note`, `status`, `result`, `question`, `handoff`, or custom).
        card_type: String,
        /// Card JSON payload.
        data: serde_json::Value,
        /// Optional lease proof (required for progress cards; renews the lease atomically).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        proof: Option<LeaseProof>,
    },
    /// Add or remove a label on a thread.
    LabelThread {
        /// Board name.
        board: String,
        /// Board-local thread number.
        thread: ThreadNumber,
        /// Label text.
        label: String,
        /// `true` to add, `false` to remove.
        add: bool,
    },
    /// Claim a specific thread or the oldest open matching thread (`thread: None`).
    ClaimThread {
        /// Board name.
        board: String,
        /// Specific thread number, or `None` for `--next`.
        thread: Option<ThreadNumber>,
        /// Optional channel filter when `thread` is `None`.
        channel: Option<String>,
        /// Optional label filter when `thread` is `None`.
        label: Option<String>,
        /// Explicit non-empty actor name.
        actor: String,
        /// Optional lease TTL in seconds.
        ttl_secs: Option<u64>,
        /// Whether to provision a Git worktree when the board is Git-backed.
        worktree: bool,
        /// Runner backend (`none`, `tmux`, or `t3`).
        runner: RunnerKind,
        /// Optional command argv to launch inside the runner session. For `t3`, the words
        /// are joined into the request that opens the T3 Code thread.
        #[serde(default)]
        command: Vec<String>,
        /// T3 Code provider, model, and model options (`t3` runner only).
        #[serde(default, skip_serializing_if = "RunnerOptions::is_empty")]
        runner_options: RunnerOptions,
        /// Optional explicit base commit SHA for the worktree.
        base_commit: Option<String>,
        /// Optional prior attempt ID to carry forward commits from.
        from_attempt: Option<AttemptId>,
        /// Allow the same actor to resume from its own immediately prior expired attempt.
        #[serde(default)]
        resume: bool,
    },
    /// Explicitly renew an active lease.
    RenewLease {
        /// Board name.
        board: String,
        /// Board-local thread number.
        thread: ThreadNumber,
        /// Active lease proof.
        proof: LeaseProof,
        /// Optional TTL in seconds.
        ttl_secs: Option<u64>,
    },
    /// Release or complete an active lease.
    ReleaseLease {
        /// Board name.
        board: String,
        /// Board-local thread number.
        thread: ThreadNumber,
        /// Active lease proof.
        proof: LeaseProof,
        /// Mark thread `done` if `true`.
        done: bool,
        /// Keep managed runner session alive for inspection if `true`.
        #[serde(default)]
        keep_session: bool,
    },
    /// Return active leases, attention items, and event cursor for a board or all boards.
    Status {
        /// Optional board name filter.
        board: Option<String>,
    },
    /// Return the command needed to attach to a thread's active runner session.
    AttachInfo {
        /// Board name.
        board: String,
        /// Board-local thread number.
        thread: ThreadNumber,
    },
    /// Send a message to the agent in a thread's active runner session (T3 Code only).
    SendSessionMessage {
        /// Board name.
        board: String,
        /// Board-local thread number.
        thread: ThreadNumber,
        /// Message text for the agent.
        message: String,
    },
    /// Block until a matching event arrives after `since` or `timeout_ms` elapses.
    WaitEvent {
        /// Optional board name filter.
        board: Option<String>,
        /// Optional channel name filter.
        channel: Option<String>,
        /// Optional event kind allowlist (empty matches all).
        #[serde(default)]
        kinds: Vec<String>,
        /// Resume strictly after this sequence number.
        since: Option<EventSeq>,
        /// Maximum wait time in milliseconds.
        timeout_ms: u64,
    },
    /// Inspect local daemon and runner health.
    Doctor,
    /// Write a consistent `SQLite` online backup to `destination`.
    Backup {
        /// Destination file path.
        destination: String,
    },
    /// Gracefully stop the daemon (leaving running tmux sessions intact).
    Shutdown,
    /// Check and publish a new immutable Lua package revision.
    PublishScript {
        /// Board name.
        board: String,
        /// Package name (for example, `review.handoff`).
        name: String,
        /// Runnable entry point or importable library.
        kind: ScriptKind,
        /// Lua 5.4 source, exactly as it should be stored.
        source: String,
    },
    /// List the Lua packages published on a board.
    ListScripts {
        /// Board name.
        board: String,
    },
    /// Fetch one package revision (the latest when `revision` is `None`).
    GetScript {
        /// Board name.
        board: String,
        /// Package name.
        name: String,
        /// Revision number, or `None` for the latest.
        #[serde(default)]
        revision: Option<u32>,
    },
    /// Run a runnable package and commit its proposed mutations atomically.
    RunScript {
        /// Board name.
        board: String,
        /// Package name.
        name: String,
        /// Revision number, or `None` for the latest.
        #[serde(default)]
        revision: Option<u32>,
        /// Argument passed to the script's entry function.
        #[serde(default)]
        args: serde_json::Value,
        /// Optional lease proof for lease-guarded mutations on the proof's thread.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        proof: Option<LeaseProof>,
    },
    /// Approve a hook that runs a pinned runnable revision on matching board events.
    AddHook {
        /// Board name.
        board: String,
        /// Unique hook name on the board.
        name: String,
        /// Runnable package to run.
        script_name: String,
        /// Revision to pin, or `None` for the latest.
        #[serde(default)]
        script_revision: Option<u32>,
        /// Event kind that triggers the hook (for example, `lease.expired`).
        event_kind: String,
        /// Optional channel the triggering event must belong to.
        #[serde(default)]
        channel_filter: Option<String>,
    },
    /// List a board's hooks and their recent runs.
    ListHooks {
        /// Board name.
        board: String,
    },
    /// Remove a hook so it no longer runs.
    RemoveHook {
        /// Board name.
        board: String,
        /// Hook name.
        name: String,
    },
    /// Approve an alias for one exact command in one Latchrun session.
    AddLatchrunAlias {
        /// Board name.
        board: String,
        /// Unique alias name on the board.
        name: String,
        /// Latchrun session name or ID.
        session: String,
        /// Exact argv; the first element is the absolute executable.
        argv: Vec<String>,
        /// Absolute directory that must contain a submitting worktree.
        #[serde(default)]
        worktree_root_prefix: Option<String>,
    },
    /// List a board's Latchrun aliases.
    ListLatchrunAliases {
        /// Board name.
        board: String,
    },
    /// Remove a Latchrun alias.
    RemoveLatchrunAlias {
        /// Board name.
        board: String,
        /// Alias name.
        name: String,
    },
    /// Summaries of the sessions the local Latchrun service knows.
    ListLatchrunSessions,
    /// Run an alias for the holder of a live lease and report its status (never output).
    ExecLatchrun {
        /// Board name.
        board: String,
        /// Thread the lease guards.
        thread: ThreadNumber,
        /// Alias to run.
        alias: String,
        /// The caller's live lease proof for `thread`.
        proof: LeaseProof,
    },
    /// Approve a schedule that emits `schedule.tick` events and may run a pinned script.
    AddSchedule {
        /// Board name, or `None` for a fleet-wide schedule (which cannot run a script).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        board: Option<String>,
        /// Unique live name per board (or among fleet-wide schedules).
        name: String,
        /// Fire every this many seconds. Exclusive with `cron`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        every_secs: Option<u64>,
        /// Fire on this 5-field cron expression. Exclusive with `every_secs`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cron: Option<String>,
        /// Cron time zone: `UTC` (the default), `local`, or an IANA name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timezone: Option<String>,
        /// Runnable package to run on every tick (board-scoped schedules only).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        script_name: Option<String>,
        /// Revision to pin, or `None` for the latest.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        script_revision: Option<u32>,
    },
    /// List schedules and their recent runs.
    ListSchedules {
        /// Board name, or `None` for the fleet-wide schedules.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        board: Option<String>,
        /// List every schedule on every board plus the fleet-wide ones.
        #[serde(default)]
        all: bool,
    },
    /// Pause or resume a schedule.
    SetScheduleEnabled {
        /// Board name, or `None` for a fleet-wide schedule.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        board: Option<String>,
        /// Schedule name.
        name: String,
        /// `false` pauses, `true` resumes.
        enabled: bool,
    },
    /// Remove a schedule so it never fires again.
    RemoveSchedule {
        /// Board name, or `None` for a fleet-wide schedule.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        board: Option<String>,
        /// Schedule name.
        name: String,
    },
    /// Threads across every board, most recently updated first.
    ListFleetThreads {
        /// Optional lifecycle state filter.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<ThreadState>,
        /// Most threads to return (default 200, at most 1000).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    /// Recent events across the fleet: the newest page (newest first) without `since`, or
    /// the events after `since` (oldest first) for polling.
    ListEvents {
        /// Optional board name filter.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        board: Option<String>,
        /// Optional channel name filter.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channel: Option<String>,
        /// Event kinds to match (empty matches all).
        #[serde(default)]
        kinds: Vec<String>,
        /// Return events strictly after this cursor, oldest first.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        since: Option<EventSeq>,
        /// Most events to return (default 80, clamped to `1..=1000`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
}

/// A thread together with the name of its board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetThread {
    /// Board name.
    pub board: String,
    /// Thread summary (including any active lease).
    pub thread: Thread,
}

/// An event together with the name of its board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetEvent {
    /// Board name, or `None` for a fleet-wide event (such as a `--all` schedule tick).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board: Option<String>,
    /// The event.
    pub event: BoardEvent,
}

/// Summary of an item requiring human attention.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttentionItem {
    /// Board name (`*` for a fleet-wide schedule).
    pub board: String,
    /// Board-local thread number, when the item belongs to a thread.
    pub thread: Option<ThreadNumber>,
    /// Category (`question`, `unresolved_effect`, `hook_failed`, `policy_denied`,
    /// `schedule_failed`).
    pub kind: String,
    /// Human-readable summary.
    pub summary: String,
    /// Creation timestamp (UTC epoch milliseconds).
    pub created_at_ms: i64,
}

/// Single diagnostic check reported by `doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorCheck {
    /// Component name (for example, `daemon`, `sqlite`, `git`, `tmux`).
    pub name: String,
    /// Whether the check passed.
    pub ok: bool,
    /// Detail message or version info.
    pub detail: String,
}

/// Wire RPC response variants for Releases 0.1 and 0.2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Response {
    /// Daemon liveness response.
    Pong {
        /// Current daemon instance ID.
        instance_id: InstanceId,
        /// Current event cursor.
        cursor: EventSeq,
    },
    /// Created or existing board.
    Board {
        /// Board metadata.
        board: Board,
        /// Initial channel metadata.
        default_channel: Channel,
    },
    /// List of boards.
    Boards {
        /// Boards ordered by creation time.
        boards: Vec<Board>,
    },
    /// Created channel.
    Channel {
        /// Channel metadata.
        channel: Channel,
    },
    /// List of channels.
    Channels {
        /// Channels in the board.
        channels: Vec<Channel>,
    },
    /// Registered schema.
    Schema {
        /// Schema metadata.
        schema: CardSchema,
    },
    /// List of schemas.
    Schemas {
        /// Built-in and board schemas.
        schemas: Vec<CardSchema>,
    },
    /// Created or updated thread.
    Thread {
        /// Thread metadata.
        thread: Thread,
        /// For `create_thread`: whether the call opened a new thread (`false` when an open
        /// thread with the same external key was returned). Absent for other requests.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        created: Option<bool>,
    },
    /// List of threads.
    Threads {
        /// Matching threads.
        threads: Vec<Thread>,
        /// Snapshot event cursor.
        cursor: EventSeq,
    },
    /// Full thread view with cards and attempt history.
    ThreadDetail {
        /// Thread metadata.
        thread: Thread,
        /// Cards in chronological order.
        cards: Vec<Card>,
        /// Lease attempts in chronological order.
        attempts: Vec<LeaseAttempt>,
        /// Snapshot event cursor.
        cursor: EventSeq,
    },
    /// Posted card plus updated lease remaining time if renewed.
    CardPosted {
        /// Created card.
        card: Card,
        /// Whether posting this card renewed the active lease.
        renewed: bool,
        /// Remaining lease time in milliseconds if renewed.
        remaining_ms: Option<u64>,
    },
    /// Result of claiming a thread.
    Claimed {
        /// Claimed thread number.
        thread: ThreadNumber,
        /// Actor holding the lease.
        actor: String,
        /// Issued lease proof.
        proof: LeaseProof,
        /// Remaining lease time in milliseconds.
        remaining_ms: u64,
        /// Approximate UTC expiry timestamp in milliseconds.
        expires_at_ms: i64,
        /// Provisioned worktree, if any.
        worktree: Option<WorktreeBinding>,
        /// Started runner session, if any.
        session: Option<SessionHandle>,
    },
    /// Result of renewing a lease.
    Renewed {
        /// Thread number.
        thread: ThreadNumber,
        /// Remaining lease time in milliseconds.
        remaining_ms: u64,
        /// Approximate UTC expiry timestamp in milliseconds.
        expires_at_ms: i64,
    },
    /// Result of releasing or completing a lease.
    Released {
        /// Thread number.
        thread: ThreadNumber,
        /// Updated thread lifecycle state.
        state: ThreadState,
    },
    /// Snapshot of active leases and attention items.
    Status {
        /// Snapshot event cursor.
        cursor: EventSeq,
        /// Active threads with leases (plus observed session states when available).
        active: Vec<ActiveThreadStatus>,
        /// Items waiting for human attention.
        attention: Vec<AttentionItem>,
        /// Sessions of the local Latchrun service (empty when it is not running).
        #[serde(default)]
        latchrun_sessions: Vec<LatchrunSessionInfo>,
    },
    /// Attach instructions for a thread's runner session.
    Attach {
        /// Thread number.
        thread: ThreadNumber,
        /// Command invocation to attach.
        attach: AttachSpec,
    },
    /// A message was queued on a thread's runner session.
    SessionMessageSent {
        /// Thread number.
        thread: ThreadNumber,
        /// Runner session that received the message (for T3 Code, the thread id).
        session_id: String,
    },
    /// Event returned by `wait`.
    Event {
        /// Matched board event.
        event: BoardEvent,
    },
    /// Health diagnostics.
    Doctor {
        /// Individual component checks.
        checks: Vec<DoctorCheck>,
    },
    /// Backup confirmation.
    BackupComplete {
        /// Destination file path written.
        destination: String,
    },
    /// Shutdown acknowledgement.
    ShuttingDown,
    /// Newly published package revision.
    ScriptPublished {
        /// The immutable revision, including its locked dependency graph.
        revision: ScriptRevision,
    },
    /// Packages on a board.
    Scripts {
        /// Packages ordered by name.
        scripts: Vec<ScriptPackage>,
    },
    /// One package revision.
    ScriptDetail {
        /// Package metadata.
        package: ScriptPackage,
        /// Requested revision.
        revision: ScriptRevision,
    },
    /// Outcome of a committed script run.
    ScriptRan {
        /// Package name.
        name: String,
        /// Revision that ran.
        revision: u32,
        /// Script result and the mutations that were committed.
        plan: ScriptPlan,
        /// Cards created by the plan, in order.
        cards_posted: Vec<Card>,
    },
    /// Created hook.
    Hook {
        /// Hook metadata, pinned to an exact revision and digest.
        hook: Hook,
    },
    /// Hooks on a board.
    Hooks {
        /// Active hooks ordered by name.
        hooks: Vec<Hook>,
        /// Most recent hook runs, newest first.
        recent_runs: Vec<HookRun>,
    },
    /// Removal acknowledgement.
    HookRemoved {
        /// Removed hook name.
        name: String,
    },
    /// A newly approved Latchrun alias.
    LatchrunAlias {
        /// The alias.
        alias: LatchrunAliasRecord,
    },
    /// A board's Latchrun aliases.
    LatchrunAliases {
        /// Aliases ordered by name.
        aliases: Vec<LatchrunAliasRecord>,
    },
    /// A removed Latchrun alias.
    LatchrunAliasRemoved {
        /// Alias name.
        name: String,
    },
    /// Latchrun sessions.
    LatchrunSessions {
        /// Secret-free session summaries.
        sessions: Vec<LatchrunSessionInfo>,
    },
    /// Status of a Latchrun alias run. Command output is never returned.
    LatchrunExecuted {
        /// Alias that ran.
        alias: String,
        /// Operation ID Latchrun recorded the submission under.
        operation_id: String,
        /// How the command ended.
        outcome: LatchrunExecResult,
        /// The secret-free card posted when Latchrun refused the command.
        #[serde(default)]
        policy_denied_card: Option<Card>,
    },
    /// A new, paused, resumed, or removed schedule.
    Schedule {
        /// The schedule.
        schedule: Schedule,
    },
    /// Schedules and their recent runs.
    Schedules {
        /// Live schedules ordered by board, then name.
        schedules: Vec<Schedule>,
        /// Most recent runs, newest first.
        recent_runs: Vec<ScheduleRun>,
    },
    /// Threads across every board.
    FleetThreads {
        /// Threads, most recently updated first.
        threads: Vec<FleetThread>,
        /// Snapshot event cursor.
        cursor: EventSeq,
    },
    /// Events across the fleet.
    Events {
        /// Matching events (newest first without `since`, oldest first with it).
        events: Vec<FleetEvent>,
        /// Snapshot event cursor.
        cursor: EventSeq,
    },
}

/// Active thread and observed runner state returned in [`Response::Status`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveThreadStatus {
    /// Board name.
    pub board: String,
    /// Thread summary (including active lease).
    pub thread: Thread,
    /// Live observed runner state, if a runner session is bound.
    pub session_state: Option<SessionState>,
    /// Read-only tail of the runner's terminal (its last few lines), when the session is
    /// alive or has exited but is still kept.
    #[serde(default)]
    pub session_preview: Option<String>,
}
