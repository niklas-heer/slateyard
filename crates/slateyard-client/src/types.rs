//! Parameter and result structs for the typed [`SlateyardClient`](crate::SlateyardClient) methods.

use slateyard_api::{ActiveThreadStatus, AttentionItem};
use slateyard_model::{
    AttachSpec, AttemptId, Board, Card, Channel, EventSeq, Hook, HookRun, InstanceId,
    LatchrunExecResult, LatchrunSessionInfo, LeaseAttempt, LeaseProof, RunnerKind, RunnerOptions,
    ScriptPackage, ScriptPlan, ScriptRevision, SessionHandle, Thread, ThreadNumber, ThreadState,
    WorktreeBinding,
};

/// Daemon liveness information.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pong {
    /// Current daemon instance ID.
    pub instance_id: InstanceId,
    /// Current event cursor.
    pub cursor: EventSeq,
}

/// Parameters for `init_board`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InitBoardParams {
    /// Board name.
    pub name: String,
    /// Optional repository root path.
    pub repo_root: Option<String>,
    /// Optional canonical Git common directory.
    pub git_common_dir: Option<String>,
    /// Initial channel name.
    pub default_channel: Option<String>,
}

/// A created or existing board with its initial channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardInit {
    /// Board metadata.
    pub board: Board,
    /// Initial channel metadata.
    pub default_channel: Channel,
}

/// Parameters for `create_thread_with`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CreateThreadParams {
    /// Board name.
    pub board: String,
    /// Channel name.
    pub channel: String,
    /// Thread title.
    pub title: String,
    /// Initial labels.
    pub labels: Vec<String>,
    /// Optional board-scoped key; an open thread with the same key is returned instead of a
    /// new one.
    pub external_key: Option<String>,
}

/// A new thread, or the open thread that already carried the requested external key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadCreated {
    /// Thread metadata.
    pub thread: Thread,
    /// Whether this call opened the thread.
    pub created: bool,
}

/// Optional filters for `list_threads`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadFilter {
    /// Channel name.
    pub channel: Option<String>,
    /// Lifecycle state.
    pub state: Option<ThreadState>,
    /// Label.
    pub label: Option<String>,
    /// External key.
    pub external_key: Option<String>,
}

/// Threads together with the snapshot event cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadList {
    /// Matching threads.
    pub threads: Vec<Thread>,
    /// Snapshot event cursor.
    pub cursor: EventSeq,
}

/// A thread with its cards and attempt history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadDetail {
    /// Thread metadata.
    pub thread: Thread,
    /// Cards in chronological order.
    pub cards: Vec<Card>,
    /// Lease attempts in chronological order.
    pub attempts: Vec<LeaseAttempt>,
    /// Snapshot event cursor.
    pub cursor: EventSeq,
}

/// Parameters for `post_card`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostCardParams {
    /// Board name.
    pub board: String,
    /// Board-local thread number.
    pub thread: ThreadNumber,
    /// Card type.
    pub card_type: String,
    /// Card JSON payload.
    pub data: serde_json::Value,
    /// Lease proof, required for progress cards.
    pub proof: Option<LeaseProof>,
}

/// Result of posting a card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardPosted {
    /// Created card.
    pub card: Card,
    /// Whether the post renewed the active lease.
    pub renewed: bool,
    /// Remaining lease time if renewed.
    pub remaining_ms: Option<u64>,
}

/// Parameters for `claim_thread`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimParams {
    /// Board name.
    pub board: String,
    /// Specific thread, or `None` to claim the next open one.
    pub thread: Option<ThreadNumber>,
    /// Channel filter for claiming the next thread.
    pub channel: Option<String>,
    /// Label filter for claiming the next thread.
    pub label: Option<String>,
    /// Explicit actor name.
    pub actor: String,
    /// Lease TTL in seconds.
    pub ttl_secs: Option<u64>,
    /// Whether to provision a Git worktree.
    pub worktree: bool,
    /// Runner backend.
    pub runner: RunnerKind,
    /// Command argv launched inside the runner session (for `t3`, the opening request).
    pub command: Vec<String>,
    /// T3 Code provider, model, and model options (`t3` runner only).
    pub runner_options: RunnerOptions,
    /// Explicit base commit for the worktree.
    pub base_commit: Option<String>,
    /// Prior attempt to carry commits forward from.
    pub from_attempt: Option<AttemptId>,
    /// Resume the caller's own immediately prior expired attempt.
    pub resume: bool,
}

/// Result of a successful claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claimed {
    /// Claimed thread number.
    pub thread: ThreadNumber,
    /// Actor holding the lease.
    pub actor: String,
    /// Issued lease proof.
    pub proof: LeaseProof,
    /// Remaining lease time in milliseconds.
    pub remaining_ms: u64,
    /// Approximate UTC expiry in milliseconds.
    pub expires_at_ms: i64,
    /// Provisioned worktree.
    pub worktree: Option<WorktreeBinding>,
    /// Started runner session.
    pub session: Option<SessionHandle>,
}

/// Result of an explicit renewal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Renewed {
    /// Thread number.
    pub thread: ThreadNumber,
    /// Remaining lease time in milliseconds.
    pub remaining_ms: u64,
    /// Approximate UTC expiry in milliseconds.
    pub expires_at_ms: i64,
}

/// Result of releasing or completing a lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Released {
    /// Thread number.
    pub thread: ThreadNumber,
    /// Thread state after the release.
    pub state: ThreadState,
}

/// Active leases and attention items.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusSnapshot {
    /// Snapshot event cursor.
    pub cursor: EventSeq,
    /// Threads with active leases.
    pub active: Vec<ActiveThreadStatus>,
    /// Items waiting for a human.
    pub attention: Vec<AttentionItem>,
    /// Sessions of the local Latchrun service (empty when it is not running).
    pub latchrun_sessions: Vec<LatchrunSessionInfo>,
}

/// Attach instructions for a thread's runner session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachInfo {
    /// Thread number.
    pub thread: ThreadNumber,
    /// Command to run to attach.
    pub attach: AttachSpec,
}

/// Result of sending a message to a thread's runner session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionMessageSent {
    /// Thread number.
    pub thread: ThreadNumber,
    /// Runner session that received the message.
    pub session_id: String,
}

/// Parameters for `wait_event`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WaitParams {
    /// Board filter.
    pub board: Option<String>,
    /// Channel filter.
    pub channel: Option<String>,
    /// Event kind allowlist; empty matches all kinds.
    pub kinds: Vec<String>,
    /// Resume strictly after this sequence number.
    pub since: Option<EventSeq>,
    /// Maximum wait in milliseconds.
    pub timeout_ms: u64,
}

/// One package revision with its package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptDetail {
    /// Package metadata.
    pub package: ScriptPackage,
    /// Requested revision, including its source.
    pub revision: ScriptRevision,
}

/// Outcome of `check_script`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptCheck {
    /// Package name.
    pub name: String,
    /// SHA-256 digest of the (formatted) source.
    pub digest: String,
    /// Statically required package addresses.
    pub dependencies: Vec<String>,
    /// The formatted source, when formatting was requested.
    pub formatted: Option<String>,
}

/// Parameters for `run_script`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunScriptParams {
    /// Board name.
    pub board: String,
    /// Runnable package name.
    pub name: String,
    /// Revision to run, or `None` for the latest.
    pub revision: Option<u32>,
    /// Argument passed to the script's entry function.
    pub args: serde_json::Value,
    /// Lease proof for lease-guarded mutations on the proof's thread.
    pub proof: Option<LeaseProof>,
    /// Only return the proposed plan; write nothing.
    pub dry_run: bool,
}

/// Result of a committed script run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptRun {
    /// Package that ran.
    pub name: String,
    /// Revision that ran.
    pub revision: u32,
    /// The script's result and the mutations that were committed.
    pub plan: ScriptPlan,
    /// Cards the plan posted.
    pub cards_posted: Vec<Card>,
    /// Mutations committed (zero for a dry run).
    pub mutations_applied: u32,
    /// Whether this was a dry run that wrote nothing.
    pub dry_run: bool,
}

/// Parameters for `add_hook`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddHookParams {
    /// Project name, or `None` for a workspace hook.
    pub board: Option<String>,
    /// Unique hook name on the board.
    pub name: String,
    /// Runnable package to run.
    pub script_name: String,
    /// Revision to pin, or `None` for the latest.
    pub script_revision: Option<u32>,
    /// Triggering event kind.
    pub event_kind: String,
    /// Channel the triggering event must belong to.
    pub channel_filter: Option<String>,
    /// Workspace hooks only: limit the hook to these projects (empty for every project).
    pub board_filter: Vec<String>,
    /// Only trigger on `card.posted` events of this card type.
    pub card_type_filter: Option<String>,
    /// Only trigger on label events for this label.
    pub label_filter: Option<String>,
}

/// Hooks on a board and their most recent runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookList {
    /// Live hooks, ordered by name.
    pub hooks: Vec<Hook>,
    /// Most recent runs, newest first.
    pub recent_runs: Vec<HookRun>,
}

/// Parameters for `add_latchrun_alias`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddLatchrunAliasParams {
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

/// Parameters for `exec_latchrun`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecLatchrunParams {
    /// Board name.
    pub board: String,
    /// Thread the lease guards.
    pub thread: ThreadNumber,
    /// Alias to run.
    pub alias: String,
    /// The caller's live lease proof for `thread`.
    pub proof: LeaseProof,
}

/// Status of a Latchrun alias run. Command output is never returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LatchrunExec {
    /// Alias that ran.
    pub alias: String,
    /// Operation ID Latchrun recorded the submission under.
    pub operation_id: String,
    /// How the command ended.
    pub outcome: LatchrunExecResult,
    /// The secret-free card posted when Latchrun refused the command.
    pub policy_denied_card: Option<Card>,
}

/// Parameters for `add_schedule`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AddScheduleParams {
    /// Board name, or `None` for a fleet-wide schedule (which cannot run a script).
    pub board: Option<String>,
    /// Unique live name per board (or among fleet-wide schedules).
    pub name: String,
    /// Fire every this many seconds. Exclusive with `cron`.
    pub every_secs: Option<u64>,
    /// Fire on this 5-field cron expression. Exclusive with `every_secs`.
    pub cron: Option<String>,
    /// Cron time zone: `UTC` (the default), `local`, or an IANA name.
    pub timezone: Option<String>,
    /// Runnable package to run on every tick.
    pub script_name: Option<String>,
    /// Revision to pin, or `None` for the latest.
    pub script_revision: Option<u32>,
    /// How the script runs: project fan-out (the default with a script) or workspace digest.
    pub mode: Option<slateyard_model::ScheduleMode>,
}

/// Schedules and their most recent runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleList {
    /// Live schedules ordered by board, then name.
    pub schedules: Vec<slateyard_model::Schedule>,
    /// Most recent runs, newest first.
    pub recent_runs: Vec<slateyard_model::ScheduleRun>,
}

/// Threads across every board plus the snapshot event cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetThreadList {
    /// Threads, most recently updated first.
    pub threads: Vec<slateyard_api::FleetThread>,
    /// Number of threads matching the filters before the limit.
    pub total: u64,
    /// Snapshot event cursor.
    pub cursor: slateyard_model::EventSeq,
}

/// Parameters for `list_events`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListEventsParams {
    /// Optional board name filter.
    pub board: Option<String>,
    /// Optional channel name filter.
    pub channel: Option<String>,
    /// Event kinds to match (empty matches all).
    pub kinds: Vec<String>,
    /// Event kinds to leave out (empty leaves out none).
    pub exclude_kinds: Vec<String>,
    /// Return events strictly after this cursor, oldest first; `None` returns the newest
    /// page, newest first.
    pub since: Option<slateyard_model::EventSeq>,
    /// Most events to return (the daemon defaults to 80).
    pub limit: Option<u32>,
}

/// Events across the fleet plus the snapshot event cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetEventList {
    /// Matching events (newest first without `since`, oldest first with it).
    pub events: Vec<slateyard_api::FleetEvent>,
    /// Snapshot event cursor.
    pub cursor: slateyard_model::EventSeq,
}
