//! Headless tests of the UI state layer: a real `SlateyardClient` talks to a mock daemon over a
//! Unix socket, and the resulting snapshot drives filtering, countdowns, and badges.

#![allow(
    clippy::unwrap_used,
    reason = "fixture builders and mock daemon helpers outside #[test] functions should fail loudly"
)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;
use slateyard_api::{
    ActiveThreadStatus, ApiError, AttentionItem, Request, RequestEnvelope, Response,
    ResponseEnvelope,
};
use slateyard_client::SlateyardClient;
use slateyard_model::{
    AttemptId, Board, BoardId, Card, CardId, Channel, ChannelId, Epoch, ErrorCode, EventSeq, Hook,
    HookId, HookRun, HookRunId, InstanceId, LatchrunSessionInfo, LeaseSummary, RunnerKind,
    SchemaId, ScriptId, ScriptKind, ScriptPackage, ScriptRevisionId, SessionHandle, SessionState,
    Thread, ThreadId, ThreadNumber, ThreadState, WorktreeBinding,
};
use slateyard_ui::cards::{self, CardView};
use slateyard_ui::lease::Urgency;
use slateyard_ui::state::{
    AttentionScope, Connection, SnapshotRequest, StateFilter, Tab, UiState, load_snapshot,
};

const PING_CURSOR: u64 = 40;
const READ_CURSOR: u64 = 42;

fn board(name: &str) -> Board {
    Board {
        id: BoardId::new(format!("B-{name}")).unwrap(),
        name: name.to_owned(),
        repo_root: None,
        git_common_dir: None,
        created_at_ms: 1,
    }
}

fn channel(name: &str) -> Channel {
    Channel {
        id: ChannelId::new(format!("C-{name}")).unwrap(),
        board_id: BoardId::new("B-beta").unwrap(),
        name: name.to_owned(),
        default_schema_id: None,
        created_at_ms: 1,
    }
}

fn lease(actor: &str, remaining_ms: u64, with_session: bool) -> LeaseSummary {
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
        session: with_session.then(|| SessionHandle {
            kind: RunnerKind::Tmux,
            attempt_id,
            session_id: "sy-7".to_owned(),
            pane_id: Some("%1".to_owned()),
            link: None,
        }),
    }
}

fn thread(
    number: u64,
    channel_name: &str,
    state: ThreadState,
    active_lease: Option<LeaseSummary>,
) -> Thread {
    Thread {
        id: ThreadId::new(format!("T-{number}")).unwrap(),
        board_id: BoardId::new("B-beta").unwrap(),
        channel_id: ChannelId::new(format!("C-{channel_name}")).unwrap(),
        channel_name: channel_name.to_owned(),
        number: ThreadNumber::new(number).unwrap(),
        title: format!("Thread {number}"),
        external_key: None,
        state,
        last_epoch: Epoch::new(3),
        active_lease,
        labels: vec!["ui".to_owned()],
        created_at_ms: 1,
        updated_at_ms: 2,
    }
}

fn threads() -> Vec<Thread> {
    vec![
        thread(
            7,
            "backend",
            ThreadState::Open,
            Some(lease("claude-1", 200_000, true)),
        ),
        thread(
            8,
            "frontend",
            ThreadState::Open,
            Some(lease("codex-2", 90_000, false)),
        ),
        thread(9, "backend", ThreadState::Done, None),
        thread(10, "backend", ThreadState::Cancelled, None),
    ]
}

fn card(card_type: &str, data: serde_json::Value) -> Card {
    Card {
        id: CardId::new(format!("K-{card_type}")).unwrap(),
        board_id: BoardId::new("B-beta").unwrap(),
        thread_id: ThreadId::new("T-7").unwrap(),
        thread_number: ThreadNumber::new(7).unwrap(),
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
            thread: Some(ThreadNumber::new(7).unwrap()),
            kind: "question".to_owned(),
            summary: "Which schema version?".to_owned(),
            created_at_ms: 5,
        },
        AttentionItem {
            board: Some("alpha".to_owned()),
            thread: Some(ThreadNumber::new(2).unwrap()),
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
            summary: "hook sweep waits for an operator".to_owned(),
            created_at_ms: 8,
        },
    ]
}

/// Hooks fixture: one hook with one failed run, plus a run of an already removed hook.
fn hooks_response() -> Response {
    Response::Hooks {
        hooks: vec![Hook {
            id: HookId::new("H-1").unwrap(),
            board_id: Some(BoardId::new("B-beta").unwrap()),
            board: Some("beta".to_owned()),
            name: "notify".to_owned(),
            board_filter: Vec::new(),
            script_name: "review.handoff".to_owned(),
            script_revision: 3,
            script_revision_id: ScriptRevisionId::new("RV-3").unwrap(),
            script_digest: "d1g3st".to_owned(),
            event_kind: "lease.released".to_owned(),
            channel_filter: None,
            card_type_filter: None,
            label_filter: None,
            enabled: true,
            approval_status: "approved".to_owned(),
            consecutive_failures: 0,
            disabled_reason: None,
            approved_by: "human".to_owned(),
            created_at_ms: 1,
        }],
        recent_runs: vec![
            HookRun {
                id: HookRunId::new("R-2").unwrap(),
                hook_id: HookId::new("H-1").unwrap(),
                event_seq: EventSeq::new(39),
                status: "failed".to_owned(),
                error: Some("thread not found".to_owned()),
                mutations_applied: 0,
                created_at_ms: 3,
            },
            HookRun {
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

/// Answer one request the way the daemon would for the fixture board `beta`.
fn respond(request: &Request) -> Result<Response, ApiError> {
    let cursor = EventSeq::new(READ_CURSOR);
    match request {
        Request::Ping => Ok(Response::Pong {
            instance_id: InstanceId::new("I-1").unwrap(),
            cursor: EventSeq::new(PING_CURSOR),
        }),
        Request::ListBoards => Ok(Response::Boards {
            boards: vec![board("alpha"), board("beta")],
        }),
        Request::ListChannels { .. } => Ok(Response::Channels {
            channels: vec![channel("backend"), channel("frontend")],
        }),
        Request::ListThreads { .. } => Ok(Response::Threads {
            threads: threads(),
            cursor,
        }),
        Request::Status { .. } => {
            let active = threads()
                .into_iter()
                .filter(|thread| thread.active_lease.is_some())
                .map(|thread| {
                    let has_session = thread
                        .active_lease
                        .as_ref()
                        .is_some_and(|lease| lease.session.is_some());
                    ActiveThreadStatus {
                        board: "beta".to_owned(),
                        session_state: has_session
                            .then_some(SessionState::Exited { code: Some(1) }),
                        session_preview: has_session.then(|| "$ cargo test\nok".to_owned()),
                        thread,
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
        Request::GetThread { thread: number, .. } if number.get() == 7 => {
            Ok(Response::ThreadDetail {
                thread: threads().remove(0),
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
        }
        Request::GetThread { .. } => Err(ApiError::new(ErrorCode::NotFound, "no such thread")),
        Request::ListScripts { .. } => Ok(Response::Scripts {
            scripts: vec![ScriptPackage {
                id: ScriptId::new("S-1").unwrap(),
                board_id: None,
                board: None,
                name: "review.handoff".to_owned(),
                kind: ScriptKind::Runnable,
                latest_revision: 3,
                created_at_ms: 1,
            }],
        }),
        Request::ListHooks { .. } => Ok(hooks_response()),
        other => Err(ApiError::new(
            ErrorCode::Internal,
            format!("mock daemon does not handle {other:?}"),
        )),
    }
}

/// Serve the mock daemon on `socket` in a background thread, recording every request.
fn spawn_daemon(socket: &Path) -> Arc<Mutex<Vec<Request>>> {
    let listener = UnixListener::bind(socket).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let envelope: RequestEnvelope = serde_json::from_str(&line).unwrap();
            let reply = match respond(&envelope.request) {
                Ok(response) => ResponseEnvelope::ok(response),
                Err(error) => ResponseEnvelope::err(error),
            };
            log.lock().unwrap().push(envelope.request);
            let mut bytes = serde_json::to_vec(&reply).unwrap();
            bytes.push(b'\n');
            stream.write_all(&bytes).unwrap();
        }
    });
    seen
}

fn number(value: u64) -> ThreadNumber {
    ThreadNumber::new(value).unwrap()
}

#[test]
fn load_snapshot_round_trip_over_a_unix_socket() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let seen = spawn_daemon(&socket);
    let client = SlateyardClient::new(&socket);

    let snapshot = load_snapshot(
        &client,
        &SnapshotRequest {
            board: Some("beta".to_owned()),
            thread: Some(number(7)),
        },
    )
    .unwrap();

    assert_eq!(snapshot.board.as_deref(), Some("beta"));
    assert_eq!(snapshot.boards.len(), 2);
    assert_eq!(snapshot.channels.len(), 2);
    assert_eq!(snapshot.threads.len(), 4);
    assert_eq!(snapshot.active.len(), 2);
    assert_eq!(snapshot.attention.len(), 4);
    assert_eq!(snapshot.scripts.first().unwrap().name, "review.handoff");
    assert_eq!(snapshot.hooks.len(), 1);
    assert_eq!(snapshot.hook_runs.len(), 2);
    let hook_id = HookId::new("H-1").unwrap();
    assert_eq!(snapshot.runs_for_hook(&hook_id).count(), 1);
    let detail = snapshot.detail.as_ref().unwrap();
    assert_eq!(detail.thread.number, number(7));
    assert_eq!(detail.cards.len(), 2);
    // The cursor comes from the ping taken before every read, so no event can slip between
    // the snapshot and the next long poll.
    assert_eq!(snapshot.cursor, EventSeq::new(PING_CURSOR));

    let ops: Vec<&'static str> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|request| match request {
            Request::Ping => "ping",
            Request::ListBoards => "boards",
            Request::ListChannels { .. } => "channels",
            Request::ListThreads {
                channel: None,
                state: None,
                label: None,
                ..
            } => "threads",
            Request::Status { board: None } => "status",
            Request::GetThread { .. } => "thread",
            Request::ListScripts { .. } => "scripts",
            Request::ListHooks { .. } => "hooks",
            _ => "other",
        })
        .collect();
    assert_eq!(
        ops,
        [
            "ping", "boards", "channels", "threads", "status", "thread", "scripts", "hooks"
        ]
    );
}

#[test]
fn load_snapshot_falls_back_and_tolerates_missing_threads() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    spawn_daemon(&socket);
    let client = SlateyardClient::new(&socket);

    let snapshot = load_snapshot(
        &client,
        &SnapshotRequest {
            board: Some("missing".to_owned()),
            thread: Some(number(99)),
        },
    )
    .unwrap();
    assert_eq!(snapshot.board.as_deref(), Some("alpha"));
    assert!(snapshot.detail.is_none());
}

#[test]
fn load_snapshot_reports_an_unreachable_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let client = SlateyardClient::new(dir.path().join("nobody.sock"));
    let error = load_snapshot(&client, &SnapshotRequest::default()).unwrap_err();
    assert_eq!(error.code(), ErrorCode::Unavailable);
}

fn loaded_state() -> (UiState, Instant) {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    spawn_daemon(&socket);
    let client = SlateyardClient::new(&socket);
    let loaded_at = Instant::now();
    let mut state = UiState::new(Some("beta".to_owned()), loaded_at);
    state.show_thread(number(7));
    let generation = state.begin_refresh();
    let snapshot = load_snapshot(&client, &state.snapshot_request()).unwrap();
    assert!(state.apply_snapshot(generation, snapshot, loaded_at));
    (state, loaded_at)
}

#[test]
fn countdowns_drain_from_one_shared_tick_and_clamp_at_zero() {
    let (state, loaded_at) = loaded_state();

    let rows = state.thread_rows(loaded_at);
    let first = rows.first().unwrap();
    assert_eq!(first.countdown.unwrap().remaining_ms, 200_000);
    assert_eq!(first.countdown.unwrap().urgency(), Urgency::Healthy);

    let later = loaded_at + Duration::from_secs(30);
    let rows = state.thread_rows(later);
    let first = rows.first().unwrap().countdown.unwrap();
    let second = rows.get(1).unwrap().countdown.unwrap();
    assert_eq!(first.remaining_ms, 170_000);
    assert_eq!(first.urgency(), Urgency::Warning);
    assert_eq!(second.remaining_ms, 60_000);
    assert_eq!(second.urgency(), Urgency::Warning);

    let much_later = loaded_at + Duration::from_mins(10);
    let rows = state.thread_rows(much_later);
    let drained = rows.get(1).unwrap().countdown.unwrap();
    assert_eq!(drained.remaining_ms, 0);
    assert_eq!(drained.urgency(), Urgency::Expired);
    assert_eq!(drained.percent(), 0);
}

#[test]
fn board_rows_filter_by_channel_and_state() {
    let (mut state, loaded_at) = loaded_state();
    let numbers = |state: &UiState| -> Vec<u64> {
        state
            .thread_rows(loaded_at)
            .iter()
            .map(|row| row.number.get())
            .collect()
    };

    assert_eq!(numbers(&state), [7, 8]);
    state.channel_filter = Some("backend".to_owned());
    assert_eq!(numbers(&state), [7]);
    state.state_filter = StateFilter::All;
    assert_eq!(numbers(&state), [7, 9, 10]);
    state.state_filter = StateFilter::Done;
    assert_eq!(numbers(&state), [9]);
    state.state_filter = StateFilter::Cancelled;
    assert_eq!(numbers(&state), [10]);

    let row = state.thread_rows(loaded_at);
    assert!(row.first().unwrap().actor.is_none());
    state.state_filter = StateFilter::Open;
    let row = state.thread_rows(loaded_at);
    let row = row.first().unwrap();
    assert_eq!(row.actor.as_deref(), Some("claude-1"));
    assert_eq!(row.branch.as_deref(), Some("slateyard/claude-1"));
}

#[test]
fn badges_sessions_and_selection_follow_the_snapshot() {
    let (mut state, loaded_at) = loaded_state();

    assert_eq!(state.connection, Connection::Connected);
    assert_eq!(state.connection_label(), "Connected · seq #40");
    assert_eq!(state.attention_count(), 4);
    assert_eq!(state.tab_badge(Tab::Attention), Some(4));
    assert_eq!(state.visible_attention().len(), 4);
    assert!(
        state
            .visible_attention()
            .iter()
            .any(|item| item.board.as_deref() == Some("alpha"))
    );
    // A project's view keeps its own items and the workspace's.
    state.attention_scope = AttentionScope::SelectedBoard;
    assert_eq!(state.visible_attention().len(), 3);
    assert!(
        state
            .visible_attention()
            .iter()
            .all(|item| item.board.as_deref().is_none_or(|board| board == "beta"))
    );
    state.attention_scope = AttentionScope::AllBoards;
    assert_eq!(state.tab_badge(Tab::Board), Some(2));
    assert_eq!(state.tab_badge(Tab::Sessions), Some(2));
    assert_eq!(state.tab_badge(Tab::Scripts), Some(1));
    assert_eq!(state.tab_badge(Tab::Thread), None);

    let sessions = state.session_rows(loaded_at);
    let tmux = sessions.first().unwrap();
    assert_eq!(tmux.runner, RunnerKind::Tmux);
    assert!(tmux.has_session);
    assert_eq!(tmux.session_id.as_deref(), Some("sy-7"));
    assert_eq!(tmux.link, None);
    assert_eq!(tmux.worktree.as_deref(), Some("/wt/claude-1"));
    assert_eq!(
        tmux.session_state,
        Some(SessionState::Exited { code: Some(1) })
    );
    assert_eq!(tmux.preview.as_deref(), Some("$ cargo test\nok"));
    let unmanaged = sessions.get(1).unwrap();
    assert_eq!(unmanaged.runner, RunnerKind::None);
    assert!(!unmanaged.has_session);
    assert_eq!(unmanaged.session_id, None);
    assert_eq!(unmanaged.preview, None);
    let latchrun = state.latchrun_sessions();
    assert_eq!(latchrun.len(), 1);
    assert_eq!(latchrun.first().unwrap().name, "work");

    assert_eq!(state.tab, Tab::Thread);
    assert_eq!(state.selected_detail().unwrap().thread.number, number(7));

    state.channel_filter = Some("backend".to_owned());
    state.open_thread("alpha", number(3));
    assert_eq!(state.selected_board.as_deref(), Some("alpha"));
    assert_eq!(state.selected_thread, Some(number(3)));
    assert!(state.channel_filter.is_none());
    // The loaded detail belongs to another board, so the Thread view waits for a refresh.
    assert!(state.selected_detail().is_none());

    state.set_disconnected("socket closed".to_owned());
    assert_eq!(state.connection_label(), "Disconnected");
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
