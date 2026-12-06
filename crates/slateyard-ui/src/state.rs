//! Display-independent UI state: daemon snapshots, selection, filters, and view rows.
//!
//! [`load_snapshot`] reads everything the five views need in one pass. [`UiState`] keeps the
//! latest snapshot plus purely local choices (selected board, tab, thread, filters). Lease
//! countdowns derive from the snapshot's `remaining_ms` and the instant it loaded, so a single
//! shared tick animates every bar without asking the daemon again.

use std::time::Instant;

use slateyard_api::{ActiveThreadStatus, AttentionItem};
use slateyard_client::{ClientError, ScriptDetail, SlateyardClient, ThreadDetail, ThreadFilter};
use slateyard_model::{
    AttachSpec, Board, Channel, ErrorCode, EventSeq, Hook, HookId, HookRun, LatchrunSessionInfo,
    LeaseSummary, RunnerKind, ScriptPackage, SessionState, Thread, ThreadNumber, ThreadState,
};

use crate::lease;

/// Primary navigation tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tab {
    /// Threads by channel with lease countdowns.
    #[default]
    Board,
    /// One thread's timeline and reply box.
    Thread,
    /// Items waiting on a human.
    Attention,
    /// Active worktrees and runner sessions.
    Sessions,
    /// Lua packages and hooks.
    Scripts,
}

impl Tab {
    /// Tabs in navigation order.
    pub const ALL: [Self; 5] = [
        Self::Board,
        Self::Thread,
        Self::Attention,
        Self::Sessions,
        Self::Scripts,
    ];

    /// Tab label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Board => "Board",
            Self::Thread => "Thread",
            Self::Attention => "Attention",
            Self::Sessions => "Sessions",
            Self::Scripts => "Scripts & Hooks",
        }
    }
}

/// Thread lifecycle filter on the Board view.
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

/// Scope filter for the Attention queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AttentionScope {
    /// Items across every registered board (one unified review inbox).
    #[default]
    AllBoards,
    /// Items belonging only to the currently selected board.
    SelectedBoard,
}

impl AttentionScope {
    /// Scopes in display order.
    pub const ALL: [Self; 2] = [Self::AllBoards, Self::SelectedBoard];

    /// Chip label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::AllBoards => "All boards",
            Self::SelectedBoard => "This board",
        }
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

/// What [`load_snapshot`] should read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapshotRequest {
    /// Preferred board name; falls back to the first board when missing.
    pub board: Option<String>,
    /// Thread whose detail should be loaded.
    pub thread: Option<ThreadNumber>,
}

/// Everything the views render, read from the daemon in one pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiSnapshot {
    /// All boards.
    pub boards: Vec<Board>,
    /// Board the rest of the snapshot belongs to.
    pub board: Option<String>,
    /// Channels of the selected board.
    pub channels: Vec<Channel>,
    /// Threads of the selected board in every lifecycle state.
    pub threads: Vec<Thread>,
    /// Threads with live leases and their observed runner state.
    pub active: Vec<ActiveThreadStatus>,
    /// Items waiting on a human.
    pub attention: Vec<AttentionItem>,
    /// Sessions of the local Latchrun service, empty when it is not running.
    pub latchrun_sessions: Vec<LatchrunSessionInfo>,
    /// Detail of the requested thread, when it exists on the selected board.
    pub detail: Option<ThreadDetail>,
    /// Published Lua packages.
    pub scripts: Vec<ScriptPackage>,
    /// Registered hooks.
    pub hooks: Vec<Hook>,
    /// Most recent hook runs, newest first.
    pub hook_runs: Vec<HookRun>,
    /// Event cursor taken before any read, so no later event can be missed.
    pub cursor: EventSeq,
}

impl Default for UiSnapshot {
    fn default() -> Self {
        Self {
            boards: Vec::new(),
            board: None,
            channels: Vec::new(),
            threads: Vec::new(),
            active: Vec::new(),
            attention: Vec::new(),
            latchrun_sessions: Vec::new(),
            detail: None,
            scripts: Vec::new(),
            hooks: Vec::new(),
            hook_runs: Vec::new(),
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
}

/// Pick the board to show: the preferred one when it exists, else the first board.
#[must_use]
pub fn resolve_board(boards: &[Board], preferred: Option<&str>) -> Option<String> {
    preferred
        .and_then(|name| boards.iter().find(|board| board.name == name))
        .or_else(|| boards.first())
        .map(|board| board.name.clone())
}

/// Read a full snapshot from the daemon.
///
/// The cursor comes from a `ping` before any other read. Events that land during the load are
/// therefore after the cursor, and the next long poll reloads again instead of missing them.
///
/// # Errors
/// Returns the first client error, except that a missing requested thread yields no detail.
pub fn load_snapshot(
    client: &SlateyardClient,
    request: &SnapshotRequest,
) -> Result<UiSnapshot, ClientError> {
    let cursor = client.ping()?.cursor;
    let boards = client.list_boards()?;
    let Some(board) = resolve_board(&boards, request.board.as_deref()) else {
        return Ok(UiSnapshot {
            boards,
            cursor,
            ..UiSnapshot::default()
        });
    };
    let channels = client.list_channels(&board)?;
    let threads = client
        .list_threads(&board, ThreadFilter::default())?
        .threads;
    let status = client.status(None)?;
    let active = status
        .active
        .into_iter()
        .filter(|item| item.board == board)
        .collect();
    let detail = match request.thread {
        Some(number) => match client.get_thread(&board, number) {
            Ok(detail) => Some(detail),
            Err(error) if error.code() == ErrorCode::NotFound => None,
            Err(error) => return Err(error),
        },
        None => None,
    };
    let scripts = client.list_scripts(Some(&board))?;
    let hooks = client.list_hooks(Some(&board))?;
    Ok(UiSnapshot {
        boards,
        board: Some(board),
        channels,
        threads,
        active,
        attention: status.attention,
        latchrun_sessions: status.latchrun_sessions,
        detail,
        scripts,
        hooks: hooks.hooks,
        hook_runs: hooks.recent_runs,
        cursor,
    })
}

/// Filter threads by channel name and lifecycle state, keeping daemon order.
#[must_use]
pub fn filter_threads<'a>(
    threads: &'a [Thread],
    channel: Option<&str>,
    state: StateFilter,
) -> Vec<&'a Thread> {
    threads
        .iter()
        .filter(|thread| channel.is_none_or(|name| thread.channel_name == name))
        .filter(|thread| state.matches(thread.state))
        .collect()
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

/// One Board view row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadRow {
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
}

/// One Sessions view row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRow {
    /// Board name.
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
    /// Board name.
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
    /// Board the user chose (or the board from `--board`).
    pub selected_board: Option<String>,
    /// Thread open in the Thread view.
    pub selected_thread: Option<ThreadNumber>,
    /// Channel chip filter on the Board view.
    pub channel_filter: Option<String>,
    /// Lifecycle filter on the Board view.
    pub state_filter: StateFilter,
    /// Board scope filter on the Attention view (defaults to all boards).
    pub attention_scope: AttentionScope,
    /// Package inspected in the Scripts view.
    pub selected_script: Option<String>,
    /// Loaded revision of the inspected package.
    pub script_detail: Option<ScriptDetail>,
    /// Attach command panel in the Sessions view.
    pub attach: Option<AttachPanel>,
    /// Transient action error or confirmation.
    pub notice: Option<String>,
    generation: u64,
}

impl UiState {
    /// Fresh state before the first snapshot.
    #[must_use]
    pub fn new(initial_board: Option<String>, now: Instant) -> Self {
        Self {
            snapshot: UiSnapshot::default(),
            loaded_at: now,
            connection: Connection::Connecting,
            tab: Tab::Board,
            selected_board: initial_board,
            selected_thread: None,
            channel_filter: None,
            state_filter: StateFilter::Open,
            attention_scope: AttentionScope::AllBoards,
            selected_script: None,
            script_detail: None,
            attach: None,
            notice: None,
            generation: 0,
        }
    }

    /// What the next snapshot load should read.
    #[must_use]
    pub fn snapshot_request(&self) -> SnapshotRequest {
        SnapshotRequest {
            board: self.selected_board.clone(),
            thread: self.selected_thread,
        }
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
        if snapshot.board != self.selected_board {
            self.channel_filter = None;
            self.selected_script = None;
            self.script_detail = None;
        }
        self.selected_board.clone_from(&snapshot.board);
        if let Some(channel) = &self.channel_filter
            && !snapshot.channels.iter().any(|known| &known.name == channel)
        {
            self.channel_filter = None;
        }
        if let Some(script) = &self.selected_script
            && !snapshot.scripts.iter().any(|known| &known.name == script)
        {
            self.selected_script = None;
            self.script_detail = None;
        }
        self.snapshot = snapshot;
        self.loaded_at = now;
        self.connection = Connection::Connected;
        true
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

    /// Switch boards. Thread, filters, and inspector reset; the next refresh loads the board.
    pub fn select_board(&mut self, name: &str) {
        if self.selected_board.as_deref() == Some(name) {
            return;
        }
        self.selected_board = Some(name.to_owned());
        self.selected_thread = None;
        self.channel_filter = None;
        self.selected_script = None;
        self.script_detail = None;
        self.attach = None;
        if self.tab == Tab::Thread {
            self.tab = Tab::Board;
        }
    }

    /// Open a thread on the selected board in the Thread view.
    pub fn show_thread(&mut self, number: ThreadNumber) {
        self.selected_thread = Some(number);
        self.tab = Tab::Thread;
        self.notice = None;
    }

    /// Open a thread (switching boards first if needed) in the Thread view.
    pub fn open_thread(&mut self, board: &str, number: ThreadNumber) {
        self.select_board(board);
        self.show_thread(number);
    }

    /// Detail of the selected thread, once the snapshot for it has loaded.
    #[must_use]
    pub fn selected_detail(&self) -> Option<&ThreadDetail> {
        let number = self.selected_thread?;
        if self.snapshot.board != self.selected_board {
            return None;
        }
        self.snapshot
            .detail
            .as_ref()
            .filter(|detail| detail.thread.number == number)
    }

    /// Threads passing the channel and state filters.
    #[must_use]
    pub fn visible_threads(&self) -> Vec<&Thread> {
        filter_threads(
            &self.snapshot.threads,
            self.channel_filter.as_deref(),
            self.state_filter,
        )
    }

    /// Live countdown for a lease at `now`.
    #[must_use]
    pub fn countdown(&self, lease: &LeaseSummary, now: Instant) -> Countdown {
        Countdown::of(lease, self.loaded_at, now)
    }

    /// Board view rows at `now`.
    #[must_use]
    pub fn thread_rows(&self, now: Instant) -> Vec<ThreadRow> {
        self.visible_threads()
            .into_iter()
            .map(|thread| {
                let lease = thread.active_lease.as_ref();
                ThreadRow {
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
                }
            })
            .collect()
    }

    /// Sessions view rows at `now`.
    #[must_use]
    pub fn session_rows(&self, now: Instant) -> Vec<SessionRow> {
        self.snapshot
            .active
            .iter()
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

    /// Attention items visible under the current [`AttentionScope`].
    #[must_use]
    pub fn visible_attention(&self) -> Vec<&AttentionItem> {
        match self.attention_scope {
            AttentionScope::AllBoards => self.snapshot.attention.iter().collect(),
            AttentionScope::SelectedBoard => {
                // Workspace items (no project) concern every project, so they always show.
                let selected = self.selected_board.as_deref();
                self.snapshot
                    .attention
                    .iter()
                    .filter(|item| {
                        selected.is_none_or(|name| {
                            item.board.as_deref().is_none_or(|board| board == name)
                        })
                    })
                    .collect()
            }
        }
    }

    /// Number of attention items across all boards (the Attention tab badge).
    #[must_use]
    pub const fn attention_count(&self) -> usize {
        self.snapshot.attention.len()
    }

    /// Number of active leased threads (the Sessions tab badge).
    #[must_use]
    pub const fn session_count(&self) -> usize {
        self.snapshot.active.len()
    }

    /// Number of open threads on the board (the Board tab badge).
    #[must_use]
    pub fn open_thread_count(&self) -> usize {
        self.snapshot
            .threads
            .iter()
            .filter(|thread| thread.state == ThreadState::Open)
            .count()
    }

    /// Badge count for a tab, if the tab shows one.
    #[must_use]
    pub fn tab_badge(&self, tab: Tab) -> Option<usize> {
        match tab {
            Tab::Board => Some(self.open_thread_count()),
            Tab::Thread => None,
            Tab::Attention => Some(self.attention_count()),
            Tab::Sessions => Some(self.session_count()),
            Tab::Scripts => Some(self.snapshot.scripts.len()),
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
}
