//! Runs the real `slateyard` binary against a mock daemon on a Unix socket.

#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "test fixtures and the mock daemon should fail loudly"
)]
#![allow(
    clippy::unnecessary_wraps,
    reason = "reply fixtures share the daemon's result type"
)]

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{Value, json};
use slateyard_api::{ApiError, DoctorCheck, Request, RequestEnvelope, Response, ResponseEnvelope};
use slateyard_model::{
    AttachSpec, Board, BoardEvent, BoardId, Card, CardId, Channel, ChannelId, Epoch, ErrorCode,
    EventSeq, InstanceId, LeaseProof, RunnerKind, RunnerOptions, SchemaId, SessionHandle, Thread,
    ThreadId, ThreadNumber, ThreadState,
};
use tempfile::TempDir;

/// A temporary working directory plus a scripted daemon.
struct Sandbox {
    /// Held so the directory is removed on drop.
    _dir: TempDir,
    /// `dir` with symlinks resolved (macOS keeps temp directories under the
    /// `/var` -> `/private/var` link), so it matches paths the CLI canonicalizes.
    root: PathBuf,
    socket: PathBuf,
    stop: Arc<AtomicBool>,
    server: Option<JoinHandle<Vec<RequestEnvelope>>>,
}

impl Sandbox {
    /// A sandbox whose daemon answers successive connections with `replies`.
    fn new(replies: Vec<Result<Response, ApiError>>) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = fs::canonicalize(dir.path()).expect("canonical tempdir");
        let socket = dir.path().join("d.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let server = thread::spawn(move || serve(&listener, replies.into(), &flag));
        Self {
            _dir: dir,
            root,
            socket,
            stop,
            server: Some(server),
        }
    }

    /// A sandbox configured for board `app` with default channel `backend`.
    fn configured(replies: Vec<Result<Response, ApiError>>) -> Self {
        let sandbox = Self::new(replies);
        sandbox.write(
            ".slateyard.toml",
            "board = \"app\"\ndefault_channel = \"backend\"\n",
        );
        sandbox
    }

    fn path(&self) -> &Path {
        &self.root
    }

    fn write(&self, relative: &str, contents: &str) -> PathBuf {
        let path = self.path().join(relative);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(&path, contents).expect("write");
        path
    }

    /// Lay out `wt/` as a linked worktree whose Git directory holds a lease proof.
    fn worktree_with_proof(&self, proof: &LeaseProof) -> PathBuf {
        self.write(
            "gitdirs/wt/slateyard-proof",
            &serde_json::to_string(proof).expect("proof"),
        );
        self.write("wt/.git", "gitdir: ../gitdirs/wt\n");
        self.path().join("wt")
    }

    fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_slateyard"));
        command
            .current_dir(cwd)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.path())
            .env("USER", "should-never-be-used")
            .env("GIT_CEILING_DIRECTORIES", self.path())
            .env("SLATEYARD_SOCKET", &self.socket)
            .arg("--no-auto-start")
            .args(args);
        command
    }

    fn run(&self, args: &[&str]) -> Run {
        Run::from(self.command(self.path(), args).output().expect("run"))
    }

    fn run_in(&self, cwd: &Path, args: &[&str]) -> Run {
        Run::from(self.command(cwd, args).output().expect("run"))
    }

    fn run_env(&self, args: &[&str], env: &[(&str, OsString)]) -> Run {
        let mut command = self.command(self.path(), args);
        command.envs(env.iter().map(|(key, value)| (key, value)));
        Run::from(command.output().expect("run"))
    }

    /// Stop the daemon and return every request it received.
    fn requests(mut self) -> Vec<RequestEnvelope> {
        self.stop.store(true, Ordering::SeqCst);
        self.server
            .take()
            .expect("server")
            .join()
            .expect("mock daemon")
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn serve(
    listener: &UnixListener,
    mut replies: VecDeque<Result<Response, ApiError>>,
    stop: &AtomicBool,
) -> Vec<RequestEnvelope> {
    let mut requests = Vec::new();
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => requests.push(answer(&stream, replies.pop_front())),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(2));
            }
            Err(error) => panic!("accept failed: {error}"),
        }
    }
    requests
}

fn answer(stream: &UnixStream, reply: Option<Result<Response, ApiError>>) -> RequestEnvelope {
    stream.set_nonblocking(false).expect("blocking");
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .expect("read request");
    let result = reply.unwrap_or_else(|| {
        Err(ApiError::new(
            ErrorCode::Internal,
            "mock daemon has no reply left",
        ))
    });
    let envelope = match result {
        Ok(response) => ResponseEnvelope::ok(response),
        Err(error) => ResponseEnvelope::err(error),
    };
    let mut bytes = serde_json::to_vec(&envelope).expect("encode");
    bytes.push(b'\n');
    let mut writer = stream;
    writer.write_all(&bytes).expect("write reply");
    serde_json::from_str(&line).expect("request envelope")
}

#[derive(Debug)]
struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl From<Output> for Run {
    fn from(output: Output) -> Self {
        Self {
            code: output.status.code(),
            stdout: String::from_utf8(output.stdout).expect("utf-8 stdout"),
            stderr: String::from_utf8(output.stderr).expect("utf-8 stderr"),
        }
    }
}

impl Run {
    #[track_caller]
    fn ok(self) -> Self {
        assert_eq!(self.code, Some(0), "{self:?}");
        self
    }

    #[track_caller]
    fn exits(self, code: i32) -> Self {
        assert_eq!(self.code, Some(code), "{self:?}");
        self
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.stdout).expect("JSON on stdout")
    }

    fn error_json(&self) -> Value {
        serde_json::from_str(&self.stderr).expect("JSON on stderr")
    }
}

fn number(value: u64) -> ThreadNumber {
    ThreadNumber::new(value).expect("thread number")
}

fn proof(thread: u64) -> LeaseProof {
    LeaseProof {
        instance_id: InstanceId::new("instance").expect("id"),
        board_id: BoardId::new("board-1").expect("id"),
        thread_id: ThreadId::new("thread-1").expect("id"),
        thread_number: number(thread),
        attempt_id: slateyard_model::AttemptId::new("attempt-1").expect("id"),
        epoch: Epoch::new(2),
        actor: "claude-1".to_owned(),
        token: "secret-token".to_owned(),
    }
}

fn board(id: &str, name: &str) -> Board {
    Board {
        id: BoardId::new(id).expect("id"),
        name: name.to_owned(),
        repo_root: None,
        git_common_dir: None,
        created_at_ms: 0,
    }
}

fn board_created(name: &str, channel: &str) -> Result<Response, ApiError> {
    Ok(Response::Board {
        board: board("board-1", name),
        default_channel: Channel {
            id: ChannelId::new("channel-1").expect("id"),
            board_id: BoardId::new("board-1").expect("id"),
            name: channel.to_owned(),
            default_schema_id: None,
            created_at_ms: 0,
        },
    })
}

fn thread(value: u64, title: &str) -> Thread {
    Thread {
        id: ThreadId::new("thread-1").expect("id"),
        board_id: BoardId::new("board-1").expect("id"),
        channel_id: ChannelId::new("channel-1").expect("id"),
        channel_name: "backend".to_owned(),
        number: number(value),
        title: title.to_owned(),
        external_key: None,
        state: ThreadState::Open,
        last_epoch: Epoch::new(0),
        active_lease: None,
        labels: vec!["bug".to_owned()],
        created_at_ms: 0,
        updated_at_ms: 0,
    }
}

fn claimed() -> Result<Response, ApiError> {
    Ok(Response::Claimed {
        thread: number(42),
        actor: "claude-1".to_owned(),
        proof: proof(42),
        remaining_ms: 1_200_000,
        expires_at_ms: 0,
        worktree: None,
        session: None,
    })
}

fn posted(card_type: &str) -> Result<Response, ApiError> {
    Ok(Response::CardPosted {
        card: Card {
            id: CardId::new("card-1").expect("id"),
            board_id: BoardId::new("board-1").expect("id"),
            thread_id: ThreadId::new("thread-1").expect("id"),
            thread_number: number(42),
            card_type: card_type.to_owned(),
            schema_id: SchemaId::new("builtin").expect("id"),
            actor: "claude-1".to_owned(),
            attempt_id: None,
            data: json!({}),
            created_at_ms: 0,
        },
        renewed: true,
        remaining_ms: Some(1_199_000),
    })
}

fn renewed() -> Result<Response, ApiError> {
    Ok(Response::Renewed {
        thread: number(42),
        remaining_ms: 3_600_000,
        expires_at_ms: 0,
    })
}

fn released(state: ThreadState) -> Result<Response, ApiError> {
    Ok(Response::Released {
        thread: number(42),
        state,
    })
}

fn posted_parts(envelope: &RequestEnvelope) -> (&str, ThreadNumber, &Value, Option<&LeaseProof>) {
    match &envelope.request {
        Request::PostCard {
            board,
            thread,
            data,
            proof,
            ..
        } => (board, *thread, data, proof.as_ref()),
        other => panic!("expected post_card, got {other:?}"),
    }
}

#[test]
fn claim_requires_an_explicit_actor() {
    let sandbox = Sandbox::configured(vec![]);
    let run = sandbox.run(&["claim", "42", "--json"]).exits(2);
    assert_eq!(run.error_json()["code"], "invalid_input");
    assert!(run.stdout.is_empty());
    let blank = sandbox.run(&["claim", "42", "--agent", "  "]).exits(2);
    assert!(blank.stderr.contains("--agent"), "{blank:?}");
    assert!(sandbox.requests().is_empty());
}

#[test]
fn claim_next_sends_filters_and_ttl_and_prints_the_proof_without_a_worktree() {
    let sandbox = Sandbox::configured(vec![claimed()]);
    let run = sandbox
        .run_env(
            &[
                "claim",
                "--next",
                "--channel",
                "backend",
                "--label",
                "bug",
                "--ttl",
                "2h",
                "--no-worktree",
            ],
            &[("SLATEYARD_AGENT", "claude-1".into())],
        )
        .ok();
    assert!(run.stdout.contains("claimed thread 42 as claude-1"));
    assert!(run.stdout.contains("20m00s remaining"));
    assert!(
        run.stdout.contains("secret-token"),
        "only copy of the proof"
    );

    let requests = sandbox.requests();
    assert_eq!(requests[0].actor.as_deref(), Some("claude-1"));
    assert_eq!(
        requests[0].request,
        Request::ClaimThread {
            board: "app".to_owned(),
            thread: None,
            channel: Some("backend".to_owned()),
            label: Some("bug".to_owned()),
            actor: "claude-1".to_owned(),
            ttl_secs: Some(7_200),
            worktree: false,
            runner: RunnerKind::None,
            command: vec![],
            runner_options: RunnerOptions::default(),
            base_commit: None,
            from_attempt: None,
            resume: false,
        }
    );
}

#[test]
fn claim_passes_the_runner_command_through_verbatim() {
    let sandbox = Sandbox::configured(vec![claimed()]);
    let run = sandbox
        .run(&[
            "claim",
            "42",
            "--agent",
            "claude-1",
            "--runner",
            "tmux",
            "--base",
            "abc123",
            "--resume",
            "--json",
            "--",
            "claude",
            "--json",
            "Fix thread 42",
        ])
        .ok();
    assert_eq!(run.json()["kind"], "claimed");
    assert_eq!(run.json()["proof"]["token"], "secret-token");
    match &sandbox.requests()[0].request {
        Request::ClaimThread {
            runner,
            command,
            base_commit,
            resume,
            worktree,
            ..
        } => {
            assert_eq!(*runner, RunnerKind::Tmux);
            assert_eq!(command, &["claude", "--json", "Fix thread 42"]);
            assert_eq!(base_commit.as_deref(), Some("abc123"));
            assert!(*resume && *worktree);
        }
        other => panic!("expected claim, got {other:?}"),
    }
}

#[test]
fn claim_starts_a_t3_thread_with_provider_model_options_and_prompt() {
    let reply = Ok(Response::Claimed {
        thread: number(42),
        actor: "claude-1".to_owned(),
        proof: proof(42),
        remaining_ms: 1_200_000,
        expires_at_ms: 0,
        worktree: None,
        session: Some(SessionHandle {
            kind: RunnerKind::T3,
            attempt_id: proof(42).attempt_id,
            session_id: "thread-1".to_owned(),
            pane_id: None,
            link: Some("https://app.t3.codes/threads/env/thread-1".to_owned()),
        }),
    });
    let sandbox = Sandbox::configured(vec![reply]);
    let run = sandbox
        .run(&[
            "claim",
            "42",
            "--agent",
            "claude-1",
            "--runner",
            "t3",
            "--t3-provider",
            "claudeAgent",
            "--t3-model",
            "claude-opus-5-5",
            "--t3-option",
            "effort=high",
            "--t3-option",
            "thinking=on",
            "--",
            "Fix bug",
        ])
        .ok();
    assert!(
        run.stdout
            .contains("session: t3 thread-1 (steer it with `slateyard send 42 <message>`)"),
        "{run:?}"
    );
    assert!(
        run.stdout
            .contains("link: https://app.t3.codes/threads/env/thread-1"),
        "{run:?}"
    );
    match &sandbox.requests()[0].request {
        Request::ClaimThread {
            runner,
            command,
            runner_options,
            ..
        } => {
            assert_eq!(*runner, RunnerKind::T3);
            assert_eq!(command, &["Fix bug"]);
            assert_eq!(
                runner_options,
                &RunnerOptions {
                    provider: Some("claudeAgent".to_owned()),
                    model: Some("claude-opus-5-5".to_owned()),
                    options: vec!["effort=high".to_owned(), "thinking=on".to_owned()],
                }
            );
        }
        other => panic!("expected claim, got {other:?}"),
    }
}

#[test]
fn send_joins_words_and_reports_the_session() {
    let sent = || {
        Ok(Response::SessionMessageSent {
            thread: number(42),
            session_id: "thread-1".to_owned(),
        })
    };
    let sandbox = Sandbox::configured(vec![sent(), sent()]);
    let run = sandbox
        .run(&["send", "42", "--", "Please", "add", "--tests", "too"])
        .ok();
    assert_eq!(run.stdout, "sent message to thread 42 (session thread-1)\n");
    let json = sandbox.run(&["send", "42", "hi", "--json"]).ok();
    assert_eq!(json.json()["kind"], "session_message_sent");
    let requests = sandbox.requests();
    assert_eq!(
        requests[0].request,
        Request::SendSessionMessage {
            board: "app".to_owned(),
            thread: number(42),
            message: "Please add --tests too".to_owned(),
        }
    );
    assert_eq!(
        requests[1].request,
        Request::SendSessionMessage {
            board: "app".to_owned(),
            thread: number(42),
            message: "hi".to_owned(),
        }
    );
}

#[test]
fn usage_errors_exit_2_without_contacting_the_daemon() {
    let sandbox = Sandbox::configured(vec![]);
    let cases: &[&[&str]] = &[
        &["claim", "--agent", "a"],
        &["claim", "42", "--next", "--agent", "a"],
        &["claim", "42", "--channel", "c", "--agent", "a"],
        &["claim", "42", "--agent", "a", "--", "sh"],
        &["claim", "0", "--agent", "a"],
        &["claim", "42", "--ttl", "soon", "--agent", "a"],
        &["claim", "42", "--agent", "a", "--t3-model", "m"],
        &[
            "claim",
            "42",
            "--agent",
            "a",
            "--runner",
            "tmux",
            "--t3-provider",
            "p",
        ],
        &[
            "claim",
            "42",
            "--agent",
            "a",
            "--runner",
            "t3",
            "--t3-option",
            "effort=high",
        ],
        &[
            "claim",
            "42",
            "--agent",
            "a",
            "--runner",
            "t3",
            "--t3-provider",
            "p",
            "--t3-model",
            "m",
            "--t3-option",
            "effort",
        ],
        &["claim", "42", "--agent", "a", "--runner", "kitty"],
        &["send", "42"],
        &["send", "42", " "],
        &["wait", "--timeout", "18446744073709551615h"],
        &["wait", "--timeout", "18446744073709551615"],
        &["post", "42", "status", "plain text"],
        &["post", "42", "note"],
        &["post", "42", "note", "hi", "--data", "{}"],
        &["post", "42", "note", "--data", "{"],
        &["post", "42", "note", "hi", "--proof", "{}", "--no-proof"],
        &["thread", "cancel"],
        &["thread", "cancel", "0"],
        &["thread", "reopen"],
        &["renew", "42"],
        &["release"],
        &["status", "--all", "--board", "x"],
        &["frobnicate"],
        &[],
    ];
    for args in cases {
        let run = sandbox.run(args);
        assert_eq!(run.code, Some(2), "{args:?}: {run:?}");
        assert!(!run.stderr.is_empty(), "{args:?}");
    }
    let json = sandbox.run(&["frobnicate", "--json"]).exits(2);
    assert_eq!(json.error_json()["code"], "invalid_input");
    assert!(sandbox.requests().is_empty());
}

#[test]
fn help_and_version_succeed() {
    let sandbox = Sandbox::new(vec![]);
    let help = sandbox.run(&["--help"]).ok();
    for verb in ["init", "claim", "post", "agent-guide", "skill", "daemon"] {
        assert!(help.stdout.contains(verb), "{verb}");
    }
    assert!(
        sandbox
            .run(&["--version"])
            .ok()
            .stdout
            .contains(env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn lease_held_exits_3_with_structured_details() {
    let held = || {
        Err(ApiError::new(ErrorCode::LeaseHeld, "thread 42 is held")
            .with_details(json!({"actor": "codex-2"})))
    };
    let sandbox = Sandbox::configured(vec![held(), held()]);
    let json = sandbox
        .run(&["claim", "42", "--agent", "claude-1", "--json"])
        .exits(3);
    assert_eq!(
        json.error_json(),
        json!({"code": "lease_held", "message": "thread 42 is held", "details": {"actor": "codex-2"}})
    );
    let human = sandbox
        .run(&["claim", "42", "--agent", "claude-1"])
        .exits(3);
    assert!(
        human
            .stderr
            .contains("error[lease_held]: thread 42 is held")
    );
    assert!(human.stderr.contains("codex-2"));
    sandbox.requests();
}

#[test]
fn wait_converts_durations_and_exits_4_on_timeout() {
    let timeout = || Err(ApiError::new(ErrorCode::Timeout, "no matching event"));
    let event = Ok(Response::Event {
        event: BoardEvent {
            seq: EventSeq::new(1_842),
            event_version: 1,
            kind: "thread.opened".to_owned(),
            board_id: Some(BoardId::new("board-1").expect("id")),
            channel_name: Some("backend".to_owned()),
            thread_number: Some(number(43)),
            actor: "human".to_owned(),
            entity_id: "thread-1".to_owned(),
            causal_id: None,
            payload: json!({}),
            created_at_ms: 0,
        },
    });
    let sandbox = Sandbox::configured(vec![timeout(), event]);
    let run = sandbox.run(&["wait", "--json"]).exits(4);
    assert_eq!(run.error_json()["code"], "timeout");
    let matched = sandbox
        .run(&[
            "wait",
            "--channel",
            "backend",
            "--event",
            "thread.opened",
            "--event",
            "lease.expired",
            "--since",
            "1841",
            "--timeout",
            "10m",
        ])
        .ok();
    assert!(matched.stdout.contains("seq 1842  thread.opened"));

    let requests = sandbox.requests();
    assert!(matches!(
        requests[0].request,
        Request::WaitEvent {
            timeout_ms: 60_000,
            ..
        }
    ));
    assert_eq!(
        requests[1].request,
        Request::WaitEvent {
            board: Some("app".to_owned()),
            channel: Some("backend".to_owned()),
            kinds: vec!["thread.opened".to_owned(), "lease.expired".to_owned()],
            since: Some(EventSeq::new(1_841)),
            timeout_ms: 600_000,
        }
    );
}

#[test]
fn thread_new_prints_only_the_number_and_json_prints_the_response() {
    let reply = || {
        Ok(Response::Thread {
            thread: thread(42, "Fix login"),
            created: Some(true),
        })
    };
    let sandbox = Sandbox::configured(vec![reply(), reply(), reply()]);
    let human = sandbox
        .run(&["thread", "new", "Fix login", "--label", "bug"])
        .ok();
    assert_eq!(human.stdout, "42\n");
    let json = sandbox
        .run(&["thread", "new", "Fix login", "--channel", "ui", "--json"])
        .ok();
    assert_eq!(json.json()["kind"], "thread");
    assert_eq!(json.json()["thread"]["number"], 42);
    let labelled = sandbox.run(&["thread", "label", "42", "bug"]).ok();
    assert_eq!(labelled.stdout, "thread 42 labels: bug\n");

    let requests = sandbox.requests();
    assert_eq!(
        requests[0].request,
        Request::CreateThread {
            board: "app".to_owned(),
            channel: "backend".to_owned(),
            title: "Fix login".to_owned(),
            labels: vec!["bug".to_owned()],
            external_key: None,
        }
    );
    assert!(matches!(
        &requests[1].request,
        Request::CreateThread { channel, .. } if channel == "ui"
    ));
    assert!(matches!(
        requests[2].request,
        Request::LabelThread { add: true, .. }
    ));
}

#[test]
fn thread_cancel_and_reopen_print_one_line_and_json_prints_the_response() {
    let reply = |state| {
        let mut changed = thread(3, "Fix 2 vulnerable\u{1b} dependencies");
        changed.state = state;
        Ok(Response::Thread {
            thread: changed,
            created: None,
        })
    };
    let sandbox = Sandbox::configured(vec![
        reply(ThreadState::Cancelled),
        reply(ThreadState::Open),
        reply(ThreadState::Cancelled),
        reply(ThreadState::Open),
    ]);
    let cancelled = sandbox
        .run(&[
            "thread",
            "cancel",
            "3",
            "--reason",
            "No longer needed",
            "--agent",
            "claude-1",
            "--request-id",
            "cancel-3",
        ])
        .ok();
    assert_eq!(
        cancelled.stdout,
        "cancelled #3 Fix 2 vulnerable\\u{1b} dependencies\n"
    );
    let reopened = sandbox
        .run(&["thread", "reopen", "3", "--agent", "claude-1"])
        .ok();
    assert_eq!(
        reopened.stdout,
        "reopened #3 Fix 2 vulnerable\\u{1b} dependencies\n"
    );
    let json = sandbox
        .run(&["thread", "cancel", "3", "--board", "web", "--json"])
        .ok()
        .json();
    assert_eq!(json["kind"], "thread");
    assert_eq!(json["thread"]["state"], "cancelled");
    let json = sandbox
        .run(&["thread", "reopen", "3", "--json"])
        .ok()
        .json();
    assert_eq!(json["kind"], "thread");
    assert_eq!(json["thread"]["state"], "open");

    let requests = sandbox.requests();
    assert_eq!(requests[0].actor.as_deref(), Some("claude-1"));
    assert_eq!(
        requests[0]
            .request_id
            .as_ref()
            .map(slateyard_model::RequestId::as_str),
        Some("cancel-3")
    );
    assert_eq!(
        requests[0].request,
        Request::CancelThread {
            board: "app".to_owned(),
            thread: number(3),
            reason: Some("No longer needed".to_owned()),
        }
    );
    assert_eq!(requests[1].actor.as_deref(), Some("claude-1"));
    assert_eq!(
        requests[1].request,
        Request::ReopenThread {
            board: "app".to_owned(),
            thread: number(3),
        }
    );
    assert_eq!(
        requests[2].request,
        Request::CancelThread {
            board: "web".to_owned(),
            thread: number(3),
            reason: None,
        }
    );
}

#[test]
fn thread_cancel_exits_3_while_the_lease_is_held() {
    let sandbox = Sandbox::configured(vec![Err(ApiError::new(
        ErrorCode::LeaseHeld,
        "thread 3 is held",
    )
    .with_details(json!({"actor": "codex-2"})))]);
    let run = sandbox
        .run(&["thread", "cancel", "3", "--agent", "claude-1", "--json"])
        .exits(3);
    assert!(run.stdout.is_empty(), "{run:?}");
    assert_eq!(
        run.error_json(),
        json!({"code": "lease_held", "message": "thread 3 is held", "details": {"actor": "codex-2"}})
    );
    assert_eq!(sandbox.requests().len(), 1);
}

#[test]
fn thread_new_with_a_key_reports_an_existing_thread_and_list_and_show_use_the_key() {
    let mut keyed = thread(7, "Weekly maintenance");
    keyed.external_key = Some("maintenance/2026-w49".to_owned());
    let sandbox = Sandbox::configured(vec![
        Ok(Response::Thread {
            thread: keyed.clone(),
            created: Some(false),
        }),
        Ok(Response::Thread {
            thread: keyed.clone(),
            created: Some(false),
        }),
        Ok(Response::Threads {
            threads: vec![keyed.clone()],
            cursor: EventSeq::new(3),
        }),
        Ok(Response::ThreadDetail {
            thread: keyed,
            cards: Vec::new(),
            attempts: Vec::new(),
            cursor: EventSeq::new(3),
        }),
    ]);
    let args = [
        "thread",
        "new",
        "Weekly maintenance",
        "--key",
        "maintenance/2026-w49",
    ];
    // Human output is the number whether the thread is new or existing.
    assert_eq!(sandbox.run(&args).ok().stdout, "7\n");
    let json = sandbox.run(&[&args[..], &["--json"]].concat()).ok().json();
    assert_eq!(json["created"], false);
    assert_eq!(json["thread"]["number"], 7);
    assert_eq!(json["thread"]["external_key"], "maintenance/2026-w49");
    sandbox
        .run(&["thread", "list", "--key", "maintenance/2026-w49"])
        .ok();
    let shown = sandbox.run(&["show", "7"]).ok();
    assert!(
        shown.stdout.contains("\nkey: maintenance/2026-w49\n"),
        "{}",
        shown.stdout
    );

    let requests = sandbox.requests();
    assert_eq!(
        requests[0].request,
        Request::CreateThread {
            board: "app".to_owned(),
            channel: "backend".to_owned(),
            title: "Weekly maintenance".to_owned(),
            labels: Vec::new(),
            external_key: Some("maintenance/2026-w49".to_owned()),
        }
    );
    assert_eq!(
        requests[2].request,
        Request::ListThreads {
            board: "app".to_owned(),
            channel: None,
            state: None,
            label: None,
            external_key: Some("maintenance/2026-w49".to_owned()),
        }
    );
}

#[test]
fn human_output_escapes_terminal_control_sequences() {
    let sandbox = Sandbox::configured(vec![Ok(Response::Threads {
        threads: vec![thread(7, "evil \u{1b}]0;owned\u{7}")],
        cursor: EventSeq::new(9),
    })]);
    let run = sandbox.run(&["thread", "list", "--state", "open"]).ok();
    assert!(!run.stdout.contains('\u{1b}'), "{run:?}");
    assert!(run.stdout.contains("STATE"));
    assert!(run.stdout.contains("cursor: 9"));
    assert!(matches!(
        sandbox.requests()[0].request,
        Request::ListThreads {
            state: Some(ThreadState::Open),
            ..
        }
    ));
}

#[test]
fn init_writes_the_config_once() {
    let sandbox = Sandbox::new(vec![
        board_created("my \"app\"", "backend"),
        board_created("my \"app\"", "backend"),
    ]);
    let first = sandbox
        .run(&["init", "my \"app\"", "--channel", "backend"])
        .ok();
    assert!(first.stdout.contains("wrote "), "{first:?}");
    let config = fs::read_to_string(sandbox.path().join(".slateyard.toml")).expect("config");
    assert_eq!(
        config,
        "board = \"my \\\"app\\\"\"\ndefault_channel = \"backend\"\n"
    );
    let second = sandbox.run(&["init", "--json"]).ok();
    assert_eq!(second.json()["board"]["name"], "my \"app\"");
    sandbox.run(&["init", "other"]).exits(2);

    let requests = sandbox.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].request,
        Request::InitBoard {
            name: "my \"app\"".to_owned(),
            repo_root: None,
            git_common_dir: None,
            default_channel: Some("backend".to_owned()),
        }
    );
}

#[test]
fn init_registers_the_surrounding_git_repository() {
    let sandbox = Sandbox::new(vec![board_created("my-app", "general")]);
    let root = sandbox.path().join("my-app");
    let nested = root.join("src");
    fs::create_dir_all(&nested).expect("mkdir");
    let git = Command::new("git")
        .args(["init", "--quiet"])
        .arg(&root)
        .status()
        .expect("git");
    assert!(git.success());
    sandbox.run_in(&nested, &["init"]).ok();
    assert!(nested.join(".slateyard.toml").is_file());

    let canonical = fs::canonicalize(&root).expect("canonical");
    let text = |path: &Path| path.to_str().expect("utf-8").to_owned();
    assert_eq!(
        sandbox.requests()[0].request,
        Request::InitBoard {
            name: "my-app".to_owned(),
            repo_root: Some(text(&canonical)),
            git_common_dir: Some(text(&canonical.join(".git"))),
            default_channel: None,
        }
    );
}

const SKILL: &str = include_str!("../skill/SKILL.md");
const SKILL_PATH: &str = ".agents/skills/slateyard/SKILL.md";
const CLAUDE_LINK: &str = ".claude/skills/slateyard";
const LINK_TARGET: &str = "../../.agents/skills/slateyard";

/// The skill is in place under `root` and reachable through the Claude Code link.
#[track_caller]
fn assert_skill_installed(root: &Path) {
    assert_eq!(
        fs::read_to_string(root.join(SKILL_PATH)).expect("skill"),
        SKILL
    );
    assert_eq!(
        fs::read_link(root.join(CLAUDE_LINK)).expect("link"),
        Path::new(LINK_TARGET)
    );
    assert_eq!(
        fs::read_to_string(root.join(CLAUDE_LINK).join("SKILL.md")).expect("through link"),
        SKILL
    );
}

/// The `written`, `unchanged`, or `skipped` paths of a report, relative to `root`.
#[track_caller]
fn reported(report: &Value, key: &str, root: &Path) -> Vec<String> {
    report[key]
        .as_array()
        .expect("list")
        .iter()
        .map(|entry| {
            let path = entry.as_str().or_else(|| entry["path"].as_str());
            Path::new(path.expect("path"))
                .strip_prefix(root)
                .expect("under root")
                .to_str()
                .expect("utf-8")
                .to_owned()
        })
        .collect()
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .expect("read dir")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .into_string()
                .expect("utf-8")
        })
        .collect();
    names.sort();
    names
}

#[test]
fn init_installs_the_agent_skill() {
    let sandbox = Sandbox::new(vec![
        board_created("app", "general"),
        board_created("app", "general"),
    ]);
    let first = sandbox.run(&["init", "app"]).ok();
    assert!(first.stdout.contains(SKILL_PATH), "{first:?}");
    assert_skill_installed(sandbox.path());
    let agents = fs::read_to_string(sandbox.path().join("AGENTS.md")).expect("agents");
    assert!(agents.starts_with("<!-- slateyard:begin -->\n"), "{agents}");
    assert!(agents.ends_with("<!-- slateyard:end -->\n"), "{agents}");
    assert!(agents.contains(SKILL_PATH));

    let second = sandbox.run(&["init", "--json"]).ok().json();
    assert_eq!(second["board"]["name"], "app");
    assert_eq!(second["skill"]["scope"], "repo");
    assert_eq!(second["skill"]["written"], json!([]));
    assert_eq!(
        reported(&second["skill"], "unchanged", sandbox.path()),
        [SKILL_PATH, CLAUDE_LINK, "AGENTS.md"]
    );
}

#[test]
fn init_no_skill_writes_only_the_board_config() {
    let sandbox = Sandbox::new(vec![board_created("app", "general")]);
    let run = sandbox.run(&["init", "app", "--no-skill", "--json"]).ok();
    assert!(run.json().get("skill").is_none(), "{run:?}");
    assert_eq!(entries(sandbox.path()), [".slateyard.toml", "d.sock"]);
}

#[test]
fn init_stops_before_creating_a_board_when_agents_md_has_broken_markers() {
    let sandbox = Sandbox::new(vec![]);
    sandbox.write("AGENTS.md", "<!-- slateyard:begin -->\nhalf\n");
    let run = sandbox.run(&["init", "app"]).exits(2);
    assert!(run.stderr.contains("AGENTS.md"), "{run:?}");
    assert_eq!(entries(sandbox.path()), ["AGENTS.md", "d.sock"]);
    assert!(sandbox.requests().is_empty());
}

#[test]
fn skill_install_targets_the_surrounding_working_tree() {
    let sandbox = Sandbox::new(vec![]);
    // A linked worktree: `.git` is a file. The skill belongs to it, not to the main checkout.
    sandbox.write("wt/.git", "gitdir: ../gitdirs/wt\n");
    sandbox.write("wt/src/lib.rs", "");
    let root = sandbox.path().join("wt");
    let run = sandbox
        .run_in(&root.join("src"), &["skill", "install"])
        .ok();
    assert!(run.stdout.contains("wrote "), "{run:?}");
    assert_skill_installed(&root);
    assert!(root.join("AGENTS.md").is_file());
    assert!(!root.join("src/.agents").exists());
    assert!(!sandbox.path().join(".agents").exists());
    assert!(sandbox.requests().is_empty());
}

#[test]
fn skill_install_dry_run_reports_without_writing() {
    let sandbox = Sandbox::new(vec![]);
    let report = sandbox
        .run(&["skill", "install", "--dry-run", "--json"])
        .ok()
        .json();
    assert_eq!(report["dry_run"], true);
    assert_eq!(
        reported(&report, "written", sandbox.path()),
        [SKILL_PATH, CLAUDE_LINK, "AGENTS.md"]
    );
    assert_eq!(report["unchanged"], json!([]));
    assert_eq!(report["skipped"], json!([]));
    let text = sandbox.run(&["skill", "install", "--dry-run"]).ok();
    assert!(text.stdout.contains("would write "), "{text:?}");
    assert_eq!(entries(sandbox.path()), ["d.sock"]);
}

#[test]
fn skill_install_updates_only_the_managed_agents_block() {
    let sandbox = Sandbox::new(vec![]);
    let before = "# Project\n\nKeep this line.\n";
    let after = "\n## Testing\nNo final newline.";
    let agents = sandbox.write(
        "AGENTS.md",
        &format!("{before}<!-- slateyard:begin -->\nstale\n<!-- slateyard:end -->\n{after}"),
    );
    fs::set_permissions(&agents, fs::Permissions::from_mode(0o640)).expect("chmod");
    sandbox.write(SKILL_PATH, "edited by hand");

    sandbox.run(&["skill", "install"]).ok();
    let updated = fs::read_to_string(&agents).expect("agents");
    assert!(updated.starts_with(&format!("{before}<!-- slateyard:begin -->\n")));
    assert!(updated.ends_with(&format!("<!-- slateyard:end -->\n{after}")));
    assert!(!updated.contains("stale"));
    assert_eq!(updated.matches("<!-- slateyard:begin -->").count(), 1);
    let mode = fs::metadata(&agents)
        .expect("metadata")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o640);
    assert_skill_installed(sandbox.path());

    let again = sandbox.run(&["skill", "install", "--json"]).ok().json();
    assert_eq!(again["written"], json!([]));
    assert_eq!(fs::read_to_string(&agents).expect("agents"), updated);
    // No temporary files are left behind.
    assert_eq!(
        entries(sandbox.path()),
        [".agents", ".claude", "AGENTS.md", "d.sock"]
    );
    assert_eq!(
        entries(&sandbox.path().join(".agents/skills/slateyard")),
        ["SKILL.md"]
    );
}

#[test]
fn skill_install_repoints_a_stale_link_and_keeps_a_real_directory() {
    let sandbox = Sandbox::new(vec![]);
    let link = sandbox.path().join(CLAUDE_LINK);
    fs::create_dir_all(link.parent().expect("parent")).expect("mkdir");
    symlink("../elsewhere", &link).expect("symlink");
    sandbox.run(&["skill", "install", "--no-agents-md"]).ok();
    assert_skill_installed(sandbox.path());
    assert!(!sandbox.path().join("AGENTS.md").exists());

    fs::remove_file(&link).expect("remove");
    let own = sandbox.write(".claude/skills/slateyard/SKILL.md", "my own copy");
    let report = sandbox.run(&["skill", "install", "--json"]).ok().json();
    assert_eq!(reported(&report, "skipped", sandbox.path()), [CLAUDE_LINK]);
    assert_eq!(fs::read_to_string(own).expect("kept"), "my own copy");
}

#[test]
fn skill_install_accepts_a_claude_skills_directory_linked_to_the_shared_one() {
    let sandbox = Sandbox::new(vec![]);
    fs::create_dir_all(sandbox.path().join(".claude")).expect("mkdir");
    symlink("../.agents/skills", sandbox.path().join(".claude/skills")).expect("symlink");
    let report = sandbox.run(&["skill", "install", "--json"]).ok().json();
    assert_eq!(
        reported(&report, "unchanged", sandbox.path()),
        [CLAUDE_LINK]
    );
    assert_eq!(
        fs::read_to_string(sandbox.path().join(CLAUDE_LINK).join("SKILL.md")).expect("skill"),
        SKILL
    );
    assert_eq!(report["skipped"], json!([]));
    let again = sandbox.run(&["skill", "install", "--json"]).ok().json();
    assert_eq!(again["written"], json!([]));
    assert_eq!(again["skipped"], json!([]));
}

#[test]
fn skill_install_never_writes_outside_the_repository() {
    let sandbox = Sandbox::new(vec![]);
    let outside = sandbox.write("outside/notes.md", "private");
    sandbox.write("repo/.git/HEAD", "ref: refs/heads/main\n");
    let root = sandbox.path().join("repo");
    symlink(&outside, root.join("AGENTS.md")).expect("symlink");
    symlink("../outside", root.join(".agents")).expect("symlink");
    let report = sandbox
        .run_in(&root, &["skill", "install", "--json"])
        .ok()
        .json();
    assert_eq!(
        reported(&report, "skipped", &root),
        [SKILL_PATH, "AGENTS.md"]
    );
    assert_eq!(fs::read_to_string(&outside).expect("kept"), "private");
    assert_eq!(entries(&sandbox.path().join("outside")), ["notes.md"]);
}

#[test]
fn skill_install_follows_an_agents_md_link_inside_the_repository() {
    let sandbox = Sandbox::new(vec![]);
    let real = sandbox.write("CLAUDE.md", "# Project\n");
    symlink("CLAUDE.md", sandbox.path().join("AGENTS.md")).expect("symlink");
    sandbox.run(&["skill", "install"]).ok();
    let agents = fs::symlink_metadata(sandbox.path().join("AGENTS.md")).expect("metadata");
    assert!(agents.file_type().is_symlink());
    assert!(
        fs::read_to_string(real)
            .expect("claude")
            .contains("<!-- slateyard:begin -->")
    );
}

#[test]
fn skill_install_global_uses_home_and_leaves_agents_md_alone() {
    let sandbox = Sandbox::new(vec![]);
    let agents = sandbox.write("AGENTS.md", "# Untouched\n");
    let home = sandbox.path().join("home");
    sandbox.write("home/AGENTS.md", "# Also untouched\n");
    let env = [("HOME", home.clone().into_os_string())];
    let report = sandbox
        .run_env(&["skill", "install", "--global", "--json"], &env)
        .ok()
        .json();
    assert_eq!(report["scope"], "global");
    assert_eq!(
        reported(&report, "written", &home),
        [SKILL_PATH, CLAUDE_LINK]
    );
    assert_skill_installed(&home);
    assert_eq!(fs::read_to_string(agents).expect("cwd"), "# Untouched\n");
    assert_eq!(
        fs::read_to_string(home.join("AGENTS.md")).expect("home"),
        "# Also untouched\n"
    );
    assert!(!sandbox.path().join(".agents").exists());
    assert!(sandbox.requests().is_empty());
}

#[test]
fn skill_install_global_links_absolutely_when_claude_lives_elsewhere() {
    let sandbox = Sandbox::new(vec![]);
    let home = sandbox.path().join("home");
    fs::create_dir_all(&home).expect("mkdir");
    fs::create_dir_all(sandbox.path().join("dotfiles/claude")).expect("mkdir");
    symlink("../dotfiles/claude", home.join(".claude")).expect("symlink");
    let env = [("HOME", home.clone().into_os_string())];
    sandbox
        .run_env(&["skill", "install", "--global"], &env)
        .ok();
    assert_eq!(
        fs::read_link(home.join(CLAUDE_LINK)).expect("link"),
        home.join(".agents/skills/slateyard")
    );
    assert_eq!(
        fs::read_to_string(home.join(CLAUDE_LINK).join("SKILL.md")).expect("skill"),
        SKILL
    );
}

#[test]
fn skill_show_prints_the_bundled_skill() {
    let sandbox = Sandbox::new(vec![]);
    assert_eq!(sandbox.run(&["skill", "show"]).ok().stdout, SKILL);
    let json = sandbox.run(&["skill", "show", "--json"]).ok().json();
    assert_eq!(json["skill"], SKILL);
    assert_eq!(entries(sandbox.path()), ["d.sock"]);
    assert!(sandbox.requests().is_empty());
}

#[test]
fn post_builds_text_cards_and_data_cards() {
    let sandbox = Sandbox::configured(vec![posted("question"), posted("result")]);
    sandbox.run(&["post", "42", "question", "Which db?"]).ok();
    let run = sandbox
        .run(&[
            "post",
            "42",
            "result",
            "--data",
            r#"{"commit":"8d41e07","tests_passed":212}"#,
        ])
        .ok();
    assert!(run.stdout.contains("lease renewed, 19m59s remaining"));
    let requests = sandbox.requests();
    let (board, _, data, proof) = posted_parts(&requests[0]);
    assert_eq!(board, "app");
    assert_eq!(data, &json!({"text": "Which db?"}));
    assert_eq!(proof, None);
    assert_eq!(requests[0].actor, None, "no silent $USER actor");
    assert_eq!(
        posted_parts(&requests[1]).2,
        &json!({"commit": "8d41e07", "tests_passed": 212})
    );
}

#[test]
fn post_picks_up_the_worktree_proof_only_where_it_applies() {
    let sandbox = Sandbox::configured(vec![
        posted("status"),
        posted("note"),
        posted("note"),
        posted("note"),
    ]);
    let worktree = sandbox.worktree_with_proof(&proof(42));
    let status = ["post", "42", "status", "--data", r#"{"state":"testing"}"#];
    sandbox.run_in(&worktree, &status).ok();
    sandbox
        .run_in(&worktree, &["post", "42", "note", "reply", "--no-proof"])
        .ok();
    sandbox
        .run_in(&worktree, &["post", "43", "note", "other thread"])
        .ok();
    sandbox
        .run_in(
            &worktree,
            &["post", "42", "note", "human reply", "--agent", "niklas"],
        )
        .ok();

    let requests = sandbox.requests();
    assert_eq!(posted_parts(&requests[0]).3, Some(&proof(42)));
    assert_eq!(requests[0].actor.as_deref(), Some("claude-1"));
    for request in &requests[1..] {
        assert_eq!(posted_parts(request).3, None, "{request:?}");
    }
    assert_eq!(requests[3].actor.as_deref(), Some("niklas"));
}

#[test]
fn renew_finds_thread_and_board_from_the_worktree_proof() {
    // No `.slateyard.toml` here, so the board is looked up by the proof's board ID.
    let sandbox = Sandbox::new(vec![
        Ok(Response::Boards {
            boards: vec![board("board-0", "other"), board("board-1", "app")],
        }),
        renewed(),
    ]);
    let worktree = sandbox.worktree_with_proof(&proof(42));
    let run = sandbox
        .run_in(
            &worktree,
            &["renew", "--ttl", "1h", "--request-id", "retry-1"],
        )
        .ok();
    assert_eq!(run.stdout, "renewed thread 42: 1h00m00s remaining\n");

    let requests = sandbox.requests();
    assert_eq!(requests[0].request, Request::ListBoards);
    assert_eq!(requests[0].request_id, None);
    assert_eq!(
        requests[1].request_id.as_ref().map(ToString::to_string),
        Some("retry-1".to_owned())
    );
    assert_eq!(
        requests[1].request,
        Request::RenewLease {
            board: "app".to_owned(),
            thread: number(42),
            proof: proof(42),
            ttl_secs: Some(3_600),
        }
    );
}

#[test]
fn release_accepts_inline_and_file_proofs_and_managed_session_variables() {
    let sandbox = Sandbox::configured(vec![
        released(ThreadState::Done),
        released(ThreadState::Open),
    ]);
    let inline = serde_json::to_string(&proof(42)).expect("proof");
    let run = sandbox
        .run(&[
            "release",
            "42",
            "--done",
            "--keep-session",
            "--proof",
            &inline,
        ])
        .ok();
    assert_eq!(run.stdout, "released thread 42 (state: done)\n");
    let file = sandbox.write("proof.json", &inline);
    sandbox
        .run_env(
            &["release", "--json"],
            &[
                ("SLATEYARD_PROOF_PATH", file.into_os_string()),
                ("SLATEYARD_THREAD", "42".into()),
                ("SLATEYARD_BOARD", "managed".into()),
            ],
        )
        .ok();
    // A proof found in the environment must not be applied to a different thread.
    let mismatch = sandbox
        .run_env(
            &["release", "7"],
            &[(
                "SLATEYARD_PROOF_PATH",
                sandbox.path().join("proof.json").into_os_string(),
            )],
        )
        .exits(2);
    assert!(mismatch.stderr.contains("thread 42"));

    let requests = sandbox.requests();
    assert_eq!(requests.len(), 2);
    assert!(matches!(
        &requests[0].request,
        Request::ReleaseLease {
            done: true,
            keep_session: true,
            ..
        }
    ));
    assert!(matches!(
        &requests[1].request,
        Request::ReleaseLease { board, done: false, .. } if board == "managed"
    ));
}

#[test]
fn broken_proof_errors_never_echo_the_token() {
    let sandbox = Sandbox::configured(vec![]);
    let run = sandbox
        .run(&["renew", "42", "--proof", r#"{"token":"secret-token""#])
        .exits(2);
    assert!(!run.stderr.contains("secret-token"), "{run:?}");
    assert!(sandbox.requests().is_empty());
}

#[test]
fn status_scopes_to_the_board_unless_all() {
    let empty = || {
        Ok(Response::Status {
            cursor: EventSeq::new(3),
            active: vec![],
            attention: vec![],
            latchrun_sessions: vec![],
        })
    };
    let sandbox = Sandbox::configured(vec![empty(), empty()]);
    let run = sandbox.run(&["status"]).ok();
    assert_eq!(run.stdout, "no active leases\ncursor: 3\n");
    sandbox.run(&["status", "--all"]).ok();
    let requests = sandbox.requests();
    assert_eq!(
        requests[0].request,
        Request::Status {
            board: Some("app".to_owned())
        }
    );
    assert_eq!(requests[1].request, Request::Status { board: None });
}

#[test]
fn attach_runs_the_command_or_prints_it_as_json() {
    let spec = |script: &str| {
        Ok(Response::Attach {
            thread: number(42),
            attach: AttachSpec {
                program: "sh".to_owned(),
                args: vec!["-c".to_owned(), script.to_owned()],
            },
        })
    };
    let sandbox = Sandbox::configured(vec![
        spec("echo attached"),
        spec("echo attached"),
        spec("exit 7"),
    ]);
    assert_eq!(sandbox.run(&["attach", "42"]).ok().stdout, "attached\n");
    let json = sandbox.run(&["attach", "42", "--json"]).ok();
    assert_eq!(
        json.json(),
        json!({"program": "sh", "args": ["-c", "echo attached"]})
    );
    sandbox.run(&["attach", "42"]).exits(1);
    sandbox.requests();
}

#[test]
fn doctor_exits_1_when_a_check_fails() {
    let sandbox = Sandbox::new(vec![Ok(Response::Doctor {
        checks: vec![DoctorCheck {
            name: "tmux".to_owned(),
            ok: false,
            detail: "not found".to_owned(),
        }],
    })]);
    let run = sandbox.run(&["doctor"]).exits(1);
    assert!(run.stdout.contains("FAIL"), "{run:?}");
    sandbox.requests();
}

#[test]
fn schema_add_reads_the_file_locally() {
    let sandbox = Sandbox::configured(vec![Err(ApiError::new(
        ErrorCode::SchemaValidation,
        "bad schema",
    ))]);
    sandbox.write("bench.json", r#"{"type":"object"}"#);
    sandbox.write("broken.json", "{");
    sandbox
        .run(&["schema", "add", "bench", "bench.json"])
        .exits(2);
    sandbox
        .run(&["schema", "add", "bench", "broken.json"])
        .exits(2);
    sandbox
        .run(&["schema", "add", "bench", "missing.json"])
        .exits(1);
    let requests = sandbox.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].request,
        Request::AddSchema {
            board: "app".to_owned(),
            card_type: "bench".to_owned(),
            schema: json!({"type": "object"}),
        }
    );
}

#[test]
fn daemon_commands_resolve_paths_and_report_an_absent_daemon() {
    let sandbox = Sandbox::new(vec![Ok(Response::BackupComplete {
        destination: "x".to_owned(),
    })]);
    sandbox.run(&["daemon", "backup", "out.db"]).ok();
    let absent = sandbox.path().join("absent.sock");
    let absent = absent.to_str().expect("utf-8");
    // Without --no-auto-start: `status` and `stop` must still never spawn a daemon.
    for verb in ["status", "stop"] {
        let output = Command::new(env!("CARGO_BIN_EXE_slateyard"))
            .env_clear()
            .env("HOME", sandbox.path())
            .args(["daemon", verb, "--json", "--socket", absent])
            .output()
            .expect("run");
        let run = Run::from(output).exits(1);
        assert_eq!(run.error_json()["code"], "unavailable");
        assert!(run.stderr.contains("cannot reach"), "{run:?}");
    }
    let expected = sandbox.path().join("out.db");
    assert_eq!(
        sandbox.requests()[0].request,
        Request::Backup {
            destination: expected.to_str().expect("utf-8").to_owned()
        }
    );
}

#[test]
fn agent_guide_needs_no_daemon() {
    let sandbox = Sandbox::new(vec![]);
    let text = sandbox.run(&["agent-guide"]).ok();
    assert!(text.stdout.contains("slateyard claim 42"));
    assert!(!text.stdout.contains('\u{2014}'));
    let json = sandbox.run(&["agent-guide", "--json"]).ok();
    assert!(
        json.json()["guide"]
            .as_str()
            .is_some_and(|guide| guide.contains("--data"))
    );
    assert!(sandbox.requests().is_empty());
}

#[test]
fn board_falls_back_to_the_git_repository() {
    let empty_threads = Ok(Response::Threads {
        threads: vec![],
        cursor: EventSeq::new(0),
    });
    let dir = tempfile::tempdir().expect("tempdir");
    let root = fs::canonicalize(dir.path()).expect("canonical");
    let git = Command::new("git")
        .args(["init", "--quiet"])
        .arg(&root)
        .status()
        .expect("git");
    assert!(git.success());
    let mut registered = board("board-1", "from-git");
    registered.git_common_dir = root.join(".git").to_str().map(str::to_owned);
    let sandbox = Sandbox::new(vec![
        Ok(Response::Boards {
            boards: vec![registered],
        }),
        empty_threads,
    ]);
    let run = sandbox.run_in(&root, &["thread", "list"]).ok();
    assert!(run.stdout.starts_with("no threads"), "{run:?}");
    assert!(matches!(
        &sandbox.requests()[1].request,
        Request::ListThreads { board, .. } if board == "from-git"
    ));
}

fn ran() -> Result<Response, ApiError> {
    Ok(Response::ScriptRan {
        name: "review.handoff".to_owned(),
        revision: 2,
        plan: slateyard_model::ScriptPlan {
            result: json!({"ok": true}),
            mutations: Vec::new(),
        },
        cards_posted: Vec::new(),
        mutations_applied: 0,
        dry_run: false,
    })
}

#[test]
fn run_types_its_arguments_and_uses_the_worktree_proof() {
    let sandbox = Sandbox::configured(vec![ran(), ran(), ran()]);
    let worktree = sandbox.worktree_with_proof(&proof(42));
    let printed = sandbox
        .run_in(
            &worktree,
            &[
                "run",
                "review.handoff",
                "--data",
                r#"{"reviewer":"bob","thread":7}"#,
                "--arg",
                "thread=42",
                "--arg",
                "ok=true",
                "--arg",
                "summary=all done",
            ],
        )
        .ok();
    assert!(
        printed.stdout.contains("ran review.handoff@2"),
        "{printed:?}"
    );
    sandbox
        .run_in(
            &worktree,
            &["run", "review.handoff", "--revision", "1", "--no-proof"],
        )
        .ok();
    sandbox
        .run_in(&worktree, &["run", "review.handoff", "--agent", "niklas"])
        .ok();
    sandbox.run(&["run", "x", "--arg", "novalue"]).exits(2);
    sandbox
        .run(&["run", "x", "--data", "[1]", "--arg", "a=1"])
        .exits(2);

    let requests = sandbox.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[0].request,
        Request::RunScript {
            board: "app".to_owned(),
            name: "review.handoff".to_owned(),
            revision: None,
            args: json!({"reviewer": "bob", "thread": 42, "ok": true, "summary": "all done"}),
            proof: Some(proof(42)),
            dry_run: false,
        }
    );
    assert_eq!(requests[0].actor.as_deref(), Some("claude-1"));
    let Request::RunScript {
        revision,
        args,
        proof: second,
        ..
    } = &requests[1].request
    else {
        panic!("expected run_script, got {:?}", requests[1]);
    };
    assert_eq!((*revision, args, second), (Some(1), &json!({}), &None));
    // Another actor never borrows the worktree's proof.
    let Request::RunScript { proof: third, .. } = &requests[2].request else {
        panic!("expected run_script, got {:?}", requests[2]);
    };
    assert_eq!(third, &None);
    assert_eq!(requests[2].actor.as_deref(), Some("niklas"));
}

#[test]
fn script_publish_reads_the_file_and_hook_add_names_the_hook() {
    let lint = ApiError::new(ErrorCode::LintFailed, "package failed checks").with_details(
        json!({"kind": "lint_failed", "diagnostics": [{"line": 1, "col": 5, "rule": "stylua"}]}),
    );
    let sandbox = Sandbox::configured(vec![
        Err(lint),
        Ok(Response::Hook {
            hook: slateyard_model::Hook {
                id: slateyard_model::HookId::new("01J00000000000000000000HK1").expect("hook id"),
                board_id: None,
                board: None,
                name: "notify".to_owned(),
                board_filter: vec!["app".to_owned()],
                script_name: "notify".to_owned(),
                script_revision: 1,
                script_revision_id: slateyard_model::ScriptRevisionId::new(
                    "01J00000000000000000000RV1",
                )
                .expect("revision id"),
                script_digest: "0".repeat(64),
                event_kind: "card.posted".to_owned(),
                channel_filter: Some("ops".to_owned()),
                card_type_filter: Some("result".to_owned()),
                label_filter: None,
                enabled: false,
                approval_status: slateyard_model::APPROVAL_PENDING.to_owned(),
                consecutive_failures: 0,
                disabled_reason: None,
                approved_by: "claude-1".to_owned(),
                created_at_ms: 0,
            },
        }),
    ]);
    sandbox.write("handoff.lua", "return 1\n");
    let failed = sandbox
        .run(&[
            "--json",
            "script",
            "publish",
            "review.handoff",
            "handoff.lua",
            "--library",
        ])
        .exits(2);
    assert!(failed.stderr.contains(r#""line":1"#), "{failed:?}");
    let added = sandbox
        .run(&[
            "hook",
            "add",
            "notify",
            "--on",
            "card.posted",
            "--script",
            "notify",
            "--card-type",
            "result",
            "--channel",
            "ops",
            "--only",
            "app",
        ])
        .ok();
    assert!(
        added.stdout.contains(
            "hook notify for the workspace runs notify@1 on card.posted (projects app; channel ops; card type result) (proposed by claude-1; waits for an operator"
        ),
        "{added:?}"
    );
    let requests = sandbox.requests();
    assert_eq!(
        requests[0].request,
        Request::PublishScript {
            board: None,
            name: "review.handoff".to_owned(),
            kind: slateyard_model::ScriptKind::Library,
            source: "return 1\n".to_owned(),
            format: false,
        }
    );
    assert_eq!(
        requests[1].request,
        Request::AddHook {
            board: None,
            name: "notify".to_owned(),
            script_name: "notify".to_owned(),
            script_revision: None,
            event_kind: "card.posted".to_owned(),
            channel_filter: Some("ops".to_owned()),
            board_filter: vec!["app".to_owned()],
            card_type_filter: Some("result".to_owned()),
            label_filter: None,
        }
    );
}

fn schedule(
    name: &str,
    board: Option<&str>,
    spec: slateyard_model::ScheduleSpec,
) -> slateyard_model::Schedule {
    slateyard_model::Schedule {
        id: slateyard_model::ScheduleId::new("01J00000000000000000000SC1").expect("schedule id"),
        board_id: board.map(|_| BoardId::new("board-1").expect("board id")),
        board: board.map(str::to_owned),
        name: name.to_owned(),
        spec,
        mode: slateyard_model::ScheduleMode::Event,
        script_name: None,
        script_revision: None,
        script_revision_id: None,
        script_digest: None,
        enabled: true,
        approval_status: "approved".to_owned(),
        consecutive_failures: 0,
        disabled_reason: None,
        next_run_at_ms: 1_790_000_000_000,
        last_tick_at_ms: None,
        last_run_status: None,
        last_error: None,
        approved_by: "niklas".to_owned(),
        created_at_ms: 0,
    }
}

#[test]
#[allow(clippy::too_many_lines, reason = "one request per schedule subcommand")]
fn schedule_commands_parse_intervals_and_scope_to_the_board_or_fleet() {
    let every = |seconds| slateyard_model::ScheduleSpec::Every { seconds };
    let mut paused = schedule("digest", None, every(30));
    paused.enabled = false;
    let mut report = schedule(
        "report",
        Some("app"),
        slateyard_model::ScheduleSpec::Cron {
            expr: "0 3 * * 1-5".to_owned(),
            timezone: "Europe/Berlin".to_owned(),
        },
    );
    report.script_name = Some("report".to_owned());
    report.script_revision = Some(2);
    let listed = || {
        Ok(Response::Schedules {
            schedules: vec![schedule("sweep", Some("app"), every(5_400))],
            recent_runs: Vec::new(),
        })
    };
    let sandbox = Sandbox::configured(vec![
        Ok(Response::Schedule {
            schedule: schedule("sweep", Some("app"), every(5_400)),
        }),
        Ok(Response::Schedule { schedule: report }),
        Ok(Response::Schedule {
            schedule: schedule("digest", None, every(30)),
        }),
        listed(),
        listed(),
        Ok(Response::Schedule { schedule: paused }),
        Ok(Response::Schedule {
            schedule: schedule("sweep", Some("app"), every(5_400)),
        }),
        Ok(Response::Schedule {
            schedule: schedule("sweep", Some("app"), every(5_400)),
        }),
    ]);
    let added = sandbox
        .run(&["schedule", "add", "sweep", "--every", "1h30m"])
        .ok();
    assert!(
        added
            .stdout
            .contains("schedule sweep for project app fires every 5400s; next 2026-09-21T"),
        "{added:?}"
    );
    let cron = sandbox
        .run(&[
            "schedule",
            "add",
            "report",
            "--cron",
            "0 3 * * 1-5",
            "--tz",
            "Europe/Berlin",
            "--script",
            "report@2",
        ])
        .ok();
    assert!(
        cron.stdout
            .contains("fires cron \"0 3 * * 1-5\" (Europe/Berlin), runs report@2"),
        "{cron:?}"
    );
    let fleet = sandbox
        .run(&["schedule", "add", "digest", "--every", "30", "--all"])
        .ok();
    assert!(fleet.stdout.contains("for the workspace"), "{fleet:?}");
    let table = sandbox.run(&["schedule", "list"]).ok();
    assert!(table.stdout.contains("every 5400s"), "{table:?}");
    sandbox.run(&["--json", "schedule", "list", "--all"]).ok();
    let paused = sandbox.run(&["schedule", "pause", "digest", "--all"]).ok();
    assert!(paused.stdout.contains("(paused)"), "{paused:?}");
    sandbox.run(&["schedule", "resume", "sweep"]).ok();
    sandbox.run(&["schedule", "remove", "sweep"]).ok();

    let requests: Vec<_> = sandbox
        .requests()
        .into_iter()
        .map(|envelope| envelope.request)
        .collect();
    let app = || Some("app".to_owned());
    assert_eq!(
        requests,
        vec![
            Request::AddSchedule {
                board: app(),
                name: "sweep".to_owned(),
                every_secs: Some(5_400),
                cron: None,
                timezone: None,
                script_name: None,
                script_revision: None,
                mode: None,
            },
            Request::AddSchedule {
                board: app(),
                name: "report".to_owned(),
                every_secs: None,
                cron: Some("0 3 * * 1-5".to_owned()),
                timezone: Some("Europe/Berlin".to_owned()),
                script_name: Some("report".to_owned()),
                script_revision: Some(2),
                mode: None,
            },
            Request::AddSchedule {
                board: None,
                name: "digest".to_owned(),
                every_secs: Some(30),
                cron: None,
                timezone: None,
                script_name: None,
                script_revision: None,
                mode: None,
            },
            Request::ListSchedules {
                board: app(),
                all: false,
            },
            Request::ListSchedules {
                board: None,
                all: true,
            },
            Request::SetScheduleEnabled {
                board: None,
                name: "digest".to_owned(),
                enabled: false,
            },
            Request::SetScheduleEnabled {
                board: app(),
                name: "sweep".to_owned(),
                enabled: true,
            },
            Request::RemoveSchedule {
                board: app(),
                name: "sweep".to_owned(),
            },
        ]
    );
}

#[test]
fn schedule_usage_errors_exit_2_without_contacting_the_daemon() {
    let sandbox = Sandbox::configured(vec![]);
    let cases: &[&[&str]] = &[
        &["schedule", "add", "x"],
        &["schedule", "add", "x", "--every", "0"],
        &["schedule", "add", "x", "--every", "0s"],
        &["schedule", "add", "x", "--every", "5m1h"],
        &["schedule", "add", "x", "--every", "1h1h"],
        &["schedule", "add", "x", "--every", "1h30"],
        &["schedule", "add", "x", "--every", "1w"],
        &["schedule", "add", "x", "--every", "soon"],
        &[
            "schedule",
            "add",
            "x",
            "--every",
            "5m",
            "--cron",
            "* * * * *",
        ],
        &["schedule", "add", "x", "--every", "5m", "--tz", "UTC"],
        &["schedule", "add", "x", "--every", "5m", "--script", "a@0"],
        &[
            "schedule", "add", "x", "--every", "5m", "--all", "--board", "b",
        ],
        &["schedule", "list", "--all", "--board", "b"],
        &["schedule", "pause", "x", "--all", "--board", "b"],
        &["schedule", "remove"],
        &["wait", "--all", "--board", "b"],
    ];
    for args in cases {
        let run = sandbox.run(args);
        assert_eq!(run.code, Some(2), "{args:?}: {run:?}");
        assert!(!run.stderr.is_empty(), "{args:?}");
    }
    assert!(sandbox.requests().is_empty());
}

#[test]
fn wait_all_listens_for_fleet_events_without_a_board() {
    let sandbox = Sandbox::configured(vec![Err(ApiError::new(
        ErrorCode::Timeout,
        "no matching event",
    ))]);
    sandbox
        .run(&[
            "wait",
            "--all",
            "--event",
            "schedule.tick",
            "--timeout",
            "1s",
        ])
        .exits(4);
    assert_eq!(
        sandbox.requests()[0].request,
        Request::WaitEvent {
            board: None,
            channel: None,
            kinds: vec!["schedule.tick".to_owned()],
            since: None,
            timeout_ms: 1_000,
        }
    );
}

#[test]
fn exec_sends_the_lease_and_exits_with_the_command_status() {
    let executed = |outcome| {
        Ok(Response::LatchrunExecuted {
            alias: "deploy".to_owned(),
            operation_id: "sy-1".to_owned(),
            outcome,
            policy_denied_card: None,
        })
    };
    let sandbox = Sandbox::configured(vec![
        executed(slateyard_model::LatchrunExecResult::Completed { exit_code: 3 }),
        executed(slateyard_model::LatchrunExecResult::PolicyDenied {
            reason: "outside the session scope".to_owned(),
        }),
    ]);
    let inline = serde_json::to_string(&proof(42)).expect("proof");
    let run = sandbox
        .run(&["exec", "deploy", "42", "--proof", &inline])
        .exits(3);
    assert_eq!(run.stdout, "deploy (operation sy-1) exited with status 3\n");
    let run = sandbox
        .run(&["exec", "deploy", "42", "--proof", &inline])
        .exits(1);
    assert!(run.stdout.contains("refused by Latchrun policy"), "{run:?}");

    let requests = sandbox.requests();
    assert_eq!(
        requests[0].request,
        Request::ExecLatchrun {
            board: "app".to_owned(),
            thread: number(42),
            alias: "deploy".to_owned(),
            proof: proof(42),
        }
    );
}

#[test]
fn latchrun_alias_add_passes_the_exact_argv_after_the_separator() {
    let argv = vec![
        "/usr/bin/make".to_owned(),
        "deploy".to_owned(),
        "--dry-run".to_owned(),
    ];
    let sandbox = Sandbox::configured(vec![Ok(Response::LatchrunAlias {
        alias: slateyard_model::LatchrunAliasRecord {
            id: slateyard_model::LatchrunAliasId::new("alias-1").expect("id"),
            board_id: BoardId::new("board-1").expect("id"),
            name: "deploy".to_owned(),
            session: "work".to_owned(),
            argv: argv.clone(),
            repo_common_dir: None,
            worktree_root_prefix: None,
            approved_by: "human".to_owned(),
            created_at_ms: 0,
        },
    })]);
    let run = sandbox
        .run(&[
            "latchrun",
            "alias",
            "add",
            "deploy",
            "--session",
            "work",
            "--",
            "/usr/bin/make",
            "deploy",
            "--dry-run",
        ])
        .ok();
    assert_eq!(
        run.stdout,
        "alias deploy runs /usr/bin/make deploy --dry-run in Latchrun session work (approved by human)\n"
    );
    let requests = sandbox.requests();
    assert_eq!(
        requests[0].request,
        Request::AddLatchrunAlias {
            board: "app".to_owned(),
            name: "deploy".to_owned(),
            session: "work".to_owned(),
            argv,
            worktree_root_prefix: None,
        }
    );
}

#[test]
fn script_check_formats_the_file_and_run_previews_a_pinned_revision() {
    let preview = Ok(Response::ScriptRan {
        name: "std.finish".to_owned(),
        revision: 3,
        plan: slateyard_model::ScriptPlan {
            result: json!({"ok": true}),
            mutations: Vec::new(),
        },
        cards_posted: Vec::new(),
        mutations_applied: 0,
        dry_run: true,
    });
    let sandbox = Sandbox::configured(vec![
        Ok(Response::ScriptChecked {
            name: "tidy".to_owned(),
            digest: "a".repeat(64),
            dependencies: vec!["std.util".to_owned()],
            formatted: Some("return 1\n".to_owned()),
        }),
        preview,
    ]);
    let file = sandbox.write("tidy.lua", "return   1\n");
    let checked = sandbox
        .run(&["script", "check", "tidy", "tidy.lua", "--format"])
        .ok();
    assert!(checked.stdout.contains("formatted"), "{checked:?}");
    assert!(
        checked.stdout.contains("tidy passes every publish check"),
        "{checked:?}"
    );
    assert!(checked.stdout.contains("requires: std.util"), "{checked:?}");
    assert_eq!(fs::read_to_string(&file).expect("read"), "return 1\n");

    let previewed = sandbox
        .run(&[
            "script",
            "run",
            "std.finish@3",
            "--dry-run",
            "--no-proof",
            "--arg",
            "thread=7",
        ])
        .ok();
    assert!(previewed.stdout.contains("std.finish@3"), "{previewed:?}");
    // A revision pinned twice is ambiguous.
    sandbox
        .run(&["script", "run", "std.finish@3", "--revision", "2"])
        .exits(2);
    sandbox.run(&["script", "run", "std.finish@0"]).exits(2);

    let requests = sandbox.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].request,
        Request::CheckScript {
            name: "tidy".to_owned(),
            source: "return   1\n".to_owned(),
            format: true,
        }
    );
    assert_eq!(
        requests[1].request,
        Request::RunScript {
            board: "app".to_owned(),
            name: "std.finish".to_owned(),
            revision: Some(3),
            args: json!({"thread": 7}),
            proof: None,
            dry_run: true,
        }
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one request per hook and schedule scope"
)]
fn hook_and_schedule_scopes_default_to_the_workspace() {
    let hooks = || {
        Ok(Response::Hooks {
            hooks: Vec::new(),
            recent_runs: Vec::new(),
        })
    };
    let every = slateyard_model::ScheduleSpec::Every { seconds: 3_600 };
    let mut digest = schedule("digest", None, every.clone());
    digest.mode = slateyard_model::ScheduleMode::WorkspaceDigest;
    digest.script_name = Some("std.maintenance_digest".to_owned());
    digest.script_revision = Some(1);
    let mut sweep = schedule("sweep", None, every);
    sweep.mode = slateyard_model::ScheduleMode::ProjectFanout;
    sweep.script_name = Some("std.stale_sweep".to_owned());
    sweep.script_revision = Some(1);
    sweep.enabled = false;
    sweep.approval_status = slateyard_model::APPROVAL_PENDING.to_owned();
    sweep.approved_by = "claude-1".to_owned();
    let sandbox = Sandbox::configured(vec![
        hooks(),
        Ok(Response::HookRemoved {
            name: "notify".to_owned(),
        }),
        Ok(Response::Schedule { schedule: digest }),
        Ok(Response::Schedule { schedule: sweep }),
    ]);
    sandbox.run(&["hook", "list", "--project-only"]).ok();
    sandbox.run(&["hook", "remove", "notify"]).ok();
    let digested = sandbox
        .run(&[
            "schedule",
            "add",
            "digest",
            "--every",
            "1h",
            "--script",
            "std.maintenance_digest",
            "--digest",
            "--all",
        ])
        .ok();
    assert!(
        digested.stdout.contains("for the workspace"),
        "{digested:?}"
    );
    let swept = sandbox
        .run(&[
            "schedule",
            "add",
            "sweep",
            "--every",
            "1h",
            "--script",
            "std.stale_sweep",
            "--fanout",
            "--all",
        ])
        .ok();
    assert!(
        swept
            .stdout
            .contains("an operator resumes it with `slateyard schedule resume sweep --all`"),
        "{swept:?}"
    );
    // A digest reads every project, so it needs --all; both modes need a script.
    sandbox
        .run(&[
            "schedule", "add", "d", "--every", "1h", "--script", "x", "--digest",
        ])
        .exits(2);
    sandbox
        .run(&["schedule", "add", "f", "--every", "1h", "--fanout", "--all"])
        .exits(2);

    let requests: Vec<_> = sandbox
        .requests()
        .into_iter()
        .map(|envelope| envelope.request)
        .collect();
    assert_eq!(requests.len(), 4);
    assert_eq!(
        requests[0],
        Request::ListHooks {
            board: Some("app".to_owned())
        }
    );
    assert_eq!(
        requests[1],
        Request::RemoveHook {
            board: None,
            name: "notify".to_owned()
        }
    );
    let Request::AddSchedule {
        board: None,
        mode: Some(slateyard_model::ScheduleMode::WorkspaceDigest),
        ..
    } = &requests[2]
    else {
        panic!("expected a workspace digest, got {:?}", requests[2]);
    };
    let Request::AddSchedule {
        board: None,
        mode: Some(slateyard_model::ScheduleMode::ProjectFanout),
        script_name: Some(script),
        ..
    } = &requests[3]
    else {
        panic!("expected a fan-out, got {:?}", requests[3]);
    };
    assert_eq!(script, "std.stale_sweep");
}

fn workspace_stats() -> slateyard_api::WorkspaceStats {
    slateyard_api::WorkspaceStats {
        days: 2,
        totals: slateyard_api::StatsTotals {
            threads_open: 2,
            threads_done: 1,
            cards_total: 5,
            leases_completed: 3,
            leases_expired: 1,
            hook_runs_succeeded: 4,
            hook_runs_failed: 1,
            ..slateyard_api::StatsTotals::default()
        },
        projects: vec![slateyard_api::ProjectStats {
            board: "app".to_owned(),
            threads_open: 2,
            cards_total: 5,
            ..slateyard_api::ProjectStats::default()
        }],
        actors: vec![slateyard_api::ActorStats {
            actor: "claude-1".to_owned(),
            cards_posted: 5,
            leases_claimed: 4,
            leases_completed: 3,
            leases_expired: 1,
            avg_lease_secs: Some(90),
        }],
        card_types: vec![slateyard_api::NamedCount {
            name: "note".to_owned(),
            count: 5,
        }],
        daily: vec![
            slateyard_api::DailyActivity {
                date: "2026-12-05".to_owned(),
                ..slateyard_api::DailyActivity::default()
            },
            slateyard_api::DailyActivity {
                date: "2026-12-06".to_owned(),
                cards_posted: 5,
                ..slateyard_api::DailyActivity::default()
            },
        ],
        top_scripts: vec![slateyard_api::ScriptStats {
            script_name: "std.finish".to_owned(),
            runs_succeeded: 4,
            runs_failed: 1,
            mutations_applied: 2,
        }],
    }
}

#[test]
fn stats_reads_the_workspace_or_one_board_and_prints_json() {
    let reply = || {
        Ok(Response::WorkspaceStats {
            stats: workspace_stats(),
        })
    };
    // A repository configuration does not narrow the workspace statistics.
    let sandbox = Sandbox::configured(vec![reply(), reply()]);
    let json = sandbox.run(&["stats", "--days", "2", "--json"]).ok();
    assert_eq!(json.json()["kind"], "workspace_stats");
    assert_eq!(json.json()["stats"]["totals"]["threads_open"], 2);
    assert_eq!(json.json()["stats"]["daily"][1]["date"], "2026-12-06");
    assert_eq!(json.json()["stats"]["actors"][0]["avg_lease_secs"], 90);

    let human = sandbox.run(&["--board", "app", "stats"]).ok();
    assert!(
        human
            .stdout
            .starts_with("threads: 3 (2 open, 1 done, 0 cancelled)\n"),
        "{}",
        human.stdout
    );
    assert!(
        human.stdout.contains("(completion 75%)"),
        "{}",
        human.stdout
    );
    assert!(human.stdout.contains("(success 80%)"), "{}", human.stdout);
    assert!(human.stdout.contains("claude-1"), "{}", human.stdout);
    assert!(human.stdout.contains("last 2 days"), "{}", human.stdout);
    assert!(human.stdout.contains("std.finish"), "{}", human.stdout);

    let requests = sandbox.requests();
    assert_eq!(
        requests[0].request,
        Request::WorkspaceStats {
            boards: Vec::new(),
            days: Some(2),
        }
    );
    assert_eq!(
        requests[1].request,
        Request::WorkspaceStats {
            boards: vec!["app".to_owned()],
            days: None,
        }
    );
}

#[test]
fn stats_rejects_out_of_range_days_without_contacting_the_daemon() {
    let sandbox = Sandbox::new(Vec::new());
    sandbox.run(&["stats", "--days", "0"]).exits(2);
    sandbox.run(&["stats", "--days", "91"]).exits(2);
    assert!(sandbox.requests().is_empty());
}
