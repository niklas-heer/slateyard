//! Headless tests of the UI state layer: a real `SlateyardClient` talks to a mock daemon over a
//! Unix socket, and the resulting cross-project snapshot drives filtering, countdowns, badges,
//! the automations catalog, and the independent activity feed cursor.

#![allow(
    clippy::unwrap_used,
    reason = "fixture builders and mock daemon helpers outside #[test] functions should fail loudly"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;
use slateyard_api::{
    ActiveThreadStatus, ApiError, AttentionItem, DailyActivity, FleetEvent, FleetThread,
    ProjectStats, Request, RequestEnvelope, Response, ResponseEnvelope, StatsTotals,
    WorkspaceStats,
};
use slateyard_client::SlateyardClient;
use slateyard_model::{
    APPROVAL_APPROVED, APPROVAL_PENDING, AttemptId, Board, BoardEvent, BoardId, Card, CardId,
    Channel, ChannelId, Epoch, ErrorCode, EventSeq, Hook, HookId, HookRun, HookRunId, InstanceId,
    LatchrunSessionInfo, LeaseSummary, RunnerKind, Schedule, ScheduleId, ScheduleMode, ScheduleRun,
    ScheduleRunId, ScheduleSpec, SchemaId, ScriptId, ScriptKind, ScriptPackage, ScriptRevisionId,
    SessionHandle, SessionState, Thread, ThreadId, ThreadNumber, ThreadState, WorktreeBinding,
};
use slateyard_ui::activity::{
    ActivityFeed, FEED_BATCH_LIMIT, FEED_CAPACITY, FEED_INITIAL_LIMIT, FEED_MAX_BATCHES,
    drain_activity,
};
use slateyard_ui::automations::{StarterStatus, doc_summary};
use slateyard_ui::cards::{self, CardView};
use slateyard_ui::format::event_summary;
use slateyard_ui::lease::Urgency;
use slateyard_ui::state::{
    ActivityFilter, ClaimFilter, Connection, GroupBy, KpiSummary, MAX_TOASTS, NewThreadDraft,
    NewThreadRequest, ProjectIndicator, Reaction, ReplyAction, SnapshotRequest, StateFilter, Tab,
    ThreadAction, ThreadRef, UiState, attention_key, default_channel, load_snapshot,
    open_new_thread, parse_labels,
};

const PING_CURSOR: u64 = 40;
const READ_CURSOR: u64 = 42;
const T3_LINK: &str = "https://t3.example/thread/abc";

fn number(value: u64) -> ThreadNumber {
    ThreadNumber::new(value).unwrap()
}

fn board(name: &str) -> Board {
    Board {
        id: BoardId::new(format!("B-{name}")).unwrap(),
        name: name.to_owned(),
        repo_root: None,
        git_common_dir: None,
        created_at_ms: 1,
    }
}

fn lease(actor: &str, remaining_ms: u64, runner: Option<RunnerKind>) -> LeaseSummary {
    let attempt_id = AttemptId::new(format!("A-{actor}")).unwrap();
    LeaseSummary {
        attempt_id: attempt_id.clone(),
        actor: actor.to_owned(),
        epoch: Epoch::new(3),
        remaining_ms,
        expires_at_ms: 2_000_000,
        worktree: Some(WorktreeBinding {
            path: format!("/wt/{actor}"),
            branch: format!("slateyard/{actor}"),
            base_commit: "abc".to_owned(),
            git_common_dir: "/repo/.git".to_owned(),
        }),
        session: runner.map(|kind| SessionHandle {
            kind,
            attempt_id,
            session_id: if kind == RunnerKind::T3 {
                "t3-abc".to_owned()
            } else {
                "sy-7".to_owned()
            },
            pane_id: Some("%1".to_owned()),
            link: (kind == RunnerKind::T3).then(|| T3_LINK.to_owned()),
        }),
    }
}

struct ThreadSpec {
    board: &'static str,
    number: u64,
    channel: &'static str,
    title: &'static str,
    state: ThreadState,
    lease: Option<LeaseSummary>,
    labels: &'static [&'static str],
}

fn thread(spec: &ThreadSpec) -> Thread {
    Thread {
        id: ThreadId::new(format!("T-{}-{}", spec.board, spec.number)).unwrap(),
        board_id: BoardId::new(format!("B-{}", spec.board)).unwrap(),
        channel_id: ChannelId::new(format!("C-{}", spec.channel)).unwrap(),
        channel_name: spec.channel.to_owned(),
        number: number(spec.number),
        title: spec.title.to_owned(),
        external_key: None,
        state: spec.state,
        last_epoch: Epoch::new(3),
        active_lease: spec.lease.clone(),
        labels: spec
            .labels
            .iter()
            .map(|label| (*label).to_owned())
            .collect(),
        created_at_ms: 1,
        updated_at_ms: 2,
    }
}

/// Threads across both projects, most recently updated first.
fn fleet_threads() -> Vec<FleetThread> {
    let specs = [
        ThreadSpec {
            board: "beta",
            number: 7,
            channel: "backend",
            title: "Fix lease renewal",
            state: ThreadState::Open,
            lease: Some(lease("claude-1", 200_000, Some(RunnerKind::Tmux))),
            labels: &["ui"],
        },
        ThreadSpec {
            board: "beta",
            number: 8,
            channel: "frontend",
            title: "Polish chips",
            state: ThreadState::Open,
            lease: Some(lease("codex-2", 90_000, None)),
            labels: &["ui"],
        },
        ThreadSpec {
            board: "alpha",
            number: 2,
            channel: "docs",
            title: "Write the guide",
            state: ThreadState::Open,
            lease: Some(lease("t3-agent", 150_000, Some(RunnerKind::T3))),
            labels: &["docs"],
        },
        ThreadSpec {
            board: "alpha",
            number: 3,
            channel: "docs",
            title: "Proofread the guide",
            state: ThreadState::Open,
            lease: None,
            labels: &["docs"],
        },
        ThreadSpec {
            board: "beta",
            number: 9,
            channel: "backend",
            title: "Old done work",
            state: ThreadState::Done,
            lease: None,
            labels: &[],
        },
        ThreadSpec {
            board: "beta",
            number: 10,
            channel: "backend",
            title: "Dropped idea",
            state: ThreadState::Cancelled,
            lease: None,
            labels: &[],
        },
    ];
    specs
        .iter()
        .map(|spec| FleetThread {
            board: spec.board.to_owned(),
            thread: thread(spec),
        })
        .collect()
}

fn card(card_type: &str, data: serde_json::Value) -> Card {
    Card {
        id: CardId::new(format!("K-{card_type}")).unwrap(),
        board_id: BoardId::new("B-beta").unwrap(),
        thread_id: ThreadId::new("T-beta-7").unwrap(),
        thread_number: number(7),
        card_type: card_type.to_owned(),
        schema_id: SchemaId::new(format!("builtin.{card_type}@1")).unwrap(),
        actor: "claude-1".to_owned(),
        attempt_id: None,
        data,
        created_at_ms: 1,
    }
}

fn attention() -> Vec<AttentionItem> {
    vec![
        AttentionItem {
            board: Some("beta".to_owned()),
            thread: Some(number(7)),
            kind: "question".to_owned(),
            summary: "Which schema version?".to_owned(),
            created_at_ms: 5,
            actor: Some("claude-1".to_owned()),
            choices: Some(vec!["v1".to_owned(), "v2".to_owned()]),
            ..AttentionItem::default()
        },
        AttentionItem {
            board: Some("alpha".to_owned()),
            thread: Some(number(2)),
            kind: "policy_denied".to_owned(),
            summary: "Latchrun refused deploy alias".to_owned(),
            created_at_ms: 6,
            actor: Some("t3-agent".to_owned()),
            ..AttentionItem::default()
        },
        AttentionItem {
            board: Some("beta".to_owned()),
            thread: None,
            kind: "hook_failed".to_owned(),
            summary: "hook notify failed".to_owned(),
            created_at_ms: 7,
            target_name: Some("notify".to_owned()),
            target_kind: Some("hook".to_owned()),
            ..AttentionItem::default()
        },
        AttentionItem {
            board: None,
            thread: None,
            kind: "approval_pending".to_owned(),
            summary: "hook std-review_flag waits for an operator".to_owned(),
            created_at_ms: 8,
            actor: Some("codex-2".to_owned()),
            target_name: Some("std-review_flag".to_owned()),
            target_kind: Some("hook".to_owned()),
            ..AttentionItem::default()
        },
    ]
}

fn hook(
    id: &str,
    board: Option<&str>,
    name: &str,
    script: &str,
    enabled: bool,
    approval: &str,
) -> Hook {
    Hook {
        id: HookId::new(id).unwrap(),
        board_id: board.map(|name| BoardId::new(format!("B-{name}")).unwrap()),
        board: board.map(str::to_owned),
        name: name.to_owned(),
        board_filter: Vec::new(),
        script_name: script.to_owned(),
        script_revision: 3,
        script_revision_id: ScriptRevisionId::new("RV-3").unwrap(),
        script_digest: "d1g3st".to_owned(),
        event_kind: "lease.released".to_owned(),
        channel_filter: None,
        card_type_filter: None,
        label_filter: None,
        enabled,
        approval_status: approval.to_owned(),
        consecutive_failures: 0,
        disabled_reason: None,
        approved_by: "operator".to_owned(),
        created_at_ms: 1,
    }
}

/// Hooks across scopes: an approved beta hook, a pending workspace starter hook, and an alpha
/// hook disabled by its circuit breaker.
fn hooks_response() -> Response {
    let mut tripped = hook(
        "H-3",
        Some("alpha"),
        "flaky",
        "local:flaky",
        false,
        APPROVAL_APPROVED,
    );
    tripped.disabled_reason = Some("5 consecutive failures".to_owned());
    Response::Hooks {
        hooks: vec![
            hook(
                "H-1",
                Some("beta"),
                "notify",
                "review.handoff",
                true,
                APPROVAL_APPROVED,
            ),
            hook(
                "H-2",
                None,
                "std-review_flag",
                "std.review_flag",
                false,
                APPROVAL_PENDING,
            ),
            tripped,
        ],
        recent_runs: vec![
            HookRun {
                board: None,
                id: HookRunId::new("R-2").unwrap(),
                hook_id: HookId::new("H-1").unwrap(),
                event_seq: EventSeq::new(39),
                status: "failed".to_owned(),
                error: Some("thread not found".to_owned()),
                mutations_applied: 0,
                created_at_ms: 3,
            },
            HookRun {
                board: None,
                id: HookRunId::new("R-other").unwrap(),
                hook_id: HookId::new("H-gone").unwrap(),
                event_seq: EventSeq::new(30),
                status: "succeeded".to_owned(),
                error: None,
                mutations_applied: 1,
                created_at_ms: 2,
            },
        ],
    }
}

fn schedule(
    id: &str,
    board: Option<&str>,
    script: &str,
    enabled: bool,
    approval: &str,
) -> Schedule {
    Schedule {
        id: ScheduleId::new(id).unwrap(),
        board_id: board.map(|name| BoardId::new(format!("B-{name}")).unwrap()),
        board: board.map(str::to_owned),
        name: script.replace('.', "-"),
        spec: ScheduleSpec::Cron {
            expr: "0 8 * * 1".to_owned(),
            timezone: "local".to_owned(),
        },
        mode: ScheduleMode::WorkspaceDigest,
        script_name: Some(script.to_owned()),
        script_revision: Some(1),
        script_revision_id: None,
        script_digest: Some("d1".to_owned()),
        enabled,
        approval_status: approval.to_owned(),
        consecutive_failures: 0,
        disabled_reason: None,
        next_run_at_ms: 10_000,
        last_tick_at_ms: None,
        last_run_status: Some("succeeded".to_owned()),
        last_error: None,
        approved_by: "operator".to_owned(),
        created_at_ms: 1,
    }
}

fn schedules_response() -> Response {
    Response::Schedules {
        schedules: vec![
            schedule(
                "S-1",
                None,
                "std.maintenance_digest",
                true,
                APPROVAL_APPROVED,
            ),
            Schedule {
                mode: ScheduleMode::ProjectFanout,
                ..schedule(
                    "S-2",
                    Some("alpha"),
                    "local:nightly",
                    false,
                    APPROVAL_PENDING,
                )
            },
        ],
        recent_runs: vec![ScheduleRun {
            id: ScheduleRunId::new("SR-1").unwrap(),
            schedule_id: ScheduleId::new("S-1").unwrap(),
            board_id: None,
            board: None,
            tick_slot_ms: 1,
            event_seq: EventSeq::new(20),
            status: "succeeded".to_owned(),
            error: None,
            mutations_applied: 0,
            output: Some(json!({"open_threads": 4})),
            created_at_ms: 1,
        }],
    }
}

fn package(id: &str, board: Option<&str>, name: &str) -> ScriptPackage {
    ScriptPackage {
        id: ScriptId::new(id).unwrap(),
        board_id: board.map(|name| BoardId::new(format!("B-{name}")).unwrap()),
        board: board.map(str::to_owned),
        name: name.to_owned(),
        kind: ScriptKind::Runnable,
        latest_revision: 1,
        created_at_ms: 1,
    }
}

fn fleet_event(seq: u64, board: Option<&str>, kind: &str, thread: Option<u64>) -> FleetEvent {
    FleetEvent {
        board: board.map(str::to_owned),
        event: BoardEvent {
            seq: EventSeq::new(seq),
            event_version: 1,
            kind: kind.to_owned(),
            board_id: board.map(|name| BoardId::new(format!("B-{name}")).unwrap()),
            channel_name: None,
            thread_number: thread.map(number),
            actor: "claude-1".to_owned(),
            entity_id: format!("E-{seq}"),
            causal_id: None,
            payload: json!({"card_type": "result", "name": "nightly"}),
            created_at_ms: 1,
        },
    }
}

/// Append `count` events after the current log head, alternating projects.
fn append_events(log: &Mutex<Vec<FleetEvent>>, count: u64) {
    let mut log = log.lock().unwrap();
    let start = log.last().map_or(0, |event| event.event.seq.get());
    for offset in 1..=count {
        let seq = start.checked_add(offset).unwrap();
        let board = if seq.is_multiple_of(2) {
            "alpha"
        } else {
            "beta"
        };
        log.push(fleet_event(seq, Some(board), "card.posted", Some(7)));
    }
}

/// Channels of a fixture project: alpha has `general`, beta does not, unknown projects have
/// none.
fn channels(board: &str) -> Vec<Channel> {
    let channel = |name: &str, created_at_ms: i64| Channel {
        id: ChannelId::new(format!("C-{board}-{name}")).unwrap(),
        board_id: BoardId::new(format!("B-{board}")).unwrap(),
        name: name.to_owned(),
        default_schema_id: None,
        created_at_ms,
    };
    match board {
        "alpha" => vec![channel("docs", 1), channel("general", 2)],
        "beta" => vec![channel("frontend", 3), channel("backend", 1)],
        _ => Vec::new(),
    }
}

/// The `create_thread` reply: thread 11 of `board`, as the daemon would open it.
fn created_thread(board: &str, channel: &str, title: &str, labels: &[String]) -> Response {
    let mut thread = thread(&ThreadSpec {
        board: "new",
        number: 11,
        channel: "new",
        title: "new",
        state: ThreadState::Open,
        lease: None,
        labels: &[],
    });
    thread.board_id = BoardId::new(format!("B-{board}")).unwrap();
    channel.clone_into(&mut thread.channel_name);
    title.clone_into(&mut thread.title);
    labels.clone_into(&mut thread.labels);
    Response::Thread {
        thread,
        created: Some(true),
    }
}

/// Mock daemon state shared with the tests.
#[derive(Default)]
struct Mock {
    events: Mutex<Vec<FleetEvent>>,
    requests: Mutex<Vec<Request>>,
    /// Attention items added after the fixture ones.
    extra_attention: Mutex<Vec<AttentionItem>>,
    /// Lifecycle states changed by cancel and reopen requests.
    states: Mutex<BTreeMap<ThreadRef, ThreadState>>,
    /// Make `workspace_stats` fail, like a daemon without statistics.
    no_stats: std::sync::atomic::AtomicBool,
}

impl Mock {
    /// The fixture threads with every cancel and reopen applied.
    fn threads(&self) -> Vec<FleetThread> {
        let states = self.states.lock().unwrap();
        let mut threads = fleet_threads();
        for item in &mut threads {
            if let Some(state) = states.get(&ThreadRef::new(&item.board, item.thread.number)) {
                item.thread.state = *state;
            }
        }
        drop(states);
        threads
    }

    /// Move a thread to `to` under the daemon's rules: a live lease or a done thread refuses
    /// a cancel, and a change logs an event.
    fn change_state(
        &self,
        board: &str,
        number: ThreadNumber,
        to: ThreadState,
    ) -> Result<Response, ApiError> {
        let mut thread = self
            .threads()
            .into_iter()
            .find(|item| item.board == board && item.thread.number == number)
            .map(|item| item.thread)
            .ok_or_else(|| ApiError::new(ErrorCode::NotFound, "no such thread"))?;
        if to == ThreadState::Cancelled {
            if thread.active_lease.is_some() {
                return Err(ApiError::new(
                    ErrorCode::LeaseHeld,
                    "thread has a live lease",
                ));
            }
            if thread.state == ThreadState::Done {
                return Err(ApiError::new(
                    ErrorCode::InvalidInput,
                    "thread is already done",
                ));
            }
        }
        if thread.state != to {
            let kind = if to == ThreadState::Cancelled {
                "thread.cancelled"
            } else {
                "thread.reopened"
            };
            let mut log = self.events.lock().unwrap();
            let seq = log
                .last()
                .map_or(0, |event| event.event.seq.get())
                .checked_add(1)
                .unwrap();
            let mut event = fleet_event(seq, Some(board), kind, Some(number.get()));
            if to == ThreadState::Open {
                event.event.payload = json!({ "previous_state": thread.state.as_str() });
            }
            log.push(event);
            drop(log);
            self.states
                .lock()
                .unwrap()
                .insert(ThreadRef::new(board, number), to);
            thread.state = to;
        }
        Ok(Response::Thread {
            thread,
            created: None,
        })
    }

    fn events_requests(&self) -> Vec<(Option<u64>, Option<u32>)> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter_map(|request| match request {
                Request::ListEvents { since, limit, .. } => {
                    Some((since.map(EventSeq::get), *limit))
                }
                _ => None,
            })
            .collect()
    }
}

fn list_events(
    mock: &Mock,
    board: Option<&str>,
    exclude_kinds: &[String],
    since: Option<EventSeq>,
    limit: Option<u32>,
) -> Response {
    let limit = usize::try_from(limit.unwrap_or(80)).unwrap();
    let full = mock.events.lock().unwrap().clone();
    let cursor = full
        .last()
        .map_or(EventSeq::new(0), |event| event.event.seq);
    let log: Vec<FleetEvent> = full
        .into_iter()
        .filter(|event| board.is_none_or(|board| event.board.as_deref() == Some(board)))
        .filter(|event| !exclude_kinds.contains(&event.event.kind))
        .collect();
    let events = since.map_or_else(
        || log.iter().rev().take(limit).cloned().collect(),
        |since| {
            log.iter()
                .filter(|event| event.event.seq > since)
                .take(limit)
                .cloned()
                .collect()
        },
    );
    Response::Events { events, cursor }
}

/// Fleet threads filtered by state and project before the limit, as the daemon does.
fn list_fleet_threads(
    mock: &Mock,
    state: Option<ThreadState>,
    boards: &[String],
    limit: Option<u32>,
    cursor: EventSeq,
) -> Response {
    let matching: Vec<FleetThread> = mock
        .threads()
        .into_iter()
        .filter(|item| state.is_none_or(|state| item.thread.state == state))
        .filter(|item| boards.is_empty() || boards.contains(&item.board))
        .collect();
    let total = u64::try_from(matching.len()).unwrap();
    let limit = usize::try_from(limit.unwrap_or(200)).unwrap();
    Response::FleetThreads {
        threads: matching.into_iter().take(limit).collect(),
        total,
        cursor,
    }
}

/// Statistics echoing the requested projects, with one project row per name.
fn stats_response(boards: &[String], days: Option<u32>) -> Response {
    let names: Vec<String> = if boards.is_empty() {
        vec!["alpha".to_owned(), "beta".to_owned()]
    } else {
        boards.to_vec()
    };
    let days = days.unwrap_or(14);
    Response::WorkspaceStats {
        stats: WorkspaceStats {
            days,
            totals: StatsTotals {
                threads_open: 4,
                threads_done: 1,
                threads_cancelled: 1,
                cards_total: u64::try_from(names.len()).unwrap().saturating_mul(10),
                leases_completed: 3,
                leases_expired: 1,
                ..StatsTotals::default()
            },
            projects: names
                .iter()
                .map(|board| ProjectStats {
                    board: board.clone(),
                    cards_total: 10,
                    ..ProjectStats::default()
                })
                .collect(),
            daily: (1..=days)
                .map(|day| DailyActivity {
                    date: format!("2026-11-{day:02}"),
                    ..DailyActivity::default()
                })
                .collect(),
            ..WorkspaceStats::default()
        },
    }
}

/// Every active lease, the attention items, and one Latchrun session.
fn status_response(mock: &Mock, cursor: EventSeq) -> Response {
    let active = fleet_threads()
        .into_iter()
        .filter(|item| item.thread.active_lease.is_some())
        .map(|item| {
            let has_session = item
                .thread
                .active_lease
                .as_ref()
                .is_some_and(|lease| lease.session.is_some());
            ActiveThreadStatus {
                board: item.board,
                session_state: has_session.then_some(SessionState::Exited { code: Some(1) }),
                session_preview: has_session.then(|| "$ cargo test\nok".to_owned()),
                thread: item.thread,
            }
        })
        .collect();
    Response::Status {
        cursor,
        active,
        attention: attention()
            .into_iter()
            .chain(mock.extra_attention.lock().unwrap().iter().cloned())
            .collect(),
        latchrun_sessions: vec![LatchrunSessionInfo {
            name: "work".to_owned(),
            state: "active".to_owned(),
            unattended: true,
            command_scope: "exact".to_owned(),
            cache_expires_at: None,
            sandbox_state: None,
        }],
    }
}

/// Answer one request the way the daemon would for the two fixture projects.
fn respond(mock: &Mock, request: &Request) -> Result<Response, ApiError> {
    let cursor = EventSeq::new(READ_CURSOR);
    match request {
        Request::Ping => Ok(Response::Pong {
            instance_id: InstanceId::new("I-1").unwrap(),
            cursor: EventSeq::new(PING_CURSOR),
        }),
        Request::ListBoards => Ok(Response::Boards {
            boards: vec![board("alpha"), board("beta")],
        }),
        Request::ListFleetThreads {
            state,
            boards,
            limit,
        } => Ok(list_fleet_threads(mock, *state, boards, *limit, cursor)),
        Request::Status { .. } => Ok(status_response(mock, cursor)),
        Request::WorkspaceStats { .. }
            if mock.no_stats.load(std::sync::atomic::Ordering::SeqCst) =>
        {
            Err(ApiError::new(
                ErrorCode::InvalidInput,
                "unknown variant `workspace_stats`",
            ))
        }
        Request::WorkspaceStats { boards, days } => Ok(stats_response(boards, *days)),
        Request::CancelThread { board, thread, .. } => {
            mock.change_state(board, *thread, ThreadState::Cancelled)
        }
        Request::ReopenThread { board, thread } => {
            mock.change_state(board, *thread, ThreadState::Open)
        }
        Request::GetThread { board, thread, .. } => mock
            .threads()
            .into_iter()
            .find(|item| &item.board == board && item.thread.number == *thread)
            .map(|item| Response::ThreadDetail {
                thread: item.thread,
                cards: vec![
                    card("note", json!({"text": "starting"})),
                    card(
                        "result",
                        json!({"commit": "0123456789abcdef", "tests_passed": 12, "tests_failed": 0}),
                    ),
                ],
                attempts: Vec::new(),
                cursor,
            })
            .ok_or_else(|| ApiError::new(ErrorCode::NotFound, "no such thread")),
        Request::ListScripts { .. } => Ok(Response::Scripts {
            scripts: vec![
                package("S-2", None, "review.handoff"),
                package("S-local", Some("alpha"), "deploy.check"),
                package("S-std2", None, "std.maintenance_digest"),
                package("S-std1", None, "std.finish"),
            ],
        }),
        Request::ListChannels { board } => Ok(Response::Channels {
            channels: channels(board),
        }),
        Request::CreateThread {
            board,
            channel,
            title,
            labels,
            ..
        } => Ok(created_thread(board, channel, title, labels)),
        Request::ListHooks { .. } => Ok(hooks_response()),
        Request::ListSchedules { .. } => Ok(schedules_response()),
        Request::ListEvents {
            board,
            exclude_kinds,
            since,
            limit,
            ..
        } => Ok(list_events(
            mock,
            board.as_deref(),
            exclude_kinds,
            *since,
            *limit,
        )),
        other => Err(ApiError::new(
            ErrorCode::Internal,
            format!("mock daemon does not handle {other:?}"),
        )),
    }
}

/// Serve the mock daemon on `socket` in a background thread, recording every request.
fn spawn_mock(socket: &Path, mock: Arc<Mock>) {
    let listener = UnixListener::bind(socket).unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let envelope: RequestEnvelope = serde_json::from_str(&line).unwrap();
            let reply = match respond(&mock, &envelope.request) {
                Ok(response) => ResponseEnvelope::ok(response),
                Err(error) => ResponseEnvelope::err(error),
            };
            mock.requests.lock().unwrap().push(envelope.request);
            let mut bytes = serde_json::to_vec(&reply).unwrap();
            bytes.push(b'\n');
            stream.write_all(&bytes).unwrap();
        }
    });
}

fn spawn_daemon(socket: &Path) -> Arc<Mock> {
    let mock = Arc::new(Mock::default());
    spawn_mock(socket, Arc::clone(&mock));
    mock
}

fn thread_ref(board: &str, value: u64) -> ThreadRef {
    ThreadRef::new(board, number(value))
}

#[test]
fn load_snapshot_reads_every_project_without_board_filtering() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let mock = spawn_daemon(&socket);
    let client = SlateyardClient::new(&socket);

    let snapshot = load_snapshot(
        &client,
        &SnapshotRequest {
            thread: Some(thread_ref("beta", 7)),
            ..SnapshotRequest::default()
        },
    )
    .unwrap();

    assert_eq!(snapshot.boards.len(), 2);
    assert_eq!(snapshot.threads.len(), 6);
    let projects: BTreeSet<&str> = snapshot
        .threads
        .iter()
        .map(|item| item.board.as_str())
        .collect();
    assert_eq!(projects, BTreeSet::from(["alpha", "beta"]));
    // Every active lease across every project, not just one board's.
    assert_eq!(snapshot.active.len(), 3);
    assert!(snapshot.active.iter().any(|item| item.board == "alpha"));
    assert_eq!(snapshot.attention.len(), 4);
    assert!(snapshot.attention.iter().any(|item| item.board.is_none()));
    assert_eq!(snapshot.scripts.len(), 4);
    assert_eq!(snapshot.hooks.len(), 3);
    assert_eq!(snapshot.hook_runs.len(), 2);
    assert_eq!(snapshot.schedules.len(), 2);
    assert_eq!(snapshot.schedule_runs.len(), 1);
    assert_eq!(snapshot.latchrun_sessions.len(), 1);
    let hook_id = HookId::new("H-1").unwrap();
    assert_eq!(snapshot.runs_for_hook(&hook_id).count(), 1);
    let schedule_id = ScheduleId::new("S-1").unwrap();
    assert_eq!(snapshot.runs_for_schedule(&schedule_id).count(), 1);
    let detail = snapshot.detail.as_ref().unwrap();
    assert_eq!(detail.thread.number, number(7));
    assert_eq!(detail.cards.len(), 2);
    assert_eq!(snapshot.detail_ref, Some(thread_ref("beta", 7)));
    // The cursor comes from the ping taken before every read, so no event can slip between
    // the snapshot and the next long poll.
    assert_eq!(snapshot.cursor, EventSeq::new(PING_CURSOR));

    let ops: Vec<&'static str> = mock
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|request| match request {
            Request::Ping => "ping",
            Request::ListBoards => "boards",
            Request::ListFleetThreads {
                state: None,
                boards,
                limit: Some(1000),
            } if boards.is_empty() => "fleet_threads",
            Request::ListFleetThreads {
                state: Some(ThreadState::Open),
                limit: Some(1),
                ..
            } => "open_count",
            Request::Status { board: None } => "status",
            Request::GetThread { board, .. } if board == "beta" => "thread",
            Request::ListScripts { board: None } => "scripts",
            Request::ListHooks { board: None } => "hooks",
            Request::ListSchedules {
                board: None,
                all: true,
            } => "schedules",
            Request::WorkspaceStats {
                boards,
                days: Some(14),
            } if boards.is_empty() => "stats",
            _ => "other",
        })
        .collect();
    assert_eq!(
        ops,
        [
            "ping",
            "boards",
            "fleet_threads",
            "open_count",
            "status",
            "thread",
            "scripts",
            "hooks",
            "schedules",
            "stats"
        ]
    );
}

#[test]
fn load_snapshot_tolerates_missing_threads() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    spawn_daemon(&socket);
    let client = SlateyardClient::new(&socket);

    let snapshot = load_snapshot(
        &client,
        &SnapshotRequest {
            thread: Some(thread_ref("alpha", 99)),
            ..SnapshotRequest::default()
        },
    )
    .unwrap();
    assert!(snapshot.detail.is_none());
    assert!(snapshot.detail_ref.is_none());
    assert_eq!(snapshot.threads.len(), 6);
}

#[test]
fn load_snapshot_reports_an_unreachable_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let client = SlateyardClient::new(dir.path().join("nobody.sock"));
    let error = load_snapshot(&client, &SnapshotRequest::default()).unwrap_err();
    assert_eq!(error.code(), ErrorCode::Unavailable);
}

struct Loaded {
    state: UiState,
    started_at: Instant,
    client: SlateyardClient,
    mock: Arc<Mock>,
    _dir: tempfile::TempDir,
}

impl Loaded {
    fn refresh(&mut self) {
        let generation = self.state.begin_refresh();
        let snapshot = load_snapshot(&self.client, &self.state.snapshot_request()).unwrap();
        assert!(
            self.state
                .apply_snapshot(generation, snapshot, self.started_at)
        );
    }

    fn sync_activity(&mut self) {
        let delta = drain_activity(
            &self.client,
            self.state.activity.feed_cursor,
            self.state.activity.scope.as_deref(),
        )
        .unwrap();
        self.state.activity.apply(delta);
    }
}

fn loaded(initial_project: Option<&str>) -> Loaded {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let mock = spawn_daemon(&socket);
    let client = SlateyardClient::new(&socket);
    let started_at = Instant::now();
    let mut loaded = Loaded {
        state: UiState::new(initial_project.map(str::to_owned), started_at),
        started_at,
        client,
        mock,
        _dir: dir,
    };
    loaded.refresh();
    loaded
}

fn thread_refs(state: &UiState, now: Instant) -> Vec<String> {
    state
        .thread_rows(now)
        .iter()
        .map(|row| format!("{}#{}", row.board, row.number))
        .collect()
}

#[test]
fn overview_defaults_to_every_project_and_filters_by_state() {
    let mut loaded = loaded(None);
    let started_at = loaded.started_at;
    assert_eq!(loaded.state.tab, Tab::Overview);
    assert!(loaded.state.project_filter.is_empty());
    assert_eq!(
        thread_refs(&loaded.state, started_at),
        ["beta#7", "beta#8", "alpha#2", "alpha#3"]
    );
    assert_eq!(loaded.state.tab_badge(Tab::Overview), Some(4));
    // The state filter goes to the daemon, which applies it before its limit.
    for (filter, expected) in [
        (StateFilter::All, 6),
        (StateFilter::Done, 1),
        (StateFilter::Cancelled, 1),
    ] {
        assert!(loaded.state.set_state_filter(filter));
        assert!(!loaded.state.set_state_filter(filter), "unchanged");
        assert_eq!(
            loaded.state.snapshot_request().state,
            filter.as_thread_state()
        );
        loaded.refresh();
        assert_eq!(loaded.state.thread_total(), expected);
        assert_eq!(
            u64::try_from(thread_refs(&loaded.state, started_at).len()).unwrap(),
            expected
        );
        // The badge counts open threads whatever the state filter.
        assert_eq!(loaded.state.tab_badge(Tab::Overview), Some(4));
    }
    assert_eq!(thread_refs(&loaded.state, started_at), ["beta#10"]);
    loaded.state.set_state_filter(StateFilter::Open);
    loaded.refresh();
    let state = &loaded.state;

    let rows = state.thread_rows(started_at);
    let t3 = rows.iter().find(|row| row.board == "alpha").unwrap();
    assert_eq!(t3.runner, Some(RunnerKind::T3));
    assert_eq!(t3.link.as_deref(), Some(T3_LINK));
    assert_eq!(t3.actor.as_deref(), Some("t3-agent"));
    let first = rows.first().unwrap();
    assert_eq!(first.branch.as_deref(), Some("slateyard/claude-1"));
    assert_eq!(first.updated_at_ms, 2);
}

#[test]
fn project_chips_narrow_every_view_but_keep_workspace_items() {
    let mut loaded = loaded(None);
    loaded.mock.events.lock().unwrap().extend([
        fleet_event(1, Some("alpha"), "lease.claimed", Some(2)),
        fleet_event(2, Some("beta"), "card.posted", Some(7)),
        fleet_event(3, None, "schedule.tick", None),
    ]);
    loaded.sync_activity();
    let now = loaded.started_at;
    assert_eq!(loaded.state.visible_activity().len(), 3);

    // One chip: the Overview and the feed are read for that project alone.
    loaded.state.toggle_project("alpha");
    assert_eq!(loaded.state.activity_scope().as_deref(), Some("alpha"));
    assert!(
        loaded.state.activity.events.is_empty(),
        "the feed starts over"
    );
    assert_eq!(loaded.state.snapshot_request().boards, ["alpha"]);
    loaded.refresh();
    loaded.sync_activity();
    let state = &mut loaded.state;
    assert_eq!(thread_refs(state, now), ["alpha#2", "alpha#3"]);
    assert_eq!(state.thread_total(), 2);
    assert_eq!(state.tab_badge(Tab::Overview), Some(2));

    let activity: Vec<Option<&str>> = state
        .visible_activity()
        .iter()
        .map(|event| event.board.as_deref())
        .collect();
    assert_eq!(activity, [Some("alpha")]);

    let attention: Vec<Option<&str>> = state
        .visible_attention()
        .iter()
        .map(|item| item.board.as_deref())
        .collect();
    assert_eq!(attention, [Some("alpha"), None]);
    assert_eq!(state.tab_badge(Tab::Attention), Some(2));

    let sessions = state.session_rows(now);
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions.first().unwrap().board, "alpha");
    assert_eq!(state.tab_badge(Tab::Sessions), Some(1));

    let hooks: Vec<&str> = state
        .visible_hooks()
        .iter()
        .map(|hook| hook.name.as_str())
        .collect();
    assert_eq!(hooks, ["std-review_flag", "flaky"]);
    let schedules = state.visible_schedules();
    assert_eq!(schedules.len(), 2);
    let scripts: Vec<String> = state
        .visible_scripts()
        .iter()
        .map(|package| package.address())
        .collect();
    assert_eq!(
        scripts,
        [
            "std.finish",
            "std.maintenance_digest",
            "review.handoff",
            "local:deploy.check"
        ]
    );

    // Multi-select: both chips show both projects, and the feed reads every project.
    state.toggle_project("beta");
    assert_eq!(state.activity_scope(), None);
    loaded.refresh();
    assert_eq!(thread_refs(&loaded.state, now).len(), 4);
    let state = &mut loaded.state;
    state.toggle_project("alpha");
    state.toggle_project("beta");
    assert!(state.project_filter.is_empty());

    state.toggle_project("beta");
    assert!(
        !state
            .visible_scripts()
            .iter()
            .any(|package| package.address() == "local:deploy.check")
    );
    let hooks: Vec<&str> = state
        .visible_hooks()
        .iter()
        .map(|hook| hook.name.as_str())
        .collect();
    assert_eq!(hooks, ["notify", "std-review_flag"]);
}

#[test]
fn opening_a_thread_never_touches_the_project_chips() {
    let mut loaded = loaded(Some("beta"));
    assert_eq!(
        loaded.state.project_filter,
        BTreeSet::from(["beta".to_owned()])
    );
    loaded.state.search_query = "guide".to_owned();

    // A thread from a project outside the chips (for example, from a workspace attention
    // item or the activity feed) opens without changing any filter.
    loaded.state.open_thread("alpha", number(2));
    assert_eq!(loaded.state.tab, Tab::Thread);
    assert_eq!(loaded.state.selected_thread, Some(thread_ref("alpha", 2)));
    assert_eq!(
        loaded.state.project_filter,
        BTreeSet::from(["beta".to_owned()])
    );
    assert_eq!(loaded.state.search_query, "guide");
    assert_eq!(loaded.state.tab_label(Tab::Thread), "Thread alpha#2");
    // The loaded detail is for another thread, so the view waits for the refresh.
    assert!(loaded.state.selected_detail().is_none());

    loaded.refresh();
    let detail = loaded.state.selected_detail().unwrap();
    assert_eq!(detail.thread.number, number(2));
    assert_eq!(detail.thread.title, "Write the guide");
    assert_eq!(
        loaded.state.project_filter,
        BTreeSet::from(["beta".to_owned()])
    );

    // Same number on another project is a different thread.
    loaded.state.open_thread("beta", number(2));
    assert!(loaded.state.selected_detail().is_none());
}

#[test]
fn unknown_preselected_projects_are_dropped_after_the_first_snapshot() {
    let loaded = loaded(Some("ghost"));
    assert!(loaded.state.project_filter.is_empty());
    assert_eq!(
        loaded.state.context_project().as_deref(),
        Some("alpha"),
        "previews fall back to the first project"
    );
}

#[test]
fn search_filters_threads_sessions_attention_and_automations() {
    let mut loaded = loaded(None);
    loaded
        .mock
        .events
        .lock()
        .unwrap()
        .extend([fleet_event(1, Some("beta"), "hook.ran", None)]);
    loaded.sync_activity();
    let now = loaded.started_at;
    let state = &mut loaded.state;

    state.search_query = "GUIDE".to_owned();
    assert_eq!(thread_refs(state, now), ["alpha#2", "alpha#3"]);
    state.search_query = "alpha#3".to_owned();
    assert_eq!(thread_refs(state, now), ["alpha#3"]);
    state.search_query = "claude-1".to_owned();
    assert_eq!(thread_refs(state, now), ["beta#7"]);
    assert_eq!(state.session_rows(now).len(), 1);
    state.search_query = "schema".to_owned();
    assert_eq!(state.visible_attention().len(), 1);
    state.search_query = "digest".to_owned();
    assert_eq!(state.visible_schedules().len(), 1);
    assert_eq!(state.starter_cards().len(), 1);
    state.search_query = "hook".to_owned();
    assert_eq!(state.visible_activity().len(), 1);
    state.search_query = "nothing-matches-this".to_owned();
    assert!(state.thread_rows(now).is_empty());
    assert!(state.visible_activity().is_empty());
    state.search_query.clear();
    assert_eq!(state.thread_rows(now).len(), 4);
}

#[test]
fn countdowns_drain_across_every_project_from_one_shared_tick() {
    let Loaded {
        state, started_at, ..
    } = loaded(None);

    let remaining = |at: Instant| -> Vec<(String, u64)> {
        state
            .session_rows(at)
            .iter()
            .map(|row| (row.board.clone(), row.countdown.unwrap().remaining_ms))
            .collect()
    };
    assert_eq!(
        remaining(started_at),
        [
            ("beta".to_owned(), 200_000),
            ("beta".to_owned(), 90_000),
            ("alpha".to_owned(), 150_000)
        ]
    );
    let later = started_at + Duration::from_secs(30);
    assert_eq!(
        remaining(later),
        [
            ("beta".to_owned(), 170_000),
            ("beta".to_owned(), 60_000),
            ("alpha".to_owned(), 120_000)
        ]
    );
    let rows = state.thread_rows(later);
    let alpha = rows.iter().find(|row| row.board == "alpha").unwrap();
    assert_eq!(alpha.countdown.unwrap().urgency(), Urgency::Warning);

    let much_later = started_at + Duration::from_mins(10);
    for row in state.session_rows(much_later) {
        let countdown = row.countdown.unwrap();
        assert_eq!(countdown.remaining_ms, 0);
        assert_eq!(countdown.urgency(), Urgency::Expired);
        assert_eq!(countdown.percent(), 0);
    }
}

#[test]
fn sessions_badges_and_connection_follow_the_snapshot() {
    let Loaded {
        mut state,
        started_at,
        ..
    } = loaded(None);

    assert_eq!(state.connection, Connection::Connected);
    assert_eq!(state.connection_label(), "Connected · seq #40");
    assert_eq!(state.tab_badge(Tab::Attention), Some(4));
    assert_eq!(state.tab_badge(Tab::Sessions), Some(3));
    assert_eq!(state.tab_badge(Tab::Thread), None);
    assert_eq!(state.tab_label(Tab::Thread), "Thread");

    let sessions = state.session_rows(started_at);
    let tmux = sessions.first().unwrap();
    assert_eq!(tmux.board, "beta");
    assert_eq!(tmux.runner, RunnerKind::Tmux);
    assert!(tmux.has_session);
    assert_eq!(tmux.session_id.as_deref(), Some("sy-7"));
    assert_eq!(tmux.worktree.as_deref(), Some("/wt/claude-1"));
    assert_eq!(
        tmux.session_state,
        Some(SessionState::Exited { code: Some(1) })
    );
    assert_eq!(tmux.preview.as_deref(), Some("$ cargo test\nok"));
    let unmanaged = sessions.get(1).unwrap();
    assert_eq!(unmanaged.runner, RunnerKind::None);
    assert!(!unmanaged.has_session);
    let t3 = sessions.get(2).unwrap();
    assert_eq!(t3.board, "alpha");
    assert_eq!(t3.runner, RunnerKind::T3);
    assert_eq!(t3.link.as_deref(), Some(T3_LINK));
    assert_eq!(state.latchrun_sessions().first().unwrap().name, "work");

    state.set_disconnected("socket closed".to_owned());
    assert_eq!(state.connection_label(), "Disconnected");
}

#[test]
fn automations_catalog_detects_starter_status_and_pending_approvals() {
    let Loaded { mut state, .. } = loaded(None);
    let status = |state: &UiState, name: &str| -> StarterStatus {
        state
            .starter_cards()
            .into_iter()
            .find(|card| card.starter.name == name)
            .unwrap()
            .status
    };
    assert_eq!(status(&state, "std.finish"), StarterStatus::Manual);
    assert_eq!(
        status(&state, "std.review_flag"),
        StarterStatus::PendingApproval
    );
    assert_eq!(status(&state, "std.result_gate"), StarterStatus::NotEnabled);
    assert_eq!(status(&state, "std.stale_sweep"), StarterStatus::NotEnabled);
    assert_eq!(
        status(&state, "std.maintenance_digest"),
        StarterStatus::Active
    );
    let digest = state
        .starter_cards()
        .into_iter()
        .find(|card| card.starter.name == "std.maintenance_digest")
        .unwrap();
    assert!(digest.runnable && digest.previewable);

    // One pending workspace hook plus one pending alpha schedule.
    assert_eq!(state.pending_approval_count(), 2);
    assert_eq!(state.tab_badge(Tab::Automations), Some(2));
    assert_eq!(state.approval_attention_count(), 1);
    // Narrowed to beta, the alpha proposal hides but the workspace one stays.
    state.toggle_project("beta");
    assert_eq!(state.pending_approval_count(), 1);
    assert_eq!(state.approval_attention_count(), 1);

    let tripped = state
        .snapshot
        .hooks
        .iter()
        .find(|hook| hook.name == "flaky")
        .unwrap();
    assert!(tripped.disabled_reason.is_some());
    let action = slateyard_ui::automations::hook_action(tripped);
    assert_eq!(action.label, "Enable");
    let pending = state
        .snapshot
        .hooks
        .iter()
        .find(|hook| hook.name == "std-review_flag")
        .unwrap();
    assert_eq!(
        slateyard_ui::automations::hook_action(pending).label,
        "Approve"
    );
    let running = state.snapshot.schedules.first().unwrap();
    assert_eq!(
        slateyard_ui::automations::schedule_action(running).label,
        "Pause"
    );
}

fn feed_seqs(feed: &ActivityFeed) -> Vec<u64> {
    feed.events
        .iter()
        .map(|event| event.event.seq.get())
        .collect()
}

#[test]
fn activity_feed_drains_bursts_in_ascending_batches_without_gaps() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let mock = spawn_daemon(&socket);
    let client = SlateyardClient::new(&socket);
    append_events(&mock.events, 250);

    // First load: the newest page only, cursor at the newest event.
    let mut feed = ActivityFeed::default();
    let delta = drain_activity(&client, feed.feed_cursor, None).unwrap();
    assert!(delta.reset);
    assert_eq!(feed.apply(delta), 80);
    assert_eq!(feed.feed_cursor, Some(EventSeq::new(250)));
    assert_eq!(feed.events.first().unwrap().event.seq, EventSeq::new(250));
    assert_eq!(feed.events.last().unwrap().event.seq, EventSeq::new(171));

    // A burst far larger than one batch: every event after the cursor arrives, in order.
    append_events(&mock.events, 450);
    mock.requests.lock().unwrap().clear();
    let delta = drain_activity(&client, feed.feed_cursor, None).unwrap();
    assert!(!delta.reset && !delta.more);
    let seqs: Vec<u64> = delta.events.iter().map(|e| e.event.seq.get()).collect();
    assert_eq!(seqs, (251..=700).collect::<Vec<_>>());
    assert_eq!(delta.cursor, EventSeq::new(700));
    assert_eq!(
        mock.events_requests(),
        [
            (Some(250), Some(FEED_BATCH_LIMIT)),
            (Some(450), Some(FEED_BATCH_LIMIT)),
            (Some(650), Some(FEED_BATCH_LIMIT))
        ]
    );
    feed.apply(delta);
    assert_eq!(feed.feed_cursor, Some(EventSeq::new(700)));
    assert_eq!(feed.events.len(), FEED_CAPACITY);
    assert_eq!(feed_seqs(&feed), (501..=700).rev().collect::<Vec<_>>());

    // Quiet: nothing new, cursor unchanged.
    let delta = drain_activity(&client, feed.feed_cursor, None).unwrap();
    assert!(delta.events.is_empty());
    assert_eq!(feed.apply(delta), 0);
    assert_eq!(feed.feed_cursor, Some(EventSeq::new(700)));

    // Re-applying the same events never duplicates them.
    let replay = drain_activity(&client, Some(EventSeq::new(690)), None).unwrap();
    assert_eq!(replay.events.len(), 10);
    assert_eq!(feed.apply(replay), 0);
    assert_eq!(feed.events.len(), FEED_CAPACITY);
    let unique: BTreeSet<u64> = feed_seqs(&feed).into_iter().collect();
    assert_eq!(unique.len(), FEED_CAPACITY);
}

#[test]
fn activity_feed_drain_is_bounded_and_resumes_where_it_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let mock = spawn_daemon(&socket);
    let client = SlateyardClient::new(&socket);
    let per_drain = u64::from(FEED_BATCH_LIMIT) * u64::try_from(FEED_MAX_BATCHES).unwrap();
    append_events(&mock.events, per_drain + 5);

    let first = drain_activity(&client, Some(EventSeq::new(0)), None).unwrap();
    assert!(first.more, "the batch cap stops one drain");
    assert_eq!(first.cursor, EventSeq::new(per_drain));
    assert_eq!(first.events.len(), usize::try_from(per_drain).unwrap());
    let second = drain_activity(&client, Some(first.cursor), None).unwrap();
    assert!(!second.more);
    let seqs: Vec<u64> = second.events.iter().map(|e| e.event.seq.get()).collect();
    assert_eq!(seqs, (per_drain + 1..=per_drain + 5).collect::<Vec<_>>());
}

#[test]
fn activity_feed_survives_a_reconnect_without_dropping_events() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let client = SlateyardClient::new(&socket);
    let mut feed = ActivityFeed::default();
    feed.apply(slateyard_ui::activity::ActivityDelta {
        events: vec![fleet_event(10, Some("alpha"), "card.posted", Some(2))],
        cursor: EventSeq::new(10),
        reset: true,
        more: false,
        scope: None,
    });

    // The daemon is down: the drain fails and the cursor stays put.
    assert!(drain_activity(&client, feed.feed_cursor, None).is_err());
    assert_eq!(feed.feed_cursor, Some(EventSeq::new(10)));

    // Back up with events that landed meanwhile (including some the feed already has).
    let mock = Arc::new(Mock::default());
    append_events(&mock.events, 40);
    spawn_mock(&socket, Arc::clone(&mock));
    let delta = drain_activity(&client, feed.feed_cursor, None).unwrap();
    assert!(!delta.reset);
    feed.apply(delta);
    assert_eq!(feed.feed_cursor, Some(EventSeq::new(40)));
    assert_eq!(feed_seqs(&feed), (10..=40).rev().collect::<Vec<_>>());
}

#[test]
fn activity_feed_restarts_when_the_daemon_log_is_behind_it() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let mock = spawn_daemon(&socket);
    let client = SlateyardClient::new(&socket);
    append_events(&mock.events, 5);

    let mut feed = ActivityFeed::default();
    feed.apply(slateyard_ui::activity::ActivityDelta {
        events: vec![fleet_event(900, Some("beta"), "card.posted", None)],
        cursor: EventSeq::new(900),
        reset: true,
        more: false,
        scope: None,
    });
    let delta = drain_activity(&client, feed.feed_cursor, None).unwrap();
    assert!(delta.reset);
    feed.apply(delta);
    assert_eq!(feed_seqs(&feed), [5, 4, 3, 2, 1]);
    assert_eq!(feed.feed_cursor, Some(EventSeq::new(5)));
    assert!(u64::from(FEED_INITIAL_LIMIT) > 5);
}

#[test]
fn activity_feed_hides_plumbing_and_reads_a_single_project() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let mock = spawn_daemon(&socket);
    let client = SlateyardClient::new(&socket);
    mock.events.lock().unwrap().extend([
        fleet_event(1, Some("alpha"), "card.posted", Some(2)),
        fleet_event(2, Some("alpha"), "effect.enqueued", Some(2)),
        fleet_event(3, Some("alpha"), "lease.renewed", Some(2)),
        fleet_event(4, Some("beta"), "card.posted", Some(7)),
    ]);
    let mut feed = ActivityFeed {
        scope: Some("alpha".to_owned()),
        ..ActivityFeed::default()
    };
    let delta = drain_activity(&client, None, Some("alpha")).unwrap();
    feed.apply(delta);
    assert_eq!(feed_seqs(&feed), [1]);
    // The cursor still reaches the daemon's head, past the filtered-out events.
    assert_eq!(feed.feed_cursor, Some(EventSeq::new(4)));
    mock.events.lock().unwrap().extend([
        fleet_event(5, Some("beta"), "card.posted", Some(7)),
        fleet_event(6, Some("alpha"), "effect.updated", Some(2)),
    ]);
    let delta = drain_activity(&client, feed.feed_cursor, Some("alpha")).unwrap();
    assert!(delta.events.is_empty());
    feed.apply(delta);
    assert_eq!(
        feed.feed_cursor,
        Some(EventSeq::new(6)),
        "no stall behind filtered events"
    );

    // A delta read for an older selection never lands in the new feed.
    let stale = drain_activity(&client, None, None).unwrap();
    assert!(feed.set_scope(None));
    assert!(!feed.set_scope(None));
    let mut old = stale.clone();
    old.scope = Some("alpha".to_owned());
    assert_eq!(feed.apply(old), 0);
    assert_eq!(feed.apply(stale), 3);
    assert_eq!(feed_seqs(&feed), [5, 4, 1]);
}

#[test]
fn the_long_poll_waits_from_the_older_of_the_snapshot_and_feed_cursors() {
    let mut loaded = loaded(None);
    // Before the feed's first load, the poll waits from the snapshot cursor.
    assert_eq!(loaded.state.activity.feed_cursor, None);
    assert_eq!(loaded.state.wait_cursor(), EventSeq::new(PING_CURSOR));

    // The feed caught up: the poll still never waits past the snapshot.
    append_events(&loaded.mock.events, 45);
    loaded.sync_activity();
    assert_eq!(loaded.state.activity.feed_cursor, Some(EventSeq::new(45)));
    assert_eq!(loaded.state.wait_cursor(), EventSeq::new(PING_CURSOR));

    // A failed drain leaves the feed behind the snapshot. The poll must wait from the feed
    // cursor, so the unseen events wake it at once and the drain retries, instead of
    // stalling until some later event arrives.
    loaded.state.activity.feed_cursor = Some(EventSeq::new(12));
    assert_eq!(loaded.state.wait_cursor(), EventSeq::new(12));
    loaded.sync_activity();
    assert_eq!(loaded.state.activity.feed_cursor, Some(EventSeq::new(45)));
    assert_eq!(loaded.state.wait_cursor(), EventSeq::new(PING_CURSOR));
}

#[test]
fn starter_cards_target_the_workspace_registration_they_display() {
    let local = hook(
        "H-local",
        Some("beta"),
        "beta-gate",
        "std.result_gate",
        true,
        APPROVAL_APPROVED,
    );
    // Only a project-local registration: the workspace starter is not enabled.
    let cards = slateyard_ui::automations::starter_cards(std::slice::from_ref(&local), &[]);
    let gate = cards
        .iter()
        .find(|card| card.starter.name == "std.result_gate")
        .unwrap();
    assert_eq!(gate.status, StarterStatus::NotEnabled);
    assert_eq!(gate.trigger.target_label(), None);

    // A live and a pending workspace registration: the card shows the pending one and its
    // button approves exactly that one.
    let active = hook(
        "H-a",
        None,
        "gate-live",
        "std.result_gate",
        true,
        APPROVAL_APPROVED,
    );
    let pending = hook(
        "H-p",
        None,
        "gate-proposed",
        "std.result_gate",
        false,
        APPROVAL_PENDING,
    );
    let cards = slateyard_ui::automations::starter_cards(&[local, active, pending], &[]);
    let gate = cards
        .iter()
        .find(|card| card.starter.name == "std.result_gate")
        .unwrap();
    assert_eq!(gate.status, StarterStatus::PendingApproval);
    assert_eq!(
        gate.trigger.target_label().as_deref(),
        Some("gate-proposed (workspace)")
    );
}

#[test]
fn typed_cards_render_specialized_summaries() {
    let result = cards::card_view(
        "result",
        &json!({"commit": "0123456789abcdef", "tests_passed": 12, "tests_failed": 2, "summary": "Lease fix\nmore"}),
    );
    assert_eq!(
        cards::summary(&result),
        "commit 0123456789ab · 12 passed · 2 failed · Lease fix"
    );

    let question = cards::card_view("question", &json!({"text": "Ship it?", "to": "human"}));
    assert_eq!(cards::summary(&question), "@human: Ship it?");

    let status = cards::card_view("status", &json!({"state": "testing", "detail": "unit"}));
    assert_eq!(cards::summary(&status), "testing: unit");

    let handoff = cards::card_view(
        "handoff",
        &json!({"summary": "Ready for review", "branch": "slateyard/7-x"}),
    );
    assert_eq!(cards::summary(&handoff), "Ready for review (slateyard/7-x)");

    let denied = cards::card_view(
        "policy_denied",
        &json!({"alias": "gh-pr-create", "operation_id": "op-9", "reason": "not allowlisted"}),
    );
    assert_eq!(
        denied,
        CardView::PolicyDenied {
            alias: Some("gh-pr-create".to_owned()),
            operation_id: Some("op-9".to_owned()),
            reason: Some("not allowlisted".to_owned()),
        }
    );
    assert_eq!(
        cards::summary(&denied),
        "denied gh-pr-create (op op-9): not allowlisted"
    );

    let custom = cards::card_view("bench", &json!({"ns": 12, "name": "claim"}));
    let CardView::Json { pretty } = &custom else {
        panic!("custom cards render as JSON");
    };
    assert!(pretty.contains("\"ns\": 12"));
    assert_eq!(cards::summary(&custom), r#"{ "name": "claim", "ns": 12 }"#);
}

fn group_shape(state: &UiState, now: Instant) -> Vec<(String, Vec<String>)> {
    state
        .thread_groups(now)
        .into_iter()
        .map(|group| {
            (
                group.label,
                group
                    .rows
                    .iter()
                    .map(|row| format!("{}#{}", row.board, row.number))
                    .collect(),
            )
        })
        .collect()
}

fn touch(state: &mut UiState, board: &str, value: u64, updated_at_ms: i64) {
    let item = state
        .snapshot
        .threads
        .iter_mut()
        .find(|item| item.board == board && item.thread.number == number(value))
        .unwrap();
    item.thread.updated_at_ms = updated_at_ms;
}

#[test]
fn claim_filter_narrows_rows_locally() {
    let mut loaded = loaded(None);
    let now = loaded.started_at;
    let request = loaded.state.snapshot_request();
    assert_eq!(loaded.state.claim_filter, ClaimFilter::All);
    assert_eq!(
        ClaimFilter::ALL.map(ClaimFilter::label),
        ["any", "claimed", "unclaimed"]
    );

    loaded.state.set_claim_filter(ClaimFilter::Claimed);
    assert_eq!(
        thread_refs(&loaded.state, now),
        ["beta#7", "beta#8", "alpha#2"]
    );
    loaded.state.set_claim_filter(ClaimFilter::Unclaimed);
    assert_eq!(thread_refs(&loaded.state, now), ["alpha#3"]);
    assert_eq!(
        loaded.state.snapshot_request(),
        request,
        "the claim filter never reloads"
    );

    // Done and cancelled threads hold no lease, so `claimed` empties them.
    loaded.state.set_state_filter(StateFilter::All);
    loaded.refresh();
    assert_eq!(
        thread_refs(&loaded.state, now),
        ["alpha#3", "beta#9", "beta#10"]
    );
    loaded.state.set_claim_filter(ClaimFilter::Claimed);
    assert_eq!(thread_refs(&loaded.state, now).len(), 3);
    loaded.state.set_claim_filter(ClaimFilter::All);
    assert_eq!(thread_refs(&loaded.state, now).len(), 6);
}

#[test]
fn grouping_orders_groups_by_recency_then_name() {
    let mut loaded = loaded(None);
    let now = loaded.started_at;
    assert_eq!(loaded.state.group_by, GroupBy::Recent);
    assert_eq!(
        GroupBy::ALL.map(GroupBy::label),
        ["recent", "by project", "by channel"]
    );
    let recent = loaded.state.thread_groups(now);
    assert_eq!(recent.len(), 1);
    assert_eq!(recent.first().unwrap().key, None);
    assert_eq!(recent.first().unwrap().rows.len(), 4);

    // Every fixture thread was updated at the same instant, so names break the tie.
    loaded.state.set_group_by(GroupBy::Project);
    assert_eq!(
        group_shape(&loaded.state, now),
        [
            (
                "alpha".to_owned(),
                vec!["alpha#2".to_owned(), "alpha#3".to_owned()]
            ),
            (
                "beta".to_owned(),
                vec!["beta#7".to_owned(), "beta#8".to_owned()]
            ),
        ]
    );
    loaded.state.set_group_by(GroupBy::Channel);
    let labels: Vec<String> = group_shape(&loaded.state, now)
        .into_iter()
        .map(|(label, _)| label)
        .collect();
    assert_eq!(labels, ["#backend", "#docs", "#frontend"]);
    let keys: Vec<Option<String>> = loaded
        .state
        .thread_groups(now)
        .into_iter()
        .map(|group| group.key)
        .collect();
    assert_eq!(
        keys,
        [
            Some("backend".to_owned()),
            Some("docs".to_owned()),
            Some("frontend".to_owned())
        ]
    );

    // The most recently updated group comes first.
    touch(&mut loaded.state, "beta", 8, 50);
    let labels: Vec<String> = group_shape(&loaded.state, now)
        .into_iter()
        .map(|(label, _)| label)
        .collect();
    assert_eq!(labels, ["#frontend", "#backend", "#docs"]);
    loaded.state.set_group_by(GroupBy::Project);
    let shape = group_shape(&loaded.state, now);
    assert_eq!(shape.first().unwrap().0, "beta");

    // Grouping composes with the claim filter and drops empty groups.
    loaded.state.set_claim_filter(ClaimFilter::Unclaimed);
    assert_eq!(
        group_shape(&loaded.state, now),
        [("alpha".to_owned(), vec!["alpha#3".to_owned()])]
    );
}

#[test]
fn kpi_summary_counts_the_workspace_within_the_project_chips() {
    let mut loaded = loaded(None);
    assert_eq!(
        loaded.state.kpi_summary(),
        KpiSummary {
            active_leases: 3,
            open_threads: 4,
            unclaimed_threads: 1,
            attention: 4,
            automations_active: 2,
            pending_approvals: 2,
            active_projects: 2,
            total_projects: 2,
            projects_count_open_threads: true,
        }
    );

    // The search narrows rows, never the pulse.
    loaded.state.search_query = "nothing matches this".to_owned();
    assert_eq!(loaded.state.kpi_summary().active_leases, 3);
    loaded.state.search_query.clear();

    // Done threads cannot tell which projects have open work, so only leases count.
    loaded.state.set_state_filter(StateFilter::Done);
    loaded.refresh();
    let done = loaded.state.kpi_summary();
    assert_eq!(
        done.open_threads, 4,
        "the daemon counts open threads anyway"
    );
    assert!(!done.projects_count_open_threads);
    assert_eq!((done.active_projects, done.total_projects), (2, 2));

    // One chip: leases, threads, attention, and automations narrow to it, while workspace
    // items still count.
    loaded.state.set_state_filter(StateFilter::Open);
    loaded.state.toggle_project("alpha");
    loaded.refresh();
    assert_eq!(
        loaded.state.kpi_summary(),
        KpiSummary {
            active_leases: 1,
            open_threads: 2,
            unclaimed_threads: 1,
            attention: 2,
            automations_active: 1,
            pending_approvals: 2,
            active_projects: 1,
            total_projects: 1,
            projects_count_open_threads: true,
        }
    );
}

fn indicator(state: &UiState, name: &str) -> ProjectIndicator {
    state
        .project_indicators()
        .into_iter()
        .find(|indicator| indicator.name == name)
        .unwrap()
}

#[test]
fn project_chips_show_live_dots_and_only_honest_open_counts() {
    let mut loaded = loaded(None);
    let alpha = indicator(&loaded.state, "alpha");
    assert_eq!(
        alpha,
        ProjectIndicator {
            name: "alpha".to_owned(),
            selected: false,
            leases: 1,
            open_threads: Some(2),
        }
    );
    assert!(alpha.live());
    assert_eq!(alpha.open_badge(), Some(2));
    let beta = indicator(&loaded.state, "beta");
    assert_eq!((beta.leases, beta.open_threads), (2, Some(2)));

    // `all` still lists every open thread, so the counts hold.
    loaded.state.set_state_filter(StateFilter::All);
    loaded.refresh();
    assert_eq!(indicator(&loaded.state, "beta").open_threads, Some(2));

    // Done or cancelled lists cannot count open threads: no pill, never a false zero. The
    // live dot comes from the status read and stays.
    for filter in [StateFilter::Done, StateFilter::Cancelled] {
        loaded.state.set_state_filter(filter);
        loaded.refresh();
        for name in ["alpha", "beta"] {
            let chip = indicator(&loaded.state, name);
            assert_eq!(chip.open_threads, None, "{name} under {filter:?}");
            assert_eq!(chip.open_badge(), None);
            assert!(chip.live());
        }
    }

    // A project outside the loaded selection has no count either.
    loaded.state.set_state_filter(StateFilter::Open);
    loaded.state.toggle_project("alpha");
    loaded.refresh();
    let alpha = indicator(&loaded.state, "alpha");
    assert!(alpha.selected);
    assert_eq!(alpha.open_threads, Some(2));
    let beta = indicator(&loaded.state, "beta");
    assert!(!beta.selected);
    assert_eq!(beta.open_threads, None);
    assert_eq!(beta.leases, 2);

    // A list cut by the daemon's limit cannot count either.
    loaded.state.snapshot.thread_total = 5_000;
    assert_eq!(indicator(&loaded.state, "alpha").open_threads, None);

    // A known zero shows no pill and an idle project shows no dot.
    let idle = ProjectIndicator {
        name: "idle".to_owned(),
        selected: false,
        leases: 0,
        open_threads: Some(0),
    };
    assert!(!idle.live());
    assert_eq!(idle.open_badge(), None);
}

#[test]
fn activity_filter_keeps_one_category_of_events() {
    let mut loaded = loaded(None);
    loaded.mock.events.lock().unwrap().extend([
        fleet_event(1, Some("alpha"), "card.posted", Some(2)),
        fleet_event(2, Some("alpha"), "lease.claimed", Some(2)),
        fleet_event(3, Some("beta"), "thread.created", Some(7)),
        fleet_event(4, Some("beta"), "hook.failed", None),
        fleet_event(5, None, "schedule.tick", None),
        fleet_event(6, None, "script.published", None),
        fleet_event(7, Some("beta"), "label.added", Some(7)),
    ]);
    loaded.sync_activity();
    let kinds = |state: &UiState| -> Vec<String> {
        state
            .visible_activity()
            .iter()
            .map(|event| event.event.kind.clone())
            .collect()
    };
    assert_eq!(loaded.state.activity_filter, ActivityFilter::All);
    assert_eq!(kinds(&loaded.state).len(), 7);
    assert_eq!(
        ActivityFilter::ALL.map(ActivityFilter::label),
        ["all", "cards", "leases", "automations"]
    );
    for (filter, expected) in [
        (ActivityFilter::Cards, vec!["card.posted"]),
        (
            ActivityFilter::Leases,
            vec!["thread.created", "lease.claimed"],
        ),
        (
            ActivityFilter::Automations,
            vec!["script.published", "schedule.tick", "hook.failed"],
        ),
    ] {
        loaded.state.set_activity_filter(filter);
        assert_eq!(kinds(&loaded.state), expected, "{filter:?}");
    }

    // The category composes with the project chips (which restart the feed) and the search.
    loaded.state.toggle_project("alpha");
    loaded.sync_activity();
    loaded.state.set_activity_filter(ActivityFilter::Leases);
    assert_eq!(kinds(&loaded.state), ["lease.claimed"]);
    loaded.state.search_query = "nothing".to_owned();
    assert!(kinds(&loaded.state).is_empty());

    assert!(!ActivityFilter::Cards.matches("cards.weird"));
    assert!(!ActivityFilter::Leases.matches("leases"));
    assert!(ActivityFilter::All.matches("anything"));
}

#[test]
fn new_thread_drafts_validate_and_pick_the_default_project() {
    let mut state = loaded(None).state;
    assert_eq!(state.default_new_thread_project().as_deref(), Some("alpha"));
    state.toggle_project("beta");
    assert_eq!(state.default_new_thread_project().as_deref(), Some("beta"));
    state.toggle_project("alpha");
    assert_eq!(
        state.default_new_thread_project().as_deref(),
        Some("alpha"),
        "several chips fall back to the first project"
    );
    assert!(!state.composer_open);
    assert_eq!(
        UiState::new(None, Instant::now()).default_new_thread_project(),
        None
    );

    let draft = NewThreadDraft {
        project: " beta ".to_owned(),
        title: "  Fix the chips ".to_owned(),
        channel: " #frontend ".to_owned(),
        labels: "ui, bug,,ui , ".to_owned(),
    };
    assert_eq!(
        draft.request(),
        Ok(NewThreadRequest {
            board: "beta".to_owned(),
            channel: Some("frontend".to_owned()),
            title: "Fix the chips".to_owned(),
            labels: vec!["ui".to_owned(), "bug".to_owned()],
        })
    );
    let blank_channel = NewThreadDraft {
        channel: "  ".to_owned(),
        ..draft.clone()
    };
    assert_eq!(blank_channel.request().unwrap().channel, None);
    let untitled = NewThreadDraft {
        title: "   ".to_owned(),
        ..draft.clone()
    };
    assert_eq!(untitled.request(), Err("A title is required.".to_owned()));
    let homeless = NewThreadDraft {
        project: String::new(),
        ..draft
    };
    assert_eq!(homeless.request(), Err("Pick a project.".to_owned()));
    assert!(parse_labels("").is_empty());
    assert_eq!(parse_labels(" a ,b,a"), ["a", "b"]);
}

#[test]
fn opening_a_new_thread_resolves_a_blank_channel() {
    let loaded = loaded(None);
    let client = &loaded.client;
    let request = |board: &str, channel: Option<&str>| NewThreadRequest {
        board: board.to_owned(),
        channel: channel.map(str::to_owned),
        title: "Fix the chips".to_owned(),
        labels: vec!["ui".to_owned()],
    };
    assert_eq!(
        default_channel(&channels("alpha")).as_deref(),
        Some("general")
    );
    assert_eq!(
        default_channel(&channels("beta")).as_deref(),
        Some("backend")
    );
    assert_eq!(default_channel(&[]), None);

    let thread = open_new_thread(client, &request("alpha", None)).unwrap();
    assert_eq!(thread.channel_name, "general");
    assert_eq!(thread.title, "Fix the chips");
    assert_eq!(thread.labels, ["ui"]);
    let thread = open_new_thread(client, &request("beta", None)).unwrap();
    assert_eq!(thread.channel_name, "backend");
    let thread = open_new_thread(client, &request("beta", Some("frontend"))).unwrap();
    assert_eq!(thread.channel_name, "frontend");
    let error = open_new_thread(client, &request("ghost", None)).unwrap_err();
    assert_eq!(error.code(), ErrorCode::NotFound);

    let calls: Vec<String> = loaded
        .mock
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter_map(|request| match request {
            Request::ListChannels { board } => Some(format!("channels {board}")),
            Request::CreateThread { board, channel, .. } => {
                Some(format!("create {board}/{channel}"))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        calls,
        [
            "channels alpha",
            "create alpha/general",
            "channels beta",
            "create beta/backend",
            "create beta/frontend",
            "channels ghost",
        ],
        "a named channel skips the lookup, and no project means no thread"
    );
}

/// Open `target` in the Thread view and return the loaded thread.
fn opened(loaded: &mut Loaded, target: &ThreadRef) -> Thread {
    loaded.state.open_thread(&target.board, target.number);
    loaded.refresh();
    loaded.state.selected_detail().unwrap().thread.clone()
}

#[test]
fn the_thread_view_offers_the_action_that_fits_the_thread() {
    let mut loaded = loaded(None);
    for (target, action, blocked) in [
        (thread_ref("alpha", 3), ThreadAction::Cancel, None),
        (
            thread_ref("beta", 7),
            ThreadAction::Cancel,
            Some("claude-1 holds the lease; cancel once it is released or expires"),
        ),
        (thread_ref("beta", 9), ThreadAction::Reopen, None),
        (thread_ref("beta", 10), ThreadAction::Reopen, None),
    ] {
        let thread = opened(&mut loaded, &target);
        let offered = ThreadAction::for_state(thread.state);
        assert_eq!(offered, action, "{}", target.label());
        assert_eq!(
            offered.blocked(&thread).as_deref(),
            blocked,
            "{}",
            target.label()
        );
    }
}

#[test]
fn cancelling_and_reopening_a_thread_updates_every_view() {
    let mut loaded = loaded(None);
    let target = thread_ref("alpha", 3);
    opened(&mut loaded, &target);
    loaded.sync_activity();
    let open_before = loaded.state.open_thread_count();

    let result = ThreadAction::Cancel.run(&loaded.client, &target);
    assert_eq!(
        ThreadAction::Cancel.notice(&target, &result),
        "Cancelled alpha#3."
    );
    loaded.refresh();
    loaded.sync_activity();
    let thread = loaded.state.selected_detail().unwrap().thread.clone();
    assert_eq!(thread.state, ThreadState::Cancelled);
    assert_eq!(ThreadAction::for_state(thread.state), ThreadAction::Reopen);
    assert_eq!(
        loaded.state.open_thread_count(),
        open_before.checked_sub(1).unwrap()
    );
    assert!(!thread_refs(&loaded.state, loaded.started_at).contains(&target.label()));

    let result = ThreadAction::Reopen.run(&loaded.client, &target);
    assert_eq!(
        ThreadAction::Reopen.notice(&target, &result),
        "Reopened alpha#3."
    );
    loaded.refresh();
    loaded.sync_activity();
    let thread = loaded.state.selected_detail().unwrap().thread.clone();
    assert_eq!(ThreadAction::for_state(thread.state), ThreadAction::Cancel);
    assert_eq!(loaded.state.open_thread_count(), open_before);

    // Both events reach the feed, under the filter that covers thread events.
    loaded.state.set_activity_filter(ActivityFilter::Leases);
    let summaries: Vec<String> = loaded
        .state
        .visible_activity()
        .into_iter()
        .map(event_summary)
        .collect();
    assert_eq!(
        summaries,
        [
            "reopened the thread (was cancelled)",
            "cancelled the thread"
        ]
    );

    let requests = loaded.mock.requests.lock().unwrap();
    assert!(requests.iter().any(|request| matches!(
        request,
        Request::CancelThread { board, thread, reason: None }
            if board == "alpha" && *thread == number(3)
    )));
    drop(requests);
}

#[test]
fn refused_thread_actions_explain_themselves() {
    let loaded = loaded(None);
    // An agent claimed the thread after the last snapshot, so the button was still enabled.
    let claimed = thread_ref("beta", 7);
    let result = ThreadAction::Cancel.run(&loaded.client, &claimed);
    assert_eq!(result.as_ref().unwrap_err().code(), ErrorCode::LeaseHeld);
    assert_eq!(
        ThreadAction::Cancel.notice(&claimed, &result),
        "Cancelling beta#7 failed: thread has a live lease"
    );

    // The thread was finished after the last snapshot.
    let done = thread_ref("beta", 9);
    let result = ThreadAction::Cancel.run(&loaded.client, &done);
    assert_eq!(result.unwrap_err().code(), ErrorCode::InvalidInput);

    let missing = thread_ref("beta", 99);
    let result = ThreadAction::Reopen.run(&loaded.client, &missing);
    assert_eq!(
        ThreadAction::Reopen.notice(&missing, &result),
        "Reopening beta#99 failed: no such thread"
    );
}

fn stats_requests(mock: &Mock) -> Vec<(Vec<String>, Option<u32>)> {
    mock.requests
        .lock()
        .unwrap()
        .iter()
        .filter_map(|request| match request {
            Request::WorkspaceStats { boards, days } => Some((boards.clone(), *days)),
            _ => None,
        })
        .collect()
}

#[test]
fn stats_tab_loads_statistics_scoped_to_the_project_chips() {
    assert_eq!(Tab::ALL.len(), 6);
    assert_eq!(Tab::ALL.last(), Some(&Tab::Stats));
    let labels: Vec<&str> = Tab::ALL.iter().map(|tab| tab.label()).collect();
    assert_eq!(
        labels,
        [
            "Overview",
            "Thread",
            "Attention",
            "Sessions",
            "Automations",
            "Stats"
        ]
    );

    let mut loaded = loaded(None);
    assert_eq!(loaded.state.tab_badge(Tab::Stats), None);
    assert_eq!(loaded.state.tab_label(Tab::Stats), "Stats");
    let stats = loaded.state.stats().unwrap();
    assert_eq!(stats.days, 14);
    assert_eq!(stats.daily.len(), 14);
    assert_eq!(stats.projects.len(), 2);
    assert_eq!(stats_requests(&loaded.mock), [(Vec::new(), Some(14))]);

    // Clicking a project row toggles its chip; the next load narrows the statistics.
    loaded.state.tab = Tab::Stats;
    loaded.state.toggle_project("alpha");
    loaded.refresh();
    assert_eq!(loaded.state.tab, Tab::Stats);
    let stats = loaded.state.stats().unwrap();
    assert_eq!(stats.projects.len(), 1);
    assert_eq!(stats.projects[0].board, "alpha");
    assert_eq!(
        stats_requests(&loaded.mock).last().cloned(),
        Some((vec!["alpha".to_owned()], Some(14)))
    );
    let headline = slateyard_ui::stats::Headline::of(&stats.totals);
    assert_eq!(headline.threads_total, 6);
    assert_eq!(headline.lease_completion, Some(75));

    // A daemon without statistics still serves every other view.
    loaded
        .mock
        .no_stats
        .store(true, std::sync::atomic::Ordering::SeqCst);
    loaded.refresh();
    assert!(loaded.state.stats().is_none());
    assert_eq!(loaded.state.snapshot.attention.len(), 4);
}

fn new_question(board: &str, thread: u64, created_at_ms: i64) -> AttentionItem {
    AttentionItem {
        board: Some(board.to_owned()),
        thread: Some(number(thread)),
        kind: "question".to_owned(),
        summary: "question from t3-agent: Deploy now?".to_owned(),
        created_at_ms,
        actor: Some("t3-agent".to_owned()),
        choices: Some(vec!["Deploy".to_owned(), "Wait".to_owned()]),
        ..AttentionItem::default()
    }
}

fn new_approval(name: &str, created_at_ms: i64) -> AttentionItem {
    AttentionItem {
        board: None,
        thread: None,
        kind: "approval_pending".to_owned(),
        summary: format!("schedule {name} proposed by codex-2 waits for an operator's approval"),
        created_at_ms,
        actor: Some("codex-2".to_owned()),
        target_name: Some(name.to_owned()),
        target_kind: Some("schedule".to_owned()),
        ..AttentionItem::default()
    }
}

#[test]
fn notifications_skip_the_first_snapshot_and_fire_for_new_questions_and_approvals() {
    let mut loaded = loaded(None);
    // Startup never replays what was already waiting.
    assert!(loaded.state.toasts.is_empty());
    assert!(loaded.state.take_desktop_notices().is_empty());
    assert!(loaded.state.notifications_enabled);
    loaded.refresh();
    assert!(loaded.state.toasts.is_empty(), "nothing new, nothing shown");

    let question = new_question("alpha", 2, 20);
    let failure = AttentionItem {
        kind: "hook_failed".to_owned(),
        thread: None,
        created_at_ms: 21,
        ..new_question("alpha", 2, 21)
    };
    let approval = new_approval("nightly", 22);
    loaded.mock.extra_attention.lock().unwrap().extend([
        question.clone(),
        failure,
        approval.clone(),
    ]);
    loaded.refresh();
    let keys: Vec<&str> = loaded
        .state
        .toasts
        .iter()
        .map(|toast| toast.key.as_str())
        .collect();
    assert_eq!(keys, [attention_key(&question), attention_key(&approval)]);
    assert!(!loaded.state.toasts[0].is_approval());
    assert!(loaded.state.toasts[1].is_approval());
    let notices = loaded.state.take_desktop_notices();
    let titles: Vec<&str> = notices.iter().map(|notice| notice.title.as_str()).collect();
    assert_eq!(
        titles,
        ["t3-agent asks on alpha#2", "Approve schedule on workspace?"]
    );
    assert!(loaded.state.take_desktop_notices().is_empty(), "taken once");

    // The same items never notify twice.
    loaded.refresh();
    assert_eq!(loaded.state.toasts.len(), 2);
    assert!(loaded.state.take_desktop_notices().is_empty());

    // With desktop notifications off, toasts still show but nothing is queued.
    loaded.state.set_notifications(false);
    loaded
        .mock
        .extra_attention
        .lock()
        .unwrap()
        .push(new_question("beta", 7, 30));
    loaded.refresh();
    assert_eq!(loaded.state.toasts.len(), 3);
    assert!(loaded.state.take_desktop_notices().is_empty());

    // Dismissing closes one toast; an answered item closes its own; at most MAX_TOASTS stay.
    loaded.state.dismiss_toast(&attention_key(&approval));
    assert_eq!(loaded.state.toasts.len(), 2);
    loaded
        .mock
        .extra_attention
        .lock()
        .unwrap()
        .retain(|item| item != &question);
    loaded.refresh();
    assert_eq!(loaded.state.toasts.len(), 1);
    loaded
        .mock
        .extra_attention
        .lock()
        .unwrap()
        .extend((40..45).map(|at| new_question("beta", 8, at)));
    loaded.refresh();
    assert_eq!(loaded.state.toasts.len(), MAX_TOASTS);
    assert_eq!(
        loaded
            .state
            .toasts
            .last()
            .map(|toast| toast.item.created_at_ms),
        Some(44),
        "the newest toasts stay"
    );
}

#[test]
fn quick_respond_popup_builds_note_replies_and_forwards_to_t3_sessions() {
    let mut loaded = loaded(None);
    let attention = loaded.state.snapshot.attention.clone();
    let question = attention
        .iter()
        .find(|item| item.kind == "question")
        .unwrap();
    let approval = attention
        .iter()
        .find(|item| item.kind == "approval_pending")
        .unwrap();
    assert!(
        !loaded.state.open_respond(approval),
        "approvals have no thread"
    );
    assert!(loaded.state.respond.is_none());
    assert!(loaded.state.open_respond(question));
    let popup = loaded.state.respond.clone().unwrap();
    assert_eq!(popup.label(), "beta#7");
    assert_eq!(popup.actor.as_deref(), Some("claude-1"));
    assert_eq!(popup.choices, ["v1", "v2"]);
    assert!(popup.draft.is_empty() && !popup.sending && popup.error.is_none());

    // beta#7 runs in tmux, so nothing is forwarded.
    let state = &loaded.state;
    let choice = state
        .quick_reply(
            "beta",
            number(7),
            Some("claude-1"),
            &ReplyAction::Choice(" v2 ".to_owned()),
        )
        .unwrap();
    assert_eq!(
        choice.data,
        json!({"text": "v2", "to": "claude-1", "reaction": "v2"})
    );
    assert_eq!(choice.forward, None);
    let labels: Vec<&str> = Reaction::ALL.iter().map(|r| r.label()).collect();
    assert_eq!(
        labels,
        ["👍 Approved", "👎 Not approved", "✅ Go ahead", "⏸ Hold"]
    );
    let held = state
        .quick_reply(
            "beta",
            number(7),
            Some("claude-1"),
            &ReplyAction::Reaction(Reaction::Hold),
        )
        .unwrap();
    assert_eq!(held.data["reaction"], "hold");
    assert_eq!(held.data["to"], "claude-1");
    assert_eq!(
        state.quick_reply(
            "beta",
            number(7),
            None,
            &ReplyAction::Custom("  ".to_owned())
        ),
        Err("Write a reply first.".to_owned())
    );

    // alpha#2 is held by a T3 Code session, which gets the reply too.
    assert!(state.has_t3_session("alpha", number(2)));
    assert!(!state.has_t3_session("alpha", number(3)));
    let custom = state
        .quick_reply(
            "alpha",
            number(2),
            None,
            &ReplyAction::Custom("Use the staging cluster.".to_owned()),
        )
        .unwrap();
    assert_eq!(custom.data, json!({"text": "Use the staging cluster."}));
    assert_eq!(
        custom.forward.as_deref(),
        Some("Reply on Slateyard thread alpha#2: Use the staging cluster.")
    );
    let approved = state
        .quick_reply(
            "alpha",
            number(2),
            Some("t3-agent"),
            &ReplyAction::Reaction(Reaction::Approved),
        )
        .unwrap();
    assert_eq!(
        approved.data,
        json!({"text": "Approved.", "to": "t3-agent", "reaction": "approved"})
    );
    assert_eq!(
        approved.forward.as_deref(),
        Some("Reply on Slateyard thread alpha#2: Approved.")
    );
}

#[test]
fn opening_the_popup_from_a_toast_closes_it() {
    let mut loaded = loaded(None);
    loaded
        .mock
        .extra_attention
        .lock()
        .unwrap()
        .push(new_question("alpha", 2, 50));
    loaded.refresh();
    let toast = loaded.state.toasts[0].clone();
    assert!(loaded.state.open_respond(&toast.item));
    assert!(loaded.state.toasts.is_empty());
    assert_eq!(
        loaded.state.respond.as_ref().unwrap().choices,
        ["Deploy", "Wait"]
    );
}

#[test]
fn attention_items_carry_actor_choices_and_approval_targets() {
    let loaded = loaded(None);
    let approval = loaded
        .state
        .visible_attention()
        .into_iter()
        .find(|item| item.kind == "approval_pending")
        .cloned()
        .unwrap();
    assert_eq!(approval.target_kind.as_deref(), Some("hook"));
    assert_eq!(approval.target_name.as_deref(), Some("std-review_flag"));
    assert_eq!(approval.actor.as_deref(), Some("codex-2"));
    // The additive fields stay off the wire when absent.
    let plain = serde_json::to_value(AttentionItem::default()).unwrap();
    assert!(plain.get("choices").is_none() && plain.get("target_kind").is_none());
    let old: AttentionItem = serde_json::from_value(json!({
        "board": "beta", "thread": 7, "kind": "question", "summary": "x", "created_at_ms": 1
    }))
    .unwrap();
    assert_eq!(old.choices, None);
}

#[test]
fn doc_comments_lead_the_inspected_script() {
    let source = "\n-- Finish a thread: post a result and release the lease.\n--\n--- Args: { thread = n }\nlocal x = 1\n-- not part of it\nreturn x\n";
    assert_eq!(
        doc_summary(source).as_deref(),
        Some("Finish a thread: post a result and release the lease.\n\nArgs: { thread = n }")
    );
    assert_eq!(doc_summary("return function() end"), None);
    assert_eq!(doc_summary("--[[ block ]]\nreturn 1"), None);
    assert_eq!(doc_summary("--\n--\nreturn 1"), None);
}

#[test]
fn question_and_note_cards_show_choices_mentions_and_reactions() {
    let question = cards::card_view(
        "question",
        &json!({"text": "Port?", "to": "human", "context": "8080 is busy", "choices": ["8081", "9090"]}),
    );
    let CardView::Question {
        to,
        context,
        choices,
        ..
    } = &question
    else {
        panic!("questions render as questions");
    };
    assert_eq!(to.as_deref(), Some("human"));
    assert_eq!(context.as_deref(), Some("8080 is busy"));
    assert_eq!(choices, &["8081", "9090"]);
    assert_eq!(cards::addressee(&question), Some("human"));
    let note = cards::card_view(
        "note",
        &json!({"text": "8081", "to": "claude-1", "reaction": "8081"}),
    );
    assert_eq!(cards::addressee(&note), Some("claude-1"));
    assert_eq!(cards::summary(&note), "[8081] 8081");
}
