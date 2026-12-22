//! Display-independent UI state: daemon snapshots, selection, filters, and view rows.
//!
//! [`load_snapshot`] reads everything the six views need across every project in one pass.
//! [`UiState`] keeps the latest snapshot plus purely local choices (tab, project chips,
//! search, selected thread). The shared project filter narrows every view at render time.
//! The Overview's thread list is the one exception: its project and state filters go to the
//! daemon, which applies them before the thread limit, so a quiet project's open threads are
//! never pushed out by busier ones. Lease countdowns derive from the
//! snapshot's `remaining_ms` and the instant it loaded, so a single shared tick animates
//! every bar without asking the daemon again.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::Instant;

use serde_json::{Map, Value};
use slateyard_api::{
    ActiveThreadStatus, ApiError, AttentionItem, FleetEvent, FleetThread, WorkspaceStats,
};
use slateyard_client::{ClientError, ScriptDetail, SlateyardClient, ThreadDetail};
use slateyard_model::{
    APPROVAL_PENDING, AttachSpec, Board, Channel, ErrorCode, EventSeq, Hook, HookId, HookRun,
    LatchrunSessionInfo, LeaseSummary, RunnerKind, STD_SCRIPT_PREFIX, Schedule, ScheduleId,
    ScheduleRun, ScriptPackage, SessionState, Thread, ThreadNumber, ThreadState,
};

use crate::activity::ActivityFeed;
use crate::automations::{self, AutomationPreview, RunForm, StarterCard};
use crate::format;
use crate::lease;
use crate::notify::{self, DesktopNotice};
use crate::stats::STATS_DAYS;

/// Channel a new thread goes to when the composer names none and the project has it.
pub const DEFAULT_CHANNEL: &str = "general";

/// Maximum threads the Overview reads across the selected projects.
pub const FLEET_THREAD_LIMIT: u32 = 1_000;

/// Primary navigation tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tab {
    /// Threads, live leases, and activity across every project.
    #[default]
    Overview,
    /// One thread's timeline and reply box.
    Thread,
    /// Items waiting on a human.
    Attention,
    /// Active worktrees and runner sessions.
    Sessions,
    /// Starter catalog, hooks, schedules, and the script library.
    Automations,
    /// Workspace statistics.
    Stats,
}

impl Tab {
    /// Tabs in navigation order.
    pub const ALL: [Self; 6] = [
        Self::Overview,
        Self::Thread,
        Self::Attention,
        Self::Sessions,
        Self::Automations,
        Self::Stats,
    ];

    /// Tab label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Thread => "Thread",
            Self::Attention => "Attention",
            Self::Sessions => "Sessions",
            Self::Automations => "Automations",
            Self::Stats => "Stats",
        }
    }
}

/// Thread lifecycle filter on the Overview.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StateFilter {
    /// Only open threads.
    #[default]
    Open,
    /// Only done threads.
    Done,
    /// Only cancelled threads.
    Cancelled,
    /// Every thread.
    All,
}

impl StateFilter {
    /// Filters in display order.
    pub const ALL: [Self; 4] = [Self::Open, Self::Done, Self::Cancelled, Self::All];

    /// Filter label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Done => "done",
            Self::Cancelled => "cancelled",
            Self::All => "all",
        }
    }

    /// The thread state the daemon filters on, or `None` for every state.
    #[must_use]
    pub const fn as_thread_state(self) -> Option<ThreadState> {
        match self {
            Self::Open => Some(ThreadState::Open),
            Self::Done => Some(ThreadState::Done),
            Self::Cancelled => Some(ThreadState::Cancelled),
            Self::All => None,
        }
    }

    /// Whether a thread in `state` passes this filter.
    #[must_use]
    pub const fn matches(self, state: ThreadState) -> bool {
        matches!(
            (self, state),
            (Self::All, _)
                | (Self::Open, ThreadState::Open)
                | (Self::Done, ThreadState::Done)
                | (Self::Cancelled, ThreadState::Cancelled)
        )
    }
}

/// Lease filter on the Overview thread list, applied locally.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClaimFilter {
    /// Claimed and unclaimed threads.
    #[default]
    All,
    /// Only threads with an active lease.
    Claimed,
    /// Only threads without an active lease.
    Unclaimed,
}

impl ClaimFilter {
    /// Filters in display order.
    pub const ALL: [Self; 3] = [Self::All, Self::Claimed, Self::Unclaimed];

    /// Filter label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "any",
            Self::Claimed => "claimed",
            Self::Unclaimed => "unclaimed",
        }
    }

    /// Whether a thread with (`true`) or without (`false`) an active lease passes.
    #[must_use]
    pub const fn matches(self, claimed: bool) -> bool {
        match self {
            Self::All => true,
            Self::Claimed => claimed,
            Self::Unclaimed => !claimed,
        }
    }
}

/// How the Overview groups its thread rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GroupBy {
    /// One list, most recently updated first.
    #[default]
    Recent,
    /// One group per project.
    Project,
    /// One group per channel name.
    Channel,
}

impl GroupBy {
    /// Groupings in display order.
    pub const ALL: [Self; 3] = [Self::Recent, Self::Project, Self::Channel];

    /// Toggle label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Recent => "recent",
            Self::Project => "by project",
            Self::Channel => "by channel",
        }
    }
}

/// Category filter on the Overview's live activity feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ActivityFilter {
    /// Every event the feed keeps.
    #[default]
    All,
    /// `card.*` events.
    Cards,
    /// `lease.*` and `thread.*` events.
    Leases,
    /// `hook.*`, `schedule.*`, and `script.*` events.
    Automations,
}

impl ActivityFilter {
    /// Filters in display order.
    pub const ALL: [Self; 4] = [Self::All, Self::Cards, Self::Leases, Self::Automations];

    /// Pill label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Cards => "cards",
            Self::Leases => "leases",
            Self::Automations => "automations",
        }
    }

    /// Whether an event of `kind` passes this filter.
    #[must_use]
    pub fn matches(self, kind: &str) -> bool {
        let prefixes: &[&str] = match self {
            Self::All => return true,
            Self::Cards => &["card."],
            Self::Leases => &["lease.", "thread."],
            Self::Automations => &["hook.", "schedule.", "script."],
        };
        prefixes.iter().any(|prefix| kind.starts_with(prefix))
    }
}

/// Connection state shown in the header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Connection {
    /// The first snapshot has not arrived yet.
    Connecting,
    /// The last snapshot or long poll succeeded.
    Connected,
    /// The daemon could not be reached or returned an error.
    Failed(String),
}

/// A thread addressed across projects.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ThreadRef {
    /// Project (board) name.
    pub board: String,
    /// Project-local thread number.
    pub number: ThreadNumber,
}

impl ThreadRef {
    /// Reference to `board#number`.
    #[must_use]
    pub fn new(board: &str, number: ThreadNumber) -> Self {
        Self {
            board: board.to_owned(),
            number,
        }
    }

    /// Display form such as `slateyard#7`.
    #[must_use]
    pub fn label(&self) -> String {
        format!("{}#{}", self.board, self.number)
    }
}

/// A script package addressed by scope and name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ScriptKey {
    /// Owning project, or `None` for a workspace package.
    pub board: Option<String>,
    /// Package name without any `local:` prefix.
    pub name: String,
}

impl ScriptKey {
    /// Key of a package.
    #[must_use]
    pub fn of(package: &ScriptPackage) -> Self {
        Self {
            board: package.board.clone(),
            name: package.name.clone(),
        }
    }
}

/// What [`load_snapshot`] should read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapshotRequest {
    /// Thread whose detail should be loaded.
    pub thread: Option<ThreadRef>,
    /// Thread state the Overview lists, or `None` for every state.
    pub state: Option<ThreadState>,
    /// Projects the Overview lists threads of; empty lists every project.
    pub boards: Vec<String>,
}

/// Everything the views render, read from the daemon across every project in one pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiSnapshot {
    /// Every registered project.
    pub boards: Vec<Board>,
    /// Threads of the requested projects and state, most recently updated first.
    pub threads: Vec<FleetThread>,
    /// Threads matching the requested projects and state before the limit.
    pub thread_total: u64,
    /// Open threads of the requested projects (the Overview badge).
    pub open_total: u64,
    /// Thread state `threads` was read for, or `None` for every state.
    pub listed_state: Option<ThreadState>,
    /// Projects `threads` was read for; empty means every project.
    pub listed_boards: Vec<String>,
    /// Every active lease and its observed runner state.
    pub active: Vec<ActiveThreadStatus>,
    /// Items waiting on a human, across every project and the workspace.
    pub attention: Vec<AttentionItem>,
    /// Sessions of the local Latchrun service, empty when it is not running.
    pub latchrun_sessions: Vec<LatchrunSessionInfo>,
    /// Thread the detail belongs to.
    pub detail_ref: Option<ThreadRef>,
    /// Detail of the requested thread, when it exists.
    pub detail: Option<ThreadDetail>,
    /// Every published Lua package (workspace and project-local).
    pub scripts: Vec<ScriptPackage>,
    /// Every hook (workspace and project).
    pub hooks: Vec<Hook>,
    /// Most recent hook runs, newest first.
    pub hook_runs: Vec<HookRun>,
    /// Every schedule (workspace and project).
    pub schedules: Vec<Schedule>,
    /// Most recent schedule runs, newest first.
    pub schedule_runs: Vec<ScheduleRun>,
    /// Statistics of the requested projects, or `None` when the daemon could not report
    /// them (for example, an older daemon).
    pub stats: Option<WorkspaceStats>,
    /// Event cursor taken before any read, so no later event can be missed.
    pub cursor: EventSeq,
}

impl Default for UiSnapshot {
    fn default() -> Self {
        Self {
            boards: Vec::new(),
            threads: Vec::new(),
            thread_total: 0,
            open_total: 0,
            listed_state: None,
            listed_boards: Vec::new(),
            active: Vec::new(),
            attention: Vec::new(),
            latchrun_sessions: Vec::new(),
            detail_ref: None,
            detail: None,
            scripts: Vec::new(),
            hooks: Vec::new(),
            hook_runs: Vec::new(),
            schedules: Vec::new(),
            schedule_runs: Vec::new(),
            stats: None,
            cursor: EventSeq::new(0),
        }
    }
}

impl UiSnapshot {
    /// Recent runs of one hook, newest first.
    pub fn runs_for_hook<'a>(&'a self, hook: &'a HookId) -> impl Iterator<Item = &'a HookRun> {
        self.hook_runs
            .iter()
            .filter(move |run| &run.hook_id == hook)
    }

    /// Recent runs of one schedule, newest first.
    pub fn runs_for_schedule<'a>(
        &'a self,
        schedule: &'a ScheduleId,
    ) -> impl Iterator<Item = &'a ScheduleRun> {
        self.schedule_runs
            .iter()
            .filter(move |run| &run.schedule_id == schedule)
    }
}

/// Read a full cross-project snapshot from the daemon.
///
/// The cursor comes from a `ping` before any other read. Events that land during the load are
/// therefore after the cursor, and the next long poll reloads again instead of missing them.
/// Only the Overview's thread list and the statistics are narrowed (by the requested
/// projects, and the thread list by state before the limit); everything else is read for
/// every project and filtered at render time.
///
/// # Errors
/// Returns the first client error, except that a missing requested thread yields no detail
/// and unavailable statistics yield `None`.
pub fn load_snapshot(
    client: &SlateyardClient,
    request: &SnapshotRequest,
) -> Result<UiSnapshot, ClientError> {
    let cursor = client.ping()?.cursor;
    let boards = client.list_boards()?;
    let threads = client.list_fleet_threads(
        request.state,
        request.boards.clone(),
        Some(FLEET_THREAD_LIMIT),
    )?;
    let open_total = if request.state == Some(ThreadState::Open) {
        threads.total
    } else {
        client
            .list_fleet_threads(Some(ThreadState::Open), request.boards.clone(), Some(1))?
            .total
    };
    let status = client.status(None)?;
    let detail = match &request.thread {
        Some(target) => match client.get_thread(&target.board, target.number) {
            Ok(detail) => Some(detail),
            Err(error) if error.code() == ErrorCode::NotFound => None,
            Err(error) => return Err(error),
        },
        None => None,
    };
    let scripts = client.list_scripts(None)?;
    let hooks = client.list_hooks(None)?;
    let schedules = client.list_schedules(None, true)?;
    // Statistics are optional: an older daemon without them still serves every other view.
    let workspace = client
        .workspace_stats(&request.boards, Some(STATS_DAYS))
        .ok();
    Ok(UiSnapshot {
        boards,
        thread_total: threads.total,
        open_total,
        listed_state: request.state,
        listed_boards: request.boards.clone(),
        threads: threads.threads,
        active: status.active,
        attention: status.attention,
        latchrun_sessions: status.latchrun_sessions,
        detail_ref: detail.as_ref().and_then(|_| request.thread.clone()),
        detail,
        scripts,
        hooks: hooks.hooks,
        hook_runs: hooks.recent_runs,
        schedules: schedules.schedules,
        schedule_runs: schedules.recent_runs,
        stats: workspace,
        cursor,
    })
}

/// Live countdown of one lease at render time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Countdown {
    /// Remaining milliseconds now.
    pub remaining_ms: u64,
    /// Full bar width in milliseconds.
    pub total_ms: u64,
}

impl Countdown {
    /// Countdown for `lease`, drained by the time elapsed since `loaded_at`.
    #[must_use]
    pub fn of(lease: &LeaseSummary, loaded_at: Instant, now: Instant) -> Self {
        Self {
            remaining_ms: lease::remaining_ms(lease.remaining_ms, loaded_at, now),
            total_ms: lease::bar_total_ms(lease.remaining_ms),
        }
    }

    /// Bar fill percentage.
    #[must_use]
    pub fn percent(self) -> u64 {
        lease::progress_percent(self.remaining_ms, self.total_ms)
    }

    /// Urgency class.
    #[must_use]
    pub const fn urgency(self) -> lease::Urgency {
        lease::urgency(self.remaining_ms)
    }
}

/// One Overview thread row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadRow {
    /// Project name.
    pub board: String,
    /// Thread number.
    pub number: ThreadNumber,
    /// Title.
    pub title: String,
    /// Channel name.
    pub channel: String,
    /// Labels.
    pub labels: Vec<String>,
    /// Lifecycle state.
    pub state: ThreadState,
    /// Lease holder, when claimed.
    pub actor: Option<String>,
    /// Attempt branch, when a worktree is bound.
    pub branch: Option<String>,
    /// Live countdown, when claimed.
    pub countdown: Option<Countdown>,
    /// Runner of the lease's session, when one is bound.
    pub runner: Option<RunnerKind>,
    /// Session link (a T3 Code thread URL), when the runner provides one.
    pub link: Option<String>,
    /// Last update (UTC epoch milliseconds).
    pub updated_at_ms: i64,
}

/// A run of Overview thread rows under one subheader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadGroup {
    /// Project or channel name; `None` for the single ungrouped list.
    pub key: Option<String>,
    /// Subheader text (`alpha` or `#backend`); empty for the ungrouped list.
    pub label: String,
    /// Rows in daemon order (most recently updated first).
    pub rows: Vec<ThreadRow>,
}

/// Workspace pulse shown at the top of the Overview, scoped to the project chips.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KpiSummary {
    /// Active leases.
    pub active_leases: usize,
    /// Open threads, counted by the daemon.
    pub open_threads: usize,
    /// Open threads without an active lease.
    pub unclaimed_threads: usize,
    /// Items waiting on a human.
    pub attention: usize,
    /// Enabled, approved hooks plus schedules.
    pub automations_active: usize,
    /// Hooks plus schedules waiting for operator approval.
    pub pending_approvals: usize,
    /// Projects with an active lease (or, when known, an open thread).
    pub active_projects: usize,
    /// Registered projects within the chips.
    pub total_projects: usize,
    /// Whether `active_projects` also counts open threads, not only leases.
    pub projects_count_open_threads: bool,
}

/// Live indicators of one project chip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectIndicator {
    /// Project name.
    pub name: String,
    /// Whether the chip is selected.
    pub selected: bool,
    /// Active leases in the project (read for every project, whatever the chips).
    pub leases: usize,
    /// Open threads in the project, or `None` when the loaded thread list cannot tell
    /// (another state filter, another project selection, or a truncated list).
    pub open_threads: Option<usize>,
}

impl ProjectIndicator {
    /// Whether the chip shows its live dot.
    #[must_use]
    pub const fn live(&self) -> bool {
        self.leases > 0
    }

    /// Open-thread pill count, shown only when known and above zero.
    #[must_use]
    pub fn open_badge(&self) -> Option<usize> {
        self.open_threads.filter(|count| *count > 0)
    }
}

/// Fields of the Overview's inline new-thread composer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewThreadDraft {
    /// Target project.
    pub project: String,
    /// Thread title (required).
    pub title: String,
    /// Channel name; blank picks the project's default channel.
    pub channel: String,
    /// Comma-separated labels.
    pub labels: String,
}

/// A validated new-thread request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewThreadRequest {
    /// Target project.
    pub board: String,
    /// Channel name, or `None` for the project's default channel.
    pub channel: Option<String>,
    /// Thread title.
    pub title: String,
    /// Labels, trimmed and deduplicated in input order.
    pub labels: Vec<String>,
}

impl NewThreadDraft {
    /// Validate the draft.
    ///
    /// # Errors
    /// Returns a short message when the project or title is blank.
    pub fn request(&self) -> Result<NewThreadRequest, String> {
        let board = self.project.trim();
        if board.is_empty() {
            return Err("Pick a project.".to_owned());
        }
        let title = self.title.trim();
        if title.is_empty() {
            return Err("A title is required.".to_owned());
        }
        let channel = self.channel.trim().trim_start_matches('#').trim();
        Ok(NewThreadRequest {
            board: board.to_owned(),
            channel: (!channel.is_empty()).then(|| channel.to_owned()),
            title: title.to_owned(),
            labels: parse_labels(&self.labels),
        })
    }
}

/// Split comma-separated labels: trimmed, blanks dropped, duplicates removed in input order.
#[must_use]
pub fn parse_labels(input: &str) -> Vec<String> {
    let mut labels: Vec<String> = Vec::new();
    for label in input.split(',').map(str::trim) {
        if !label.is_empty() && !labels.iter().any(|known| known == label) {
            labels.push(label.to_owned());
        }
    }
    labels
}

/// Channel a new thread goes to when none is named: `general` when the project has it,
/// otherwise its oldest channel.
#[must_use]
pub fn default_channel(channels: &[Channel]) -> Option<String> {
    channels
        .iter()
        .find(|channel| channel.name == DEFAULT_CHANNEL)
        .or_else(|| channels.iter().min_by_key(|channel| channel.created_at_ms))
        .map(|channel| channel.name.clone())
}

/// Open a thread from the composer, resolving a blank channel to the project's default.
///
/// # Errors
/// Returns the first client error, or `NotFound` when the project has no channel.
pub fn open_new_thread(
    client: &SlateyardClient,
    request: &NewThreadRequest,
) -> Result<Thread, ClientError> {
    let channel = match &request.channel {
        Some(channel) => channel.clone(),
        None => default_channel(&client.list_channels(&request.board)?).ok_or_else(|| {
            ClientError::Api(ApiError::new(
                ErrorCode::NotFound,
                format!("project {} has no channel", request.board),
            ))
        })?,
    };
    client.create_thread(
        &request.board,
        &channel,
        &request.title,
        request.labels.clone(),
    )
}

/// The lifecycle action the Thread view offers for a thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadAction {
    /// Close an open thread as cancelled.
    Cancel,
    /// Open a done or cancelled thread again.
    Reopen,
}

impl ThreadAction {
    /// The action that fits a thread's lifecycle state.
    #[must_use]
    pub const fn for_state(state: ThreadState) -> Self {
        match state {
            ThreadState::Open => Self::Cancel,
            ThreadState::Done | ThreadState::Cancelled => Self::Reopen,
        }
    }

    /// Why the daemon would refuse this action on `thread` right now, or `None` when it can
    /// run. Only a live lease blocks a cancel.
    #[must_use]
    pub fn blocked(self, thread: &Thread) -> Option<String> {
        match self {
            Self::Cancel => thread.active_lease.as_ref().map(|lease| {
                format!(
                    "{} holds the lease; cancel once it is released or expires",
                    lease.actor
                )
            }),
            Self::Reopen => None,
        }
    }

    /// Button label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Cancel => "Cancel thread",
            Self::Reopen => "Reopen",
        }
    }

    /// Button label while the daemon call runs.
    #[must_use]
    pub const fn busy_label(self) -> &'static str {
        match self {
            Self::Cancel => "Cancelling…",
            Self::Reopen => "Reopening…",
        }
    }

    /// Button tooltip when the action can run.
    #[must_use]
    pub const fn hint(self) -> &'static str {
        match self {
            Self::Cancel => "Close this thread as cancelled; you can reopen it later",
            Self::Reopen => "Open this thread again so it can be claimed",
        }
    }

    /// Ask the daemon to apply the action to `target`.
    ///
    /// # Errors
    /// Returns the client error, such as `LeaseHeld` when an agent claimed the thread
    /// after the last snapshot.
    pub fn run(self, client: &SlateyardClient, target: &ThreadRef) -> Result<Thread, ClientError> {
        match self {
            Self::Cancel => client.cancel_thread(&target.board, target.number, None),
            Self::Reopen => client.reopen_thread(&target.board, target.number),
        }
    }

    /// Notice describing how the action on `target` ended.
    #[must_use]
    pub fn notice<E: fmt::Display>(self, target: &ThreadRef, result: &Result<Thread, E>) -> String {
        let label = target.label();
        match (self, result) {
            (Self::Cancel, Ok(_)) => format!("Cancelled {label}."),
            (Self::Reopen, Ok(_)) => format!("Reopened {label}."),
            (Self::Cancel, Err(error)) => format!("Cancelling {label} failed: {error}"),
            (Self::Reopen, Err(error)) => format!("Reopening {label} failed: {error}"),
        }
    }
}

/// One Sessions view row (also a card of the Overview live lease strip).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRow {
    /// Project name.
    pub board: String,
    /// Thread number.
    pub number: ThreadNumber,
    /// Thread title.
    pub title: String,
    /// Lease holder.
    pub actor: String,
    /// Worktree path, when provisioned.
    pub worktree: Option<String>,
    /// Attempt branch, when provisioned.
    pub branch: Option<String>,
    /// Runner kind (`none` when no session is bound).
    pub runner: RunnerKind,
    /// Whether a runner session is bound (and so attachable).
    pub has_session: bool,
    /// Runner session id (for tmux the session name, for T3 Code the thread id).
    pub session_id: Option<String>,
    /// Clickable session link (for T3 Code, the thread's app URL).
    pub link: Option<String>,
    /// Observed runner state.
    pub session_state: Option<SessionState>,
    /// Live countdown.
    pub countdown: Option<Countdown>,
    /// Last lines of the runner's terminal, read-only.
    pub preview: Option<String>,
}

/// Attach command fetched for a runner session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachPanel {
    /// Project name.
    pub board: String,
    /// Thread number.
    pub thread: ThreadNumber,
    /// Exact command spec.
    pub spec: AttachSpec,
    /// Copy-pasteable command line.
    pub command: String,
    /// Result of the last launch or copy action.
    pub message: Option<String>,
}

/// Most toasts shown at once; older ones drop off.
pub const MAX_TOASTS: usize = 3;

/// Identity of an attention item across snapshots.
#[must_use]
pub fn attention_key(item: &AttentionItem) -> String {
    format!(
        "{}|{}|{}|{}:{}|{}",
        item.kind,
        item.board.as_deref().unwrap_or(""),
        item.thread
            .map(|number| number.to_string())
            .unwrap_or_default(),
        item.target_kind.as_deref().unwrap_or(""),
        item.target_name.as_deref().unwrap_or(""),
        item.created_at_ms
    )
}

/// A floating notice for a question or approval request that arrived while the app was open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    /// [`attention_key`] of the item.
    pub key: String,
    /// The attention item.
    pub item: AttentionItem,
    /// Title and body.
    pub notice: DesktopNotice,
}

impl Toast {
    /// Whether the toast offers Approve (else Respond).
    #[must_use]
    pub fn is_approval(&self) -> bool {
        self.item.kind == "approval_pending"
    }
}

/// One-click decisions offered under every question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reaction {
    /// The asker may proceed as proposed.
    Approved,
    /// The asker may not proceed as proposed.
    NotApproved,
    /// Carry on.
    GoAhead,
    /// Wait for further instructions.
    Hold,
}

impl Reaction {
    /// Reactions in display order.
    pub const ALL: [Self; 4] = [Self::Approved, Self::NotApproved, Self::GoAhead, Self::Hold];

    /// Button label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Approved => "👍 Approved",
            Self::NotApproved => "👎 Not approved",
            Self::GoAhead => "✅ Go ahead",
            Self::Hold => "⏸ Hold",
        }
    }

    /// Stable `reaction` value of the posted note.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::NotApproved => "not_approved",
            Self::GoAhead => "go_ahead",
            Self::Hold => "hold",
        }
    }

    /// Note text posted for the reaction.
    #[must_use]
    pub const fn text(self) -> &'static str {
        match self {
            Self::Approved => "Approved.",
            Self::NotApproved => "Not approved.",
            Self::GoAhead => "Go ahead.",
            Self::Hold => "Hold for now; wait for further instructions.",
        }
    }
}

/// How a human answers a question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplyAction {
    /// One of the question's own `choices`.
    Choice(String),
    /// One of the standard [`Reaction`]s.
    Reaction(Reaction),
    /// Free text.
    Custom(String),
}

/// A validated reply: the `note` card to post and the message to forward to a waiting T3
/// Code agent, if one holds the thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickReply {
    /// Project name.
    pub board: String,
    /// Thread number.
    pub thread: ThreadNumber,
    /// `note` card body (`text`, plus `to` and `reaction` when known).
    pub data: Value,
    /// Message for the thread's T3 Code session, when one is running.
    pub forward: Option<String>,
}

/// The Quick-Respond popup for one question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RespondPopup {
    /// Project name.
    pub board: String,
    /// Thread number.
    pub thread: ThreadNumber,
    /// Who asked.
    pub actor: Option<String>,
    /// Question summary.
    pub summary: String,
    /// The asker's own choices.
    pub choices: Vec<String>,
    /// Custom reply text.
    pub draft: String,
    /// Whether a reply is being posted.
    pub sending: bool,
    /// Last posting error.
    pub error: Option<String>,
}

impl RespondPopup {
    /// Scope badge text, such as `api#12`.
    #[must_use]
    pub fn label(&self) -> String {
        format!("{}#{}", self.board, self.thread)
    }
}

/// Complete UI state: the latest snapshot plus local navigation choices.
#[derive(Debug, Clone)]
pub struct UiState {
    /// Latest applied snapshot.
    pub snapshot: UiSnapshot,
    /// Local instant the snapshot was applied; countdowns drain from here.
    pub loaded_at: Instant,
    /// Connection state.
    pub connection: Connection,
    /// Active tab.
    pub tab: Tab,
    /// Projects the views are narrowed to. Empty means every project.
    pub project_filter: BTreeSet<String>,
    /// Free-text search across threads, activity, sessions, attention, and automations.
    pub search_query: String,
    /// Thread open in the Thread view.
    pub selected_thread: Option<ThreadRef>,
    /// Lifecycle filter on the Overview.
    pub state_filter: StateFilter,
    /// Lease filter on the Overview thread list.
    pub claim_filter: ClaimFilter,
    /// Grouping of the Overview thread list.
    pub group_by: GroupBy,
    /// Category filter on the Overview activity feed.
    pub activity_filter: ActivityFilter,
    /// Whether the Overview's inline new-thread composer is open.
    pub composer_open: bool,
    /// Live activity feed with its own event cursor.
    pub activity: ActivityFeed,
    /// Package inspected in the Automations view.
    pub selected_script: Option<ScriptKey>,
    /// Loaded revision of the inspected package.
    pub script_detail: Option<ScriptDetail>,
    /// Result of the last Preview or Run in the Automations view.
    pub preview_result: Option<AutomationPreview>,
    /// Attach command panel in the Sessions view.
    pub attach: Option<AttachPanel>,
    /// Transient action error or confirmation.
    pub notice: Option<String>,
    /// Whether new questions and approval requests raise OS desktop notifications.
    pub notifications_enabled: bool,
    /// Floating notices for questions and approvals that arrived while the app was open.
    pub toasts: Vec<Toast>,
    /// Open Quick-Respond popup.
    pub respond: Option<RespondPopup>,
    /// The inspector's Run function form.
    pub run_form: RunForm,
    /// Attention keys of the last applied snapshot; `None` before the first one.
    seen_attention: Option<BTreeSet<String>>,
    /// Desktop notifications waiting to be fired.
    desktop_queue: Vec<DesktopNotice>,
    generation: u64,
}

impl UiState {
    /// Fresh state before the first snapshot. `initial_project` only preselects a chip.
    #[must_use]
    pub fn new(initial_project: Option<String>, now: Instant) -> Self {
        Self {
            snapshot: UiSnapshot::default(),
            loaded_at: now,
            connection: Connection::Connecting,
            tab: Tab::Overview,
            activity: ActivityFeed {
                scope: initial_project.clone(),
                ..ActivityFeed::default()
            },
            project_filter: initial_project.into_iter().collect(),
            search_query: String::new(),
            selected_thread: None,
            state_filter: StateFilter::Open,
            claim_filter: ClaimFilter::All,
            group_by: GroupBy::Recent,
            activity_filter: ActivityFilter::All,
            composer_open: false,
            selected_script: None,
            script_detail: None,
            preview_result: None,
            attach: None,
            notice: None,
            notifications_enabled: true,
            toasts: Vec::new(),
            respond: None,
            run_form: RunForm::default(),
            seen_attention: None,
            desktop_queue: Vec::new(),
            generation: 0,
        }
    }

    /// What the next snapshot load should read.
    #[must_use]
    pub fn snapshot_request(&self) -> SnapshotRequest {
        SnapshotRequest {
            thread: self.selected_thread.clone(),
            state: self.state_filter.as_thread_state(),
            boards: self.project_filter.iter().cloned().collect(),
        }
    }

    /// Project the activity feed reads: the one selected project, else every project.
    #[must_use]
    pub fn activity_scope(&self) -> Option<String> {
        match self.project_filter.len() {
            1 => self.project_filter.iter().next().cloned(),
            _ => None,
        }
    }

    /// Cursor the next long poll waits from: the older of the snapshot cursor and the
    /// activity feed's cursor. When a feed drain failed, events after the feed cursor wake
    /// the poll at once, so the feed retries instead of stalling until the next new event.
    #[must_use]
    pub fn wait_cursor(&self) -> EventSeq {
        self.activity
            .feed_cursor
            .map_or(self.snapshot.cursor, |feed| feed.min(self.snapshot.cursor))
    }

    /// Change the Overview's state filter. Returns whether it changed (and so whether the
    /// snapshot should be reloaded).
    pub fn set_state_filter(&mut self, filter: StateFilter) -> bool {
        let changed = self.state_filter != filter;
        self.state_filter = filter;
        changed
    }

    /// Point the activity feed at the current project selection.
    fn sync_activity_scope(&mut self) {
        let scope = self.activity_scope();
        self.activity.set_scope(scope);
    }

    /// Start a refresh and return its generation. Only the newest refresh may apply.
    pub const fn begin_refresh(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    /// Apply a loaded snapshot if it belongs to the newest refresh. Returns whether it applied.
    pub fn apply_snapshot(&mut self, generation: u64, snapshot: UiSnapshot, now: Instant) -> bool {
        if generation != self.generation {
            return false;
        }
        // A chip for a project that no longer exists would hide everything.
        if !snapshot.boards.is_empty() {
            self.project_filter
                .retain(|name| snapshot.boards.iter().any(|board| &board.name == name));
            self.sync_activity_scope();
        }
        if let Some(key) = &self.selected_script
            && !snapshot
                .scripts
                .iter()
                .any(|known| &ScriptKey::of(known) == key)
        {
            self.selected_script = None;
            self.script_detail = None;
        }
        self.track_attention(&snapshot.attention);
        self.snapshot = snapshot;
        self.loaded_at = now;
        self.connection = Connection::Connected;
        true
    }

    /// Raise toasts (and queue desktop notifications) for questions and approval requests
    /// that were not in the previous snapshot. The first snapshot only seeds what was seen,
    /// so opening the app never replays old items. Toasts whose item went away (answered or
    /// approved elsewhere) close, and at most [`MAX_TOASTS`] stay, newest last.
    fn track_attention(&mut self, attention: &[AttentionItem]) {
        let current: BTreeSet<String> = attention.iter().map(attention_key).collect();
        if let Some(seen) = &self.seen_attention {
            for item in attention {
                let key = attention_key(item);
                if seen.contains(&key) {
                    continue;
                }
                let Some(notice) = notify::notice_for(item) else {
                    continue;
                };
                if self.notifications_enabled {
                    self.desktop_queue.push(notice.clone());
                }
                self.toasts.push(Toast {
                    key,
                    item: item.clone(),
                    notice,
                });
            }
        }
        self.toasts.retain(|toast| current.contains(&toast.key));
        let excess = self.toasts.len().saturating_sub(MAX_TOASTS);
        self.toasts.drain(..excess);
        self.seen_attention = Some(current);
    }

    /// Desktop notifications to fire now (emptied by the call).
    pub fn take_desktop_notices(&mut self) -> Vec<DesktopNotice> {
        std::mem::take(&mut self.desktop_queue)
    }

    /// Turn desktop notifications on or off. Turning them off drops queued ones.
    pub fn set_notifications(&mut self, enabled: bool) {
        self.notifications_enabled = enabled;
        if !enabled {
            self.desktop_queue.clear();
        }
    }

    /// Close one toast.
    pub fn dismiss_toast(&mut self, key: &str) {
        self.toasts.retain(|toast| toast.key != key);
    }

    /// Open the Quick-Respond popup for a question that belongs to a thread. Returns whether
    /// it opened. Closes the item's toast.
    pub fn open_respond(&mut self, item: &AttentionItem) -> bool {
        let (Some(board), Some(thread)) = (item.board.clone(), item.thread) else {
            return false;
        };
        self.dismiss_toast(&attention_key(item));
        self.respond = Some(RespondPopup {
            board,
            thread,
            actor: item.actor.clone(),
            summary: item.summary.clone(),
            choices: item.choices.clone().unwrap_or_default(),
            draft: String::new(),
            sending: false,
            error: None,
        });
        true
    }

    /// Whether a T3 Code session holds the thread's lease (and so can take a forwarded reply).
    #[must_use]
    pub fn has_t3_session(&self, board: &str, thread: ThreadNumber) -> bool {
        self.snapshot.active.iter().any(|active| {
            active.board == board
                && active.thread.number == thread
                && active
                    .thread
                    .active_lease
                    .as_ref()
                    .and_then(|lease| lease.session.as_ref())
                    .is_some_and(|session| session.kind == RunnerKind::T3)
        })
    }

    /// Build the `note` reply to a question on `board#thread` asked by `to`.
    ///
    /// # Errors
    /// Returns a short message when a custom reply or choice is blank.
    pub fn quick_reply(
        &self,
        board: &str,
        thread: ThreadNumber,
        to: Option<&str>,
        action: &ReplyAction,
    ) -> Result<QuickReply, String> {
        let (text, reaction) = match action {
            ReplyAction::Choice(choice) => (choice.trim().to_owned(), Some(choice.trim())),
            ReplyAction::Reaction(reaction) => (reaction.text().to_owned(), Some(reaction.key())),
            ReplyAction::Custom(text) => (text.trim().to_owned(), None),
        };
        if text.is_empty() {
            return Err("Write a reply first.".to_owned());
        }
        let mut data = Map::new();
        data.insert("text".to_owned(), Value::String(text.clone()));
        if let Some(to) = to.map(str::trim).filter(|to| !to.is_empty()) {
            data.insert("to".to_owned(), Value::String(to.to_owned()));
        }
        if let Some(reaction) = reaction {
            data.insert("reaction".to_owned(), Value::String(reaction.to_owned()));
        }
        let forward = self
            .has_t3_session(board, thread)
            .then(|| format!("Reply on Slateyard thread {board}#{thread}: {text}"));
        Ok(QuickReply {
            board: board.to_owned(),
            thread,
            data: Value::Object(data),
            forward,
        })
    }

    /// Statistics of the selected projects, once loaded.
    #[must_use]
    pub const fn stats(&self) -> Option<&WorkspaceStats> {
        self.snapshot.stats.as_ref()
    }

    /// Record a failed refresh if it belongs to the newest refresh. Returns whether it applied.
    pub fn apply_refresh_error(&mut self, generation: u64, message: String) -> bool {
        if generation != self.generation {
            return false;
        }
        self.connection = Connection::Failed(message);
        true
    }

    /// Record a connection failure from the event loop.
    pub fn set_disconnected(&mut self, message: String) {
        self.connection = Connection::Failed(message);
    }

    /// Toggle one project chip.
    pub fn toggle_project(&mut self, name: &str) {
        if !self.project_filter.remove(name) {
            self.project_filter.insert(name.to_owned());
        }
        self.sync_activity_scope();
    }

    /// Select the `All projects` chip.
    pub fn clear_project_filter(&mut self) {
        self.project_filter.clear();
        self.sync_activity_scope();
    }

    /// Whether a project passes the chip filter.
    #[must_use]
    pub fn project_visible(&self, board: &str) -> bool {
        self.project_filter.is_empty() || self.project_filter.contains(board)
    }

    /// Whether an item scoped to `board` passes the chip filter. Workspace items (`None`)
    /// concern every project, so they always pass.
    #[must_use]
    pub fn scope_visible(&self, board: Option<&str>) -> bool {
        board.is_none_or(|name| self.project_visible(name))
    }

    /// Whether the search query matches any of `fields`.
    #[must_use]
    pub fn search_matches(&self, fields: &[&str]) -> bool {
        format::matches_query(&self.search_query, fields)
    }

    /// Project used as the context of a Preview or Run: the first selected chip, else the
    /// first project.
    #[must_use]
    pub fn context_project(&self) -> Option<String> {
        self.project_filter
            .iter()
            .next()
            .cloned()
            .or_else(|| self.snapshot.boards.first().map(|board| board.name.clone()))
    }

    /// Open a thread in the Thread view. Never changes the project chips.
    pub fn open_thread(&mut self, board: &str, number: ThreadNumber) {
        self.selected_thread = Some(ThreadRef::new(board, number));
        self.tab = Tab::Thread;
        self.notice = None;
    }

    /// Detail of the selected thread, once the snapshot for it has loaded.
    #[must_use]
    pub fn selected_detail(&self) -> Option<&ThreadDetail> {
        let selected = self.selected_thread.as_ref()?;
        if self.snapshot.detail_ref.as_ref() != Some(selected) {
            return None;
        }
        self.snapshot.detail.as_ref()
    }

    /// Threads passing the project, state, claim, and search filters, in daemon order.
    #[must_use]
    pub fn visible_threads(&self) -> Vec<&FleetThread> {
        self.snapshot
            .threads
            .iter()
            .filter(|item| self.project_visible(&item.board))
            .filter(|item| self.state_filter.matches(item.thread.state))
            .filter(|item| {
                self.claim_filter
                    .matches(item.thread.active_lease.is_some())
            })
            .filter(|item| self.thread_matches_search(item))
            .collect()
    }

    fn thread_matches_search(&self, item: &FleetThread) -> bool {
        let number = format!("#{}", item.thread.number);
        let reference = format!("{}#{}", item.board, item.thread.number);
        let actor = item
            .thread
            .active_lease
            .as_ref()
            .map_or("", |lease| lease.actor.as_str());
        let mut fields = vec![
            item.board.as_str(),
            item.thread.title.as_str(),
            item.thread.channel_name.as_str(),
            number.as_str(),
            reference.as_str(),
            actor,
        ];
        fields.extend(item.thread.labels.iter().map(String::as_str));
        self.search_matches(&fields)
    }

    /// Live countdown for a lease at `now`.
    #[must_use]
    pub fn countdown(&self, lease: &LeaseSummary, now: Instant) -> Countdown {
        Countdown::of(lease, self.loaded_at, now)
    }

    /// Overview thread rows at `now`.
    #[must_use]
    pub fn thread_rows(&self, now: Instant) -> Vec<ThreadRow> {
        self.visible_threads()
            .into_iter()
            .map(|item| {
                let thread = &item.thread;
                let lease = thread.active_lease.as_ref();
                let session = lease.and_then(|lease| lease.session.as_ref());
                ThreadRow {
                    board: item.board.clone(),
                    number: thread.number,
                    title: thread.title.clone(),
                    channel: thread.channel_name.clone(),
                    labels: thread.labels.clone(),
                    state: thread.state,
                    actor: lease.map(|lease| lease.actor.clone()),
                    branch: lease
                        .and_then(|lease| lease.worktree.as_ref())
                        .map(|worktree| worktree.branch.clone()),
                    countdown: lease.map(|lease| self.countdown(lease, now)),
                    runner: session.map(|session| session.kind),
                    link: session.and_then(|session| session.link.clone()),
                    updated_at_ms: thread.updated_at_ms,
                }
            })
            .collect()
    }

    /// Overview rows at `now`, grouped by [`Self::group_by`].
    ///
    /// Groups come most recently updated first, ties broken by name, so the order is
    /// deterministic. Rows keep daemon order inside each group.
    #[must_use]
    pub fn thread_groups(&self, now: Instant) -> Vec<ThreadGroup> {
        let rows = self.thread_rows(now);
        let key_of: fn(&ThreadRow) -> &str = match self.group_by {
            GroupBy::Recent => {
                return vec![ThreadGroup {
                    key: None,
                    label: String::new(),
                    rows,
                }];
            }
            GroupBy::Project => |row| row.board.as_str(),
            GroupBy::Channel => |row| row.channel.as_str(),
        };
        let mut grouped: BTreeMap<String, Vec<ThreadRow>> = BTreeMap::new();
        for row in rows {
            grouped
                .entry(key_of(&row).to_owned())
                .or_default()
                .push(row);
        }
        let mut groups: Vec<(i64, ThreadGroup)> = grouped
            .into_iter()
            .map(|(key, rows)| {
                let newest = rows
                    .iter()
                    .map(|row| row.updated_at_ms)
                    .max()
                    .unwrap_or(i64::MIN);
                let label = match self.group_by {
                    GroupBy::Channel => format!("#{key}"),
                    GroupBy::Recent | GroupBy::Project => key.clone(),
                };
                (
                    newest,
                    ThreadGroup {
                        key: Some(key),
                        label,
                        rows,
                    },
                )
            })
            .collect();
        groups.sort_by(|(left_newest, left), (right_newest, right)| {
            right_newest
                .cmp(left_newest)
                .then_with(|| left.key.cmp(&right.key))
        });
        groups.into_iter().map(|(_, group)| group).collect()
    }

    /// Whether the loaded thread list covers `board`.
    fn board_listed(&self, board: &str) -> bool {
        self.snapshot.listed_boards.is_empty()
            || self.snapshot.listed_boards.iter().any(|name| name == board)
    }

    /// Open threads per project, counted from the loaded thread list, or `None` when that
    /// list cannot tell: it was read for done or cancelled threads only, or the daemon's
    /// limit cut it. Projects outside the loaded selection are absent, not zero.
    #[must_use]
    pub fn project_open_counts(&self) -> Option<BTreeMap<String, usize>> {
        if self
            .snapshot
            .listed_state
            .is_some_and(|state| state != ThreadState::Open)
        {
            return None;
        }
        let loaded = u64::try_from(self.snapshot.threads.len()).unwrap_or(u64::MAX);
        if loaded < self.snapshot.thread_total {
            return None;
        }
        let mut counts: BTreeMap<String, usize> = self
            .snapshot
            .boards
            .iter()
            .filter(|board| self.board_listed(&board.name))
            .map(|board| (board.name.clone(), 0))
            .collect();
        for item in &self.snapshot.threads {
            if item.thread.state == ThreadState::Open {
                let count = counts.entry(item.board.clone()).or_insert(0);
                *count = count.saturating_add(1);
            }
        }
        Some(counts)
    }

    /// Active leases per project, read for every project whatever the chips.
    fn project_lease_counts(&self) -> BTreeMap<&str, usize> {
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for active in &self.snapshot.active {
            let count = counts.entry(active.board.as_str()).or_insert(0);
            *count = count.saturating_add(1);
        }
        counts
    }

    /// Project chips with their live lease dot and open-thread count.
    #[must_use]
    pub fn project_indicators(&self) -> Vec<ProjectIndicator> {
        let leases = self.project_lease_counts();
        let open = self.project_open_counts();
        self.snapshot
            .boards
            .iter()
            .map(|board| ProjectIndicator {
                name: board.name.clone(),
                selected: self.project_filter.contains(&board.name),
                leases: leases.get(board.name.as_str()).copied().unwrap_or(0),
                open_threads: open
                    .as_ref()
                    .and_then(|counts| counts.get(&board.name).copied()),
            })
            .collect()
    }

    /// Workspace pulse for the Overview, scoped to the project chips (not the search).
    #[must_use]
    pub fn kpi_summary(&self) -> KpiSummary {
        let active_leases = self
            .snapshot
            .active
            .iter()
            .filter(|active| self.project_visible(&active.board))
            .count();
        let open_leases = self
            .snapshot
            .active
            .iter()
            .filter(|active| self.project_visible(&active.board))
            .filter(|active| active.thread.state == ThreadState::Open)
            .count();
        let open_threads = self.open_thread_count();
        let attention = self
            .snapshot
            .attention
            .iter()
            .filter(|item| self.scope_visible(item.board.as_deref()))
            .count();
        let live_hooks = self
            .snapshot
            .hooks
            .iter()
            .filter(|hook| self.scope_visible(hook.board.as_deref()))
            .filter(|hook| hook.enabled && hook.approval_status != APPROVAL_PENDING)
            .count();
        let live_schedules = self
            .snapshot
            .schedules
            .iter()
            .filter(|schedule| self.scope_visible(schedule.board.as_deref()))
            .filter(|schedule| schedule.enabled && schedule.approval_status != APPROVAL_PENDING)
            .count();
        let open = self.project_open_counts();
        let indicators = self.project_indicators();
        let in_scope = || {
            indicators
                .iter()
                .filter(|indicator| self.project_visible(&indicator.name))
        };
        let active_projects = in_scope()
            .filter(|indicator| indicator.live() || indicator.open_badge().is_some())
            .count();
        KpiSummary {
            active_leases,
            open_threads,
            unclaimed_threads: open_threads.saturating_sub(open_leases),
            attention,
            automations_active: live_hooks.saturating_add(live_schedules),
            pending_approvals: self.pending_approval_count(),
            active_projects,
            total_projects: in_scope().count(),
            projects_count_open_threads: open.is_some(),
        }
    }

    /// Project the new-thread composer starts on: the one selected chip, else the first
    /// registered project.
    #[must_use]
    pub fn default_new_thread_project(&self) -> Option<String> {
        match self.project_filter.len() {
            1 => self.project_filter.iter().next().cloned(),
            _ => self.snapshot.boards.first().map(|board| board.name.clone()),
        }
    }

    /// Change the Overview's claim filter (local; no reload needed).
    pub const fn set_claim_filter(&mut self, filter: ClaimFilter) {
        self.claim_filter = filter;
    }

    /// Change the Overview's grouping (local; no reload needed).
    pub const fn set_group_by(&mut self, group_by: GroupBy) {
        self.group_by = group_by;
    }

    /// Change the activity feed's category filter (local; no reload needed).
    pub const fn set_activity_filter(&mut self, filter: ActivityFilter) {
        self.activity_filter = filter;
    }

    /// Active leases passing the project and search filters.
    fn visible_active(&self) -> impl Iterator<Item = &ActiveThreadStatus> {
        self.snapshot.active.iter().filter(|active| {
            let number = format!("#{}", active.thread.number);
            let actor = active
                .thread
                .active_lease
                .as_ref()
                .map_or("", |lease| lease.actor.as_str());
            self.project_visible(&active.board)
                && self.search_matches(&[
                    active.board.as_str(),
                    active.thread.title.as_str(),
                    number.as_str(),
                    actor,
                ])
        })
    }

    /// Sessions view rows (every active lease across matching projects) at `now`.
    #[must_use]
    pub fn session_rows(&self, now: Instant) -> Vec<SessionRow> {
        self.visible_active()
            .map(|active| {
                let lease = active.thread.active_lease.as_ref();
                let session = lease.and_then(|lease| lease.session.as_ref());
                let worktree = lease.and_then(|lease| lease.worktree.as_ref());
                SessionRow {
                    board: active.board.clone(),
                    number: active.thread.number,
                    title: active.thread.title.clone(),
                    actor: lease.map(|lease| lease.actor.clone()).unwrap_or_default(),
                    worktree: worktree.map(|worktree| worktree.path.clone()),
                    branch: worktree.map(|worktree| worktree.branch.clone()),
                    runner: session.map_or(RunnerKind::None, |session| session.kind),
                    has_session: session.is_some(),
                    session_id: session.map(|session| session.session_id.clone()),
                    link: session.and_then(|session| session.link.clone()),
                    session_state: active.session_state.clone(),
                    countdown: lease.map(|lease| self.countdown(lease, now)),
                    preview: active
                        .session_preview
                        .clone()
                        .filter(|preview| !preview.trim().is_empty()),
                }
            })
            .collect()
    }

    /// Latchrun sessions for the Sessions view.
    #[must_use]
    pub fn latchrun_sessions(&self) -> &[LatchrunSessionInfo] {
        &self.snapshot.latchrun_sessions
    }

    /// Activity events passing the project, category, and search filters, newest first.
    /// Workspace events (no project) always pass the project filter.
    #[must_use]
    pub fn visible_activity(&self) -> Vec<&FleetEvent> {
        self.activity
            .events
            .iter()
            .filter(|event| self.scope_visible(event.board.as_deref()))
            .filter(|event| self.activity_filter.matches(&event.event.kind))
            .filter(|event| {
                let summary = format::event_summary(event);
                let number = event
                    .event
                    .thread_number
                    .map(|number| format!("#{number}"))
                    .unwrap_or_default();
                self.search_matches(&[
                    event.board.as_deref().unwrap_or("workspace"),
                    event.event.kind.as_str(),
                    event.event.actor.as_str(),
                    event.event.channel_name.as_deref().unwrap_or(""),
                    number.as_str(),
                    summary.as_str(),
                ])
            })
            .collect()
    }

    /// Attention items passing the project and search filters. Workspace items always pass
    /// the project filter.
    #[must_use]
    pub fn visible_attention(&self) -> Vec<&AttentionItem> {
        self.snapshot
            .attention
            .iter()
            .filter(|item| self.scope_visible(item.board.as_deref()))
            .filter(|item| {
                self.search_matches(&[
                    item.board.as_deref().unwrap_or("workspace"),
                    item.kind.as_str(),
                    item.summary.as_str(),
                ])
            })
            .collect()
    }

    /// Hooks passing the project and search filters.
    #[must_use]
    pub fn visible_hooks(&self) -> Vec<&Hook> {
        self.snapshot
            .hooks
            .iter()
            .filter(|hook| self.scope_visible(hook.board.as_deref()))
            .filter(|hook| {
                self.search_matches(&[
                    hook.board.as_deref().unwrap_or("workspace"),
                    hook.name.as_str(),
                    hook.script_name.as_str(),
                    hook.event_kind.as_str(),
                    hook.approval_status.as_str(),
                ])
            })
            .collect()
    }

    /// Schedules passing the project and search filters.
    #[must_use]
    pub fn visible_schedules(&self) -> Vec<&Schedule> {
        self.snapshot
            .schedules
            .iter()
            .filter(|schedule| self.scope_visible(schedule.board.as_deref()))
            .filter(|schedule| {
                self.search_matches(&[
                    schedule.board.as_deref().unwrap_or("workspace"),
                    schedule.name.as_str(),
                    schedule.script_name.as_deref().unwrap_or(""),
                    schedule.mode.as_str(),
                    schedule.approval_status.as_str(),
                ])
            })
            .collect()
    }

    /// Script packages passing the project and search filters: workspace packages first
    /// (built-in `std.*` ahead of the rest), then project-local ones.
    #[must_use]
    pub fn visible_scripts(&self) -> Vec<&ScriptPackage> {
        let mut scripts: Vec<&ScriptPackage> = self
            .snapshot
            .scripts
            .iter()
            .filter(|package| self.scope_visible(package.board.as_deref()))
            .filter(|package| {
                let address = package.address();
                self.search_matches(&[
                    package.board.as_deref().unwrap_or("workspace"),
                    address.as_str(),
                ])
            })
            .collect();
        scripts.sort_by_key(|package| {
            (
                package.board.is_some(),
                !package.name.starts_with(STD_SCRIPT_PREFIX),
                package.board.clone(),
                package.name.clone(),
            )
        });
        scripts
    }

    /// Starter catalog cards. Status considers every registration, whatever the filter.
    #[must_use]
    pub fn starter_cards(&self) -> Vec<StarterCard> {
        automations::starter_cards(&self.snapshot.hooks, &self.snapshot.schedules)
            .into_iter()
            .filter(|card| {
                self.search_matches(&[
                    card.starter.name,
                    card.starter.title,
                    card.starter.description,
                ])
            })
            .collect()
    }

    /// Hooks and schedules waiting for an operator, within the project filter.
    #[must_use]
    pub fn pending_approval_count(&self) -> usize {
        let hooks = self
            .snapshot
            .hooks
            .iter()
            .filter(|hook| self.scope_visible(hook.board.as_deref()))
            .filter(|hook| hook.approval_status == APPROVAL_PENDING)
            .count();
        let schedules = self
            .snapshot
            .schedules
            .iter()
            .filter(|schedule| self.scope_visible(schedule.board.as_deref()))
            .filter(|schedule| schedule.approval_status == APPROVAL_PENDING)
            .count();
        hooks.saturating_add(schedules)
    }

    /// Visible attention items of kind `approval_pending`.
    #[must_use]
    pub fn approval_attention_count(&self) -> usize {
        self.visible_attention()
            .iter()
            .filter(|item| item.kind == "approval_pending")
            .count()
    }

    /// Open threads within the project filter (the Overview badge), counted by the daemon
    /// whatever the state filter.
    #[must_use]
    pub fn open_thread_count(&self) -> usize {
        usize::try_from(self.snapshot.open_total).unwrap_or(usize::MAX)
    }

    /// Threads matching the Overview filters on the daemon, before its limit.
    #[must_use]
    pub const fn thread_total(&self) -> u64 {
        self.snapshot.thread_total
    }

    /// Badge count for a tab, if the tab shows one.
    #[must_use]
    pub fn tab_badge(&self, tab: Tab) -> Option<usize> {
        match tab {
            Tab::Overview => Some(self.open_thread_count()),
            Tab::Thread | Tab::Stats => None,
            Tab::Attention => Some(self.visible_attention().len()),
            Tab::Sessions => Some(self.visible_active().count()),
            Tab::Automations => Some(self.pending_approval_count()),
        }
    }

    /// Navigation label of a tab, such as `Thread slateyard#7`.
    #[must_use]
    pub fn tab_label(&self, tab: Tab) -> String {
        match (tab, &self.selected_thread) {
            (Tab::Thread, Some(selected)) => format!("Thread {}", selected.label()),
            _ => tab.label().to_owned(),
        }
    }

    /// Header connection text, such as `Connected · seq #42`.
    #[must_use]
    pub fn connection_label(&self) -> String {
        match &self.connection {
            Connection::Connecting => "Connecting…".to_owned(),
            Connection::Connected => format!("Connected · seq #{}", self.snapshot.cursor),
            Connection::Failed(_) => "Disconnected".to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_filter_matches() {
        assert!(StateFilter::Open.matches(ThreadState::Open));
        assert!(!StateFilter::Open.matches(ThreadState::Done));
        assert!(StateFilter::All.matches(ThreadState::Cancelled));
        assert!(StateFilter::Cancelled.matches(ThreadState::Cancelled));
    }

    #[test]
    fn open_threads_cancel_and_closed_threads_reopen() {
        for (state, action, label) in [
            (ThreadState::Open, ThreadAction::Cancel, "Cancel thread"),
            (ThreadState::Done, ThreadAction::Reopen, "Reopen"),
            (ThreadState::Cancelled, ThreadAction::Reopen, "Reopen"),
        ] {
            assert_eq!(ThreadAction::for_state(state), action, "{state:?}");
            assert_eq!(action.label(), label);
        }
    }

    #[test]
    fn stale_refreshes_are_discarded() {
        let now = Instant::now();
        let mut state = UiState::new(None, now);
        let first = state.begin_refresh();
        let second = state.begin_refresh();
        assert!(!state.apply_snapshot(first, UiSnapshot::default(), now));
        assert!(!state.apply_refresh_error(first, "old".to_owned()));
        assert_eq!(state.connection, Connection::Connecting);
        assert!(state.apply_snapshot(second, UiSnapshot::default(), now));
        assert_eq!(state.connection, Connection::Connected);
        assert_eq!(state.connection_label(), "Connected · seq #0");
    }

    #[test]
    fn project_chips_toggle_and_clear() {
        let mut state = UiState::new(Some("alpha".to_owned()), Instant::now());
        assert_eq!(state.activity_scope(), Some("alpha".to_owned()));
        assert!(state.project_visible("alpha"));
        assert!(!state.project_visible("beta"));
        assert!(state.scope_visible(None));
        state.toggle_project("beta");
        assert!(state.project_visible("beta"));
        assert_eq!(state.activity_scope(), None);
        state.toggle_project("alpha");
        assert!(!state.project_visible("alpha"));
        state.clear_project_filter();
        assert!(state.project_visible("gamma"));
    }
}
