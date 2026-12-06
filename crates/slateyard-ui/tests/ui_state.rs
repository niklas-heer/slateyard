//! Headless tests of the UI state layer: a real `SlateyardClient` talks to a mock daemon over a
//! Unix socket, and the resulting cross-project snapshot drives filtering, countdowns, badges,
//! the automations catalog, and the independent activity feed cursor.

#![allow(
    clippy::unwrap_used,
    reason = "fixture builders and mock daemon helpers outside #[test] functions should fail loudly"
)]

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;
use slateyard_api::{
    ActiveThreadStatus, ApiError, AttentionItem, FleetEvent, FleetThread, Request, RequestEnvelope,
    Response, ResponseEnvelope,
};
use slateyard_client::SlateyardClient;
use slateyard_model::{
    APPROVAL_APPROVED, APPROVAL_PENDING, AttemptId, Board, BoardEvent, BoardId, Card, CardId,
    ChannelId, Epoch, ErrorCode, EventSeq, Hook, HookId, HookRun, HookRunId, InstanceId,
    LatchrunSessionInfo, LeaseSummary, RunnerKind, Schedule, ScheduleId, ScheduleMode, ScheduleRun,
    ScheduleRunId, ScheduleSpec, SchemaId, ScriptId, ScriptKind, ScriptPackage, ScriptRevisionId,
    SessionHandle, SessionState, Thread, ThreadId, ThreadNumber, ThreadState, WorktreeBinding,
};
use slateyard_ui::activity::{
    ActivityFeed, FEED_BATCH_LIMIT, FEED_CAPACITY, FEED_INITIAL_LIMIT, FEED_MAX_BATCHES,
    drain_activity,
};
use slateyard_ui::automations::StarterStatus;
use slateyard_ui::cards::{self, CardView};
use slateyard_ui::lease::Urgency;
use slateyard_ui::state::{
    Connection, SnapshotRequest, StateFilter, Tab, ThreadRef, UiState, load_snapshot,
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
        },
        AttentionItem {
            board: Some("alpha".to_owned()),
            thread: Some(number(2)),
            kind: "policy_denied".to_owned(),
            summary: "Latchrun refused deploy alias".to_owned(),
            created_at_ms: 6,
        },
        AttentionItem {
            board: Some("beta".to_owned()),
            thread: None,
            kind: "hook_failed".to_owned(),
            summary: "hook notify failed".to_owned(),
            created_at_ms: 7,
        },
        AttentionItem {
            board: None,
            thread: None,
            kind: "approval_pending".to_owned(),
            summary: "hook std-review_flag waits for an operator".to_owned(),
            created_at_ms: 8,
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

/// Mock daemon state shared with the tests.
#[derive(Default)]
struct Mock {
    events: Mutex<Vec<FleetEvent>>,
    requests: Mutex<Vec<Request>>,
}

impl Mock {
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
    state: Option<ThreadState>,
    boards: &[String],
    limit: Option<u32>,
    cursor: EventSeq,
) -> Response {
    let matching: Vec<FleetThread> = fleet_threads()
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
        } => Ok(list_fleet_threads(*state, boards, *limit, cursor)),
        Request::Status { .. } => {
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
                        session_state: has_session
                            .then_some(SessionState::Exited { code: Some(1) }),
                        session_preview: has_session.then(|| "$ cargo test\nok".to_owned()),
                        thread: item.thread,
                    }
                })
                .collect();
            Ok(Response::Status {
                cursor,
                active,
                attention: attention(),
                latchrun_sessions: vec![LatchrunSessionInfo {
                    name: "work".to_owned(),
                    state: "active".to_owned(),
                    unattended: true,
                    command_scope: "exact".to_owned(),
                    cache_expires_at: None,
                    sandbox_state: None,
                }],
            })
        }
        Request::GetThread { board, thread, .. } => fleet_threads()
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
            "schedules"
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
