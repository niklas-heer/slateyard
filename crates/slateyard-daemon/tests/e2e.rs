//! Real-process end-to-end tests for Release 0.1.
//!
//! Every test runs the real `slateyard-daemon` binary in its own temporary directory with its
//! own socket, database, worktree root, and dedicated tmux server (`-L slateyard-e2e-<pid>-<n>`,
//! configured from `/dev/null`). A drop guard kills the daemon and that tmux server, so a
//! failing test leaves no processes behind.

#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "test fixtures should fail loudly with context"
)]

use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;
use slateyard_api::Response;
use slateyard_client::{
    ClaimParams, ClientError, InitBoardParams, PostCardParams, SlateyardClient, WaitParams,
    discover_lease_proof,
};
use slateyard_core::{
    Admission, BoardStore, ClaimThread, CreateThread, InitBoard, ReleaseLease, SYSTEM_ACTOR,
    SystemClock, WriteContext,
};
use slateyard_model::{
    AttemptDisposition, AttemptId, EffectKind, ErrorCode, LeaseProof, RequestId, RunnerKind,
    SessionHandle, SessionState, SystemIdSource, ThreadNumber, ThreadState,
};
use slateyard_workbench::{
    SessionBackend as _, SessionStartSpec, TmuxBackend, WorktreeManager, tmux_session_name,
};
use tempfile::TempDir;

const DAEMON: &str = env!("CARGO_BIN_EXE_slateyard-daemon");
const READY_TIMEOUT: Duration = Duration::from_secs(20);
const EXIT_TIMEOUT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(20);

/// Variables that would point a child process at the user's own Slateyard, Git, or tmux.
const SCRUBBED_ENV: &[&str] = &[
    "SLATEYARD_SOCKET",
    "SLATEYARD_DATA_DIR",
    "SLATEYARD_AGENT",
    "SLATEYARD_BOARD",
    "SLATEYARD_THREAD",
    "SLATEYARD_PROOF_PATH",
    "TMUX",
    "TMUX_PANE",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
];

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

/// An isolated daemon environment. Dropping it kills every process it started.
struct Harness {
    dir: TempDir,
    socket: PathBuf,
    db: PathBuf,
    worktrees: PathBuf,
    tmux_socket: String,
    daemon: Option<Child>,
}

impl Harness {
    fn new() -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let dir = tempfile::Builder::new()
            .prefix("sy-e2e")
            .tempdir()
            .expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical tempdir");
        Self {
            socket: root.join("run").join("daemon.sock"),
            db: root.join("data").join("slateyard.db"),
            worktrees: root.join("data").join("worktrees"),
            tmux_socket: format!("slateyard-e2e-{}-{id}", std::process::id()),
            dir,
            daemon: None,
        }
    }

    fn root(&self) -> PathBuf {
        self.dir.path().canonicalize().expect("canonical tempdir")
    }

    fn log_path(&self) -> PathBuf {
        self.root().join("daemon.log")
    }

    fn log(&self) -> String {
        fs::read_to_string(self.log_path()).unwrap_or_default()
    }

    fn daemon_flags(&self) -> Vec<String> {
        vec![
            "--socket".to_owned(),
            path_str(&self.socket),
            "--db".to_owned(),
            path_str(&self.db),
            "--worktrees-root".to_owned(),
            path_str(&self.worktrees),
            "--tmux-socket".to_owned(),
            self.tmux_socket.clone(),
            "--tmux-config".to_owned(),
            "/dev/null".to_owned(),
            "--sweep-interval-ms".to_owned(),
            "100".to_owned(),
        ]
    }

    fn spawn_daemon(&mut self) {
        assert!(self.daemon.is_none(), "a daemon is already running");
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log_path())
            .expect("daemon log");
        let mut command = Command::new(DAEMON);
        command
            .args(self.daemon_flags())
            .env("SLATEYARD_LOG", "debug")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log);
        isolate(&mut command, &self.root());
        self.daemon = Some(command.spawn().expect("spawn slateyard-daemon"));
        self.wait_ready();
    }

    fn wait_ready(&mut self) {
        let deadline = deadline(READY_TIMEOUT);
        loop {
            if self.client().ping().is_ok() {
                return;
            }
            if let Some(child) = self.daemon.as_mut()
                && let Some(status) = child.try_wait().expect("try_wait")
            {
                panic!("daemon exited early with {status}:\n{}", self.log());
            }
            assert!(
                Instant::now() < deadline,
                "daemon did not become ready:\n{}",
                self.log()
            );
            thread::sleep(POLL);
        }
    }

    fn client(&self) -> SlateyardClient {
        SlateyardClient::new(&self.socket).with_timeout(Duration::from_mins(1))
    }

    /// `SIGKILL` the daemon, as a crash or OOM kill would.
    fn kill_daemon(&mut self) {
        let mut child = self.daemon.take().expect("running daemon");
        child.kill().expect("SIGKILL daemon");
        child.wait().expect("reap daemon");
    }

    /// Ask the daemon to shut down and wait for the process to exit cleanly.
    fn stop_daemon(&mut self) {
        self.client().shutdown().expect("shutdown");
        let mut child = self.daemon.take().expect("running daemon");
        let status = wait_for_exit(&mut child);
        assert!(
            status.success(),
            "daemon exited with {status}:\n{}",
            self.log()
        );
        assert!(!self.socket.exists(), "daemon left its socket behind");
    }

    fn tmux(&self) -> TmuxBackend {
        TmuxBackend::with_socket_name(&self.tmux_socket).config_file("/dev/null")
    }

    fn init_repo(&self) -> PathBuf {
        let repo = self.root().join("repo");
        fs::create_dir_all(&repo).expect("repo dir");
        git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("README.md"), "# demo\n").expect("readme");
        git(&repo, &["add", "README.md"]);
        git(&repo, &["commit", "-q", "-m", "initial"]);
        repo
    }

    /// Run the real `slateyard` CLI with `--json` and decode the response.
    fn cli(&self, cli: &Path, cwd: &Path, args: &[&str]) -> Response {
        let output = self.cli_output(cli, cwd, args);
        assert!(
            output.status.success(),
            "slateyard {args:?} failed ({}): {}\n--- daemon log ---\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr),
            self.log()
        );
        serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "slateyard {args:?} printed non-response JSON ({error}): {}",
                String::from_utf8_lossy(&output.stdout)
            )
        })
    }

    fn cli_output(&self, cli: &Path, cwd: &Path, args: &[&str]) -> Output {
        let mut command = Command::new(cli);
        command
            .arg("--json")
            .arg("--no-auto-start")
            .arg("--socket")
            .arg(&self.socket)
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::null());
        isolate(&mut command, &self.root());
        command.output().expect("run slateyard CLI")
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        if let Some(mut child) = self.daemon.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Ok(pid) = fs::read_to_string(self.root().join("autostart.pid")) {
            let _ = Command::new("kill")
                .args(["-9", pid.trim()])
                .stderr(Stdio::null())
                .status();
        }
        let _ = Command::new("tmux")
            .args(["-L", &self.tmux_socket, "kill-server"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        // tmux leaves its socket file behind when the server exits.
        if let Ok(metadata) = fs::metadata(self.dir.path()) {
            let tmux_dir = std::env::var_os("TMUX_TMPDIR")
                .filter(|dir| !dir.is_empty())
                .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from)
                .join(format!("tmux-{}", metadata.uid()));
            let _ = fs::remove_file(tmux_dir.join(&self.tmux_socket));
        }
    }
}

fn isolate(command: &mut Command, root: &Path) {
    for name in SCRUBBED_ENV {
        command.env_remove(name);
    }
    command
        .env("SLATEYARD_DATA_DIR", root.join("data"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Slateyard E2E")
        .env("GIT_AUTHOR_EMAIL", "e2e@example.invalid")
        .env("GIT_COMMITTER_NAME", "Slateyard E2E")
        .env("GIT_COMMITTER_EMAIL", "e2e@example.invalid");
}

fn git(dir: &Path, args: &[&str]) {
    let mut command = Command::new("git");
    command.args(args).current_dir(dir).stdin(Stdio::null());
    isolate(&mut command, dir);
    let output = command.output().expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn path_str(path: &Path) -> String {
    path.to_str().expect("UTF-8 path").to_owned()
}

fn deadline(timeout: Duration) -> Instant {
    Instant::now().checked_add(timeout).expect("deadline")
}

fn wait_for_exit(child: &mut Child) -> std::process::ExitStatus {
    let deadline = deadline(EXIT_TIMEOUT);
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            return status;
        }
        assert!(Instant::now() < deadline, "daemon did not exit");
        thread::sleep(POLL);
    }
}

fn tmux_available() -> bool {
    let available = Command::new("tmux")
        .arg("-V")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !available {
        eprintln!("skipping: tmux is not installed");
    }
    available
}

/// The `slateyard` CLI binary next to the daemon, built by any workspace-wide `cargo test`.
fn cli_binary() -> Option<PathBuf> {
    let cli = Path::new(DAEMON).with_file_name("slateyard");
    if cli.is_file() {
        Some(cli)
    } else {
        eprintln!(
            "skipping: {} is missing; run `cargo build -p slateyard-cli` or the workspace tests",
            cli.display()
        );
        None
    }
}

fn thread_number(value: u64) -> ThreadNumber {
    ThreadNumber::new(value).expect("thread number")
}

fn api_code(error: &ClientError) -> ErrorCode {
    error
        .api_error()
        .unwrap_or_else(|| panic!("expected a daemon error, got {error}"))
        .code
}

/// The runner session must be gone once its lease is released.
fn assert_session_stopped(tmux: &TmuxBackend, session: &SessionHandle) {
    let state = tmux.observe(session);
    assert!(
        matches!(state, SessionState::Missing | SessionState::Exited { .. }),
        "session still running after release: {state:?}"
    );
}

/// Register a Git-backed board for `repo`, as `slateyard init` would.
fn init_git_board(client: &SlateyardClient, name: &str, repo: &Path) {
    let common_dir = WorktreeManager::resolve_git_common_dir(repo).expect("git common dir");
    client
        .init_board(InitBoardParams {
            name: name.to_owned(),
            repo_root: Some(path_str(repo)),
            git_common_dir: Some(path_str(&common_dir)),
            default_channel: None,
        })
        .expect("init board");
}

fn claim(board: &str, thread: u64, actor: &str, runner: RunnerKind, worktree: bool) -> ClaimParams {
    ClaimParams {
        board: board.to_owned(),
        thread: Some(thread_number(thread)),
        channel: None,
        label: None,
        actor: actor.to_owned(),
        ttl_secs: Some(600),
        worktree,
        runner,
        command: if runner == RunnerKind::Tmux {
            vec!["sleep".to_owned(), "30".to_owned()]
        } else {
            Vec::new()
        },
        base_commit: None,
        from_attempt: None,
        resume: false,
    }
}

fn post(
    board: &str,
    thread: u64,
    card_type: &str,
    data: serde_json::Value,
    proof: Option<LeaseProof>,
) -> PostCardParams {
    PostCardParams {
        board: board.to_owned(),
        thread: thread_number(thread),
        card_type: card_type.to_owned(),
        data,
        proof,
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the whole CLI lifecycle reads best as one story"
)]
fn cli_lifecycle_runs_git_worktree_and_tmux_session() {
    if !tmux_available() {
        return;
    }
    let Some(cli) = cli_binary() else {
        return;
    };
    let mut harness = Harness::new();
    let repo = harness.init_repo();
    harness.spawn_daemon();

    let Response::Board { board, .. } = harness.cli(&cli, &repo, &["init"]) else {
        panic!("init did not return a board");
    };
    assert_eq!(board.name, "repo");
    assert_eq!(board.repo_root.as_deref(), Some(path_str(&repo).as_str()));
    assert!(repo.join(".slateyard.toml").is_file());

    let Response::Channel { channel } = harness.cli(&cli, &repo, &["channel", "add", "backend"])
    else {
        panic!("channel add did not return a channel");
    };
    assert_eq!(channel.name, "backend");

    let Response::Thread { thread } = harness.cli(
        &cli,
        &repo,
        &["thread", "new", "Fix the parser", "--channel", "backend"],
    ) else {
        panic!("thread new did not return a thread");
    };
    assert_eq!(thread.number, thread_number(1));

    let Response::Claimed {
        actor,
        proof,
        worktree,
        session,
        ..
    } = harness.cli(
        &cli,
        &repo,
        &[
            "--agent", "claude-1", "claim", "1", "--runner", "tmux", "--", "sleep", "30",
        ],
    )
    else {
        panic!("claim did not return a lease");
    };
    assert_eq!(actor, "claude-1");
    let worktree = worktree.expect("claim provisioned a worktree");
    let session = session.expect("claim started a tmux session");
    let worktree_path = PathBuf::from(&worktree.path);
    assert!(worktree_path.is_dir(), "worktree missing");
    assert!(
        worktree_path.starts_with(&harness.worktrees),
        "worktree {} is outside the managed root",
        worktree.path
    );
    let proof_path = WorktreeManager::proof_path_for_worktree(&worktree_path).expect("proof path");
    assert!(proof_path.ends_with("slateyard-proof"));
    assert!(proof_path.is_file(), "lease proof was not written");
    assert_eq!(
        fs::metadata(&proof_path)
            .expect("proof metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        WorktreeManager::read_proof(&worktree_path).expect("read proof"),
        Some(proof.clone())
    );
    assert_eq!(
        worktree.base_commit,
        WorktreeManager::resolve_head_commit(&repo).expect("repo head")
    );

    let Response::Status { active, .. } = harness.cli(&cli, &repo, &["status"]) else {
        panic!("status did not return a snapshot");
    };
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].session_state, Some(SessionState::Alive));
    let lease = active[0].thread.active_lease.clone().expect("active lease");
    assert_eq!(lease.session.as_ref(), Some(&session));

    // Inside the worktree the CLI discovers the proof on its own, and progress cards renew.
    let Response::CardPosted {
        card,
        renewed,
        remaining_ms,
    } = harness.cli(
        &cli,
        &worktree_path,
        &[
            "post",
            "1",
            "result",
            "--data",
            r#"{"commit":"abc1234","tests_passed":3,"tests_failed":0}"#,
        ],
    )
    else {
        panic!("post result did not return a card");
    };
    assert!(renewed, "posting a result must renew the lease");
    assert!(remaining_ms.is_some_and(|ms| ms > 0));
    assert_eq!(card.actor, "claude-1");
    assert_eq!(card.attempt_id.as_ref(), Some(&proof.attempt_id));

    let Response::CardPosted { renewed, .. } = harness.cli(
        &cli,
        &worktree_path,
        &[
            "post",
            "1",
            "handoff",
            "--data",
            r#"{"summary":"parser fixed"}"#,
        ],
    ) else {
        panic!("post handoff did not return a card");
    };
    assert!(renewed);

    let Response::Released { state, .. } =
        harness.cli(&cli, &worktree_path, &["release", "--done"])
    else {
        panic!("release did not return a release");
    };
    assert_eq!(state, ThreadState::Done);
    assert_session_stopped(&harness.tmux(), &session);
    assert!(worktree_path.is_dir(), "release must preserve the worktree");

    let Response::ThreadDetail {
        thread,
        cards,
        attempts,
        ..
    } = harness.cli(&cli, &repo, &["show", "1"])
    else {
        panic!("show did not return a thread");
    };
    assert_eq!(thread.state, ThreadState::Done);
    assert!(thread.active_lease.is_none());
    let kinds: Vec<_> = cards.iter().map(|card| card.card_type.as_str()).collect();
    assert_eq!(kinds, ["result", "handoff"]);
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].disposition, AttemptDisposition::Completed);

    let Response::Status { active, .. } = harness.cli(&cli, &repo, &["status"]) else {
        panic!("status did not return a snapshot");
    };
    assert!(active.is_empty());

    let Response::ShuttingDown = harness.cli(&cli, &repo, &["daemon", "stop"]) else {
        panic!("daemon stop was not acknowledged");
    };
    let status = wait_for_exit(harness.daemon.as_mut().expect("daemon"));
    harness.daemon = None;
    assert!(status.success(), "daemon exited with {status}");
    assert!(!harness.socket.exists());
}

#[test]
fn sigkill_recovery_reconnects_live_lease_and_tmux_session() {
    if !tmux_available() {
        return;
    }
    let mut harness = Harness::new();
    let repo = harness.init_repo();
    harness.spawn_daemon();
    let client = harness.client();
    init_git_board(&client, "crash", &repo);
    client
        .create_thread("crash", "general", "Survive a crash", Vec::new())
        .expect("thread");
    let claimed = client
        .claim_thread(claim("crash", 1, "claude-1", RunnerKind::Tmux, true))
        .expect("claim");
    let session = claimed.session.clone().expect("tmux session");
    let worktree = claimed.worktree.clone().expect("worktree");
    let before = client.ping().expect("ping");

    harness.kill_daemon();
    assert!(
        harness.socket.exists(),
        "SIGKILL leaves the socket file behind"
    );
    assert_eq!(harness.tmux().observe(&session), SessionState::Alive);

    harness.spawn_daemon();
    let client = harness.client();
    let after = client.ping().expect("ping after restart");
    assert_eq!(after.instance_id, before.instance_id);

    let status = client.status(Some("crash")).expect("status");
    assert_eq!(
        status.active.len(),
        1,
        "the lease must survive a daemon crash"
    );
    let lease = status.active[0]
        .thread
        .active_lease
        .clone()
        .expect("active lease");
    assert_eq!(lease.attempt_id, claimed.proof.attempt_id);
    assert_eq!(lease.session.as_ref(), Some(&session));
    assert_eq!(status.active[0].session_state, Some(SessionState::Alive));

    // The proof discovered in the worktree still works against the new daemon process.
    let proof = discover_lease_proof(Path::new(&worktree.path))
        .expect("discover proof")
        .expect("proof in worktree");
    assert_eq!(proof, claimed.proof);
    let posted = client
        .post_card(post(
            "crash",
            1,
            "status",
            json!({ "state": "recovered" }),
            Some(proof.clone()),
        ))
        .expect("post with original proof");
    assert!(posted.renewed);
    assert_eq!(posted.card.actor, "claude-1");

    let attach = client
        .attach_info("crash", thread_number(1))
        .expect("attach info");
    assert_eq!(attach.attach.program, "tmux");
    assert!(attach.attach.args.contains(&harness.tmux_socket));

    let released = client
        .release_lease("crash", thread_number(1), proof, false, false)
        .expect("release with original proof");
    assert_eq!(released.state, ThreadState::Open);
    assert_session_stopped(&harness.tmux(), &session);
    assert!(Path::new(&worktree.path).is_dir());
    harness.stop_daemon();
}

#[test]
fn wait_wakes_on_new_cards_and_times_out_otherwise() {
    let mut harness = Harness::new();
    harness.spawn_daemon();
    let client = harness.client();
    client
        .init_board(InitBoardParams {
            name: "waits".to_owned(),
            repo_root: None,
            git_common_dir: None,
            default_channel: None,
        })
        .expect("board");
    client
        .create_thread("waits", "general", "Watch me", Vec::new())
        .expect("thread");
    let since = client.ping().expect("ping").cursor;

    let waiter = harness.client();
    let started = Instant::now();
    let pending = thread::spawn(move || {
        let event = waiter.wait_event(WaitParams {
            board: Some("waits".to_owned()),
            channel: None,
            kinds: vec!["card.posted".to_owned()],
            since: Some(since),
            timeout_ms: 30_000,
        });
        (event, started.elapsed())
    });
    thread::sleep(Duration::from_millis(400));
    // A non-matching event must not wake the waiter with the wrong answer.
    client
        .label_thread("waits", thread_number(1), "urgent", true)
        .expect("label");
    thread::sleep(Duration::from_millis(100));
    let posted = client
        .post_card(post("waits", 1, "note", json!({ "text": "ping" }), None))
        .expect("post note");
    let posted_at = started.elapsed();
    let (event, woke_at) = pending.join().expect("waiter thread");
    let event = event.expect("wait returned an event");
    assert_eq!(event.kind, "card.posted");
    assert_eq!(event.entity_id, posted.card.id.as_str());
    assert!(event.seq > since);
    assert!(
        woke_at >= posted_at,
        "the waiter returned before the card existed"
    );
    assert!(
        woke_at.saturating_sub(posted_at) < Duration::from_secs(2),
        "the waiter woke {:?} after the post",
        woke_at.saturating_sub(posted_at)
    );
    // The human post used the default actor.
    assert!(!posted.card.actor.is_empty());

    // An event already in the log is returned at once.
    let event = client
        .wait_event(WaitParams {
            board: Some("waits".to_owned()),
            channel: None,
            kinds: vec!["thread.labeled".to_owned()],
            since: Some(since),
            timeout_ms: 1_000,
        })
        .expect("past event");
    assert_eq!(event.kind, "thread.labeled");

    let cursor = client.ping().expect("ping").cursor;
    let started = Instant::now();
    let error = client
        .wait_event(WaitParams {
            board: Some("waits".to_owned()),
            channel: None,
            kinds: vec!["card.posted".to_owned()],
            since: Some(cursor),
            timeout_ms: 300,
        })
        .expect_err("nothing matches");
    assert_eq!(api_code(&error), ErrorCode::Timeout);
    assert!(started.elapsed() >= Duration::from_millis(300));
    harness.stop_daemon();
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "backup, restore, and the first startup on the copy read best as one story"
)]
fn online_backup_restores_by_rotating_on_startup_and_rejects_old_proofs() {
    let mut harness = Harness::new();
    harness.spawn_daemon();
    let client = harness.client();
    client
        .init_board(InitBoardParams {
            name: "backups".to_owned(),
            repo_root: None,
            git_common_dir: None,
            default_channel: None,
        })
        .expect("board");
    client
        .create_thread("backups", "general", "Keep me safe", Vec::new())
        .expect("thread");
    let claimed = client
        .claim_thread(claim("backups", 1, "claude-1", RunnerKind::None, false))
        .expect("claim");

    let backup = harness.root().join("backup.db");
    let written = client.backup(&path_str(&backup)).expect("backup");
    assert_eq!(written, path_str(&backup));
    assert!(backup.is_file());
    assert_eq!(
        fs::metadata(&backup)
            .expect("backup metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600,
        "backups hold board data and must be private"
    );
    let bytes = fs::read(&backup).expect("read backup");
    let token = claimed.proof.token.as_bytes();
    assert!(
        !bytes.windows(token.len()).any(|window| window == token),
        "the backup holds a live proof token"
    );
    let error = client
        .backup(&path_str(&backup))
        .expect_err("backups never overwrite");
    assert_eq!(api_code(&error), ErrorCode::AlreadyExists);
    let error = client.backup("relative.db").expect_err("relative path");
    assert_eq!(api_code(&error), ErrorCode::InvalidInput);

    // The live database still honours the proof, and its log moves past the backup.
    client
        .renew_lease("backups", thread_number(1), claimed.proof.clone(), None)
        .expect("renew on the live daemon");
    for text in ["one", "two", "three", "four", "five", "six"] {
        client
            .post_card(post("backups", 1, "note", json!({ "text": text }), None))
            .expect("note");
    }
    let live_cursor = client.ping().expect("ping").cursor;
    harness.stop_daemon();

    // Restore by serving the copy as it is: startup rotates its identity by itself.
    harness.db = backup;
    harness.spawn_daemon();
    let client = harness.client();
    assert_ne!(
        client.ping().expect("ping").instance_id,
        claimed.proof.instance_id
    );
    let error = client
        .renew_lease("backups", thread_number(1), claimed.proof.clone(), None)
        .expect_err("old proof after restore");
    assert_eq!(api_code(&error), ErrorCode::LeaseStale);
    let error = client
        .post_card(post(
            "backups",
            1,
            "status",
            json!({ "state": "still here?" }),
            Some(claimed.proof),
        ))
        .expect_err("old proof cannot post progress");
    assert_eq!(api_code(&error), ErrorCode::LeaseStale);
    let detail = client
        .get_thread("backups", thread_number(1))
        .expect("thread detail");
    assert_eq!(
        detail.attempts[0].disposition,
        AttemptDisposition::Invalidated
    );

    // A waiter holding a cursor from the live log fails at once instead of hanging.
    let restored_cursor = client.ping().expect("ping").cursor;
    assert!(live_cursor > restored_cursor, "the restored log is behind");
    let started = Instant::now();
    let error = client
        .wait_event(WaitParams {
            board: Some("backups".to_owned()),
            channel: None,
            kinds: Vec::new(),
            since: Some(live_cursor),
            timeout_ms: 30_000,
        })
        .expect_err("a cursor ahead of the log");
    assert_eq!(api_code(&error), ErrorCode::InvalidInput);
    assert!(
        error.to_string().contains("ahead of current board log"),
        "{error}"
    );
    assert!(started.elapsed() < Duration::from_secs(10));

    // The invalidated lease no longer blocks the thread.
    client
        .claim_thread(claim("backups", 1, "claude-2", RunnerKind::None, false))
        .expect("claim after restore");
    harness.stop_daemon();

    // Startup rotated once; a later restart keeps the identity.
    let instance = {
        harness.spawn_daemon();
        let instance = harness.client().ping().expect("ping").instance_id;
        harness.stop_daemon();
        instance
    };
    harness.spawn_daemon();
    assert_eq!(harness.client().ping().expect("ping").instance_id, instance);
    harness.stop_daemon();
}

#[test]
fn client_auto_starts_the_daemon_binary() {
    let harness = Harness::new();
    let root = harness.root();
    let pid_file = root.join("autostart.pid");
    let wrapper = root.join("start-daemon.sh");
    // The client passes only `--socket`; the wrapper keeps every other path inside the sandbox.
    let flags: Vec<String> = harness
        .daemon_flags()
        .into_iter()
        .skip(2)
        .map(|flag| format!("'{flag}'"))
        .collect();
    let unset = format!("unset {}\n", SCRUBBED_ENV.join(" "));
    let script = format!(
        "#!/bin/sh\n{unset}echo $$ > '{}'\nexec '{DAEMON}' \"$@\" {} 2>>'{}'\n",
        path_str(&pid_file),
        flags.join(" "),
        path_str(&harness.log_path()),
    );
    fs::write(&wrapper, script).expect("write wrapper");
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).expect("chmod wrapper");

    assert!(!harness.socket.exists());
    let client = SlateyardClient::with_auto_start(&harness.socket, true)
        .with_daemon_program(&wrapper)
        .with_timeout(Duration::from_secs(30));
    // Another test thread can fork while it briefly holds the wrapper's write handle, and
    // exec then fails with ETXTBSY. Nothing was started in that case, so try again.
    let mut attempts = 0;
    let pong = loop {
        match client.ping() {
            Ok(pong) => break pong,
            Err(ClientError::AutoStart(message))
                if message.contains("os error 26") && attempts < 20 =>
            {
                attempts += 1;
                thread::sleep(POLL);
            }
            Err(error) => panic!(
                "auto-start failed: {error}\n--- daemon log ---\n{}",
                harness.log()
            ),
        }
    };
    assert!(harness.socket.exists());
    assert!(
        harness.db.is_file(),
        "the daemon used the sandboxed database"
    );
    let mode = fs::metadata(&harness.socket)
        .expect("socket metadata")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600, "socket must be private");
    let socket_dir_mode = fs::metadata(harness.socket.parent().expect("socket dir"))
        .expect("socket dir metadata")
        .permissions()
        .mode();
    assert_eq!(
        socket_dir_mode & 0o777,
        0o700,
        "socket directory must be private"
    );

    // A second daemon on the same socket refuses to start.
    let mut second = Command::new(DAEMON);
    second
        .args(harness.daemon_flags())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    isolate(&mut second, &root);
    let output = second.output().expect("second daemon");
    assert!(!output.status.success(), "a second daemon must not start");
    assert_eq!(client.ping().expect("first daemon still answers"), pong);

    client.shutdown().expect("shutdown");
    let pid = fs::read_to_string(&pid_file).expect("pid file");
    let deadline = deadline(EXIT_TIMEOUT);
    while process_alive(pid.trim()) {
        assert!(
            Instant::now() < deadline,
            "auto-started daemon did not exit"
        );
        thread::sleep(POLL);
    }
    assert!(!harness.socket.exists());
    let error = SlateyardClient::new(&harness.socket)
        .ping()
        .expect_err("daemon is gone");
    assert_eq!(error.code(), ErrorCode::Unavailable);
}

fn process_alive(pid: &str) -> bool {
    Command::new("kill")
        .args([OsStr::new("-0"), OsStr::new(pid)])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[test]
fn runner_without_worktree_gets_a_private_proof_file() {
    if !tmux_available() {
        return;
    }
    let mut harness = Harness::new();
    harness.spawn_daemon();
    let client = harness.client();
    client
        .init_board(InitBoardParams {
            name: "plain".to_owned(),
            repo_root: None,
            git_common_dir: None,
            default_channel: None,
        })
        .expect("board");
    client
        .create_thread("plain", "general", "No repository", Vec::new())
        .expect("thread");
    let copy = harness.root().join("seen-proof.json");
    let mut params = claim("plain", 1, "codex-1", RunnerKind::Tmux, true);
    params.command = vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        format!(
            "cp \"$SLATEYARD_PROOF_PATH\" '{}' && sleep 30",
            path_str(&copy)
        ),
    ];
    let claimed = client.claim_thread(params).expect("claim");
    assert!(claimed.worktree.is_none(), "a plain board has no worktree");
    let session = claimed.session.clone().expect("tmux session");

    let deadline = deadline(READY_TIMEOUT);
    while !copy.is_file() {
        assert!(
            Instant::now() < deadline,
            "the session never read its proof"
        );
        thread::sleep(POLL);
    }
    let seen: LeaseProof =
        serde_json::from_str(&fs::read_to_string(&copy).expect("copied proof")).expect("proof");
    assert_eq!(seen, claimed.proof);
    let proof_file = harness
        .root()
        .join("data")
        .join("slateyard-proofs")
        .join(format!("{}.json", claimed.proof.attempt_id));
    assert!(proof_file.is_file());
    assert_eq!(
        fs::metadata(&proof_file)
            .expect("proof metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    client
        .release_lease("plain", thread_number(1), claimed.proof, true, false)
        .expect("release");
    assert!(!proof_file.exists(), "release removes the proof file");
    assert_session_stopped(&harness.tmux(), &session);
    harness.stop_daemon();
}

#[test]
fn failed_worktree_provisioning_gives_the_lease_back() {
    let mut harness = Harness::new();
    let repo = harness.init_repo();
    harness.spawn_daemon();
    let client = harness.client();
    init_git_board(&client, "broken", &repo);
    client
        .create_thread("broken", "general", "Bad base", Vec::new())
        .expect("thread");

    let mut params = claim("broken", 1, "claude-1", RunnerKind::None, true);
    params.base_commit = Some("no-such-commit".to_owned());
    let error = client
        .claim_thread(params)
        .expect_err("unknown base commit");
    assert!(
        error.api_error().is_some(),
        "expected a daemon error: {error}"
    );

    let detail = client
        .get_thread("broken", thread_number(1))
        .expect("thread detail");
    assert!(
        detail.thread.active_lease.is_none(),
        "the failed claim was released"
    );
    assert_eq!(detail.attempts.len(), 1);
    assert_eq!(detail.attempts[0].disposition, AttemptDisposition::Released);

    let claimed = client
        .claim_thread(claim("broken", 1, "claude-2", RunnerKind::None, true))
        .expect("a later claim succeeds");
    assert!(claimed.worktree.is_some());
    harness.stop_daemon();
}

#[test]
fn identical_claim_retry_after_head_moves_returns_the_original_proof() {
    let mut harness = Harness::new();
    let repo = harness.init_repo();
    harness.spawn_daemon();
    let client = harness.client();
    init_git_board(&client, "moving", &repo);
    client
        .create_thread("moving", "general", "Retry me", Vec::new())
        .expect("thread");

    let retrying = harness
        .client()
        .with_request_id(Some(RequestId::new("claim-once").expect("request id")));
    let first = retrying
        .claim_thread(claim("moving", 1, "claude-1", RunnerKind::None, true))
        .expect("claim");
    let worktree = first.worktree.clone().expect("worktree");

    // The repository HEAD advances before the client retries the same request.
    fs::write(repo.join("NEXT.md"), "next\n").expect("write");
    git(&repo, &["add", "NEXT.md"]);
    git(&repo, &["commit", "-q", "-m", "next"]);
    let head = WorktreeManager::resolve_head_commit(&repo).expect("head");
    assert_ne!(head, worktree.base_commit);

    let retry = retrying
        .claim_thread(claim("moving", 1, "claude-1", RunnerKind::None, true))
        .unwrap_or_else(|error| panic!("identical retry failed: {error}"));
    assert_eq!(retry.proof, first.proof);
    assert_eq!(retry.worktree, first.worktree);
    harness.stop_daemon();
}

#[test]
fn failed_worktree_retry_never_starts_tmux_in_the_original_checkout() {
    if !tmux_available() {
        return;
    }
    let mut harness = Harness::new();
    let repo = harness.init_repo();
    harness.spawn_daemon();
    let client = harness.client();
    init_git_board(&client, "broken", &repo);
    client
        .create_thread("broken", "general", "Bad base", Vec::new())
        .expect("thread");

    let mut params = claim("broken", 1, "claude-1", RunnerKind::Tmux, true);
    params.base_commit = Some("no-such-commit".to_owned());
    params.command = vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        "touch ran-here; sleep 30".to_owned(),
    ];
    let retrying = harness
        .client()
        .with_request_id(Some(RequestId::new("claim-broken").expect("request id")));
    let first = retrying
        .claim_thread(params.clone())
        .expect_err("unknown base commit");
    assert!(first.api_error().is_some(), "{first}");
    // The retry replays the saved claim; its runner start must stay failed.
    let retry = retrying
        .claim_thread(params)
        .expect_err("the failed claim stays failed");
    assert!(retry.api_error().is_some(), "{retry}");

    let detail = client
        .get_thread("broken", thread_number(1))
        .expect("thread detail");
    assert_eq!(detail.attempts.len(), 1);
    let attempt = &detail.attempts[0];
    assert_eq!(attempt.disposition, AttemptDisposition::Released);
    assert!(attempt.session.is_none(), "no runner session was attached");
    let session = SessionHandle {
        kind: RunnerKind::Tmux,
        attempt_id: attempt.attempt_id.clone(),
        session_id: tmux_session_name("broken", thread_number(1), &attempt.attempt_id)
            .expect("session name"),
        pane_id: None,
    };
    assert_eq!(harness.tmux().observe(&session), SessionState::Missing);
    thread::sleep(Duration::from_millis(300));
    assert!(
        !repo.join("ran-here").exists(),
        "the runner ran in the original checkout"
    );
    harness.stop_daemon();
}

/// Claim a tmux runner directly in the store and start its session without attaching it,
/// as a daemon that crashed between `tmux new-session` and `attach_session` would leave it.
fn orphaned_runner(
    harness: &Harness,
    store: &mut BoardStore,
    thread: u64,
) -> (LeaseProof, SessionHandle) {
    let claimed = store
        .claim_thread(
            &WriteContext::new("claude-1").expect("ctx"),
            &ClaimThread {
                board: "orphans".to_owned(),
                thread: Some(thread_number(thread)),
                ttl_secs: Some(600),
                runner: RunnerKind::Tmux,
                command: vec!["sleep".to_owned(), "30".to_owned()],
                ..ClaimThread::default()
            },
        )
        .expect("claim");
    let start = claimed
        .effects
        .iter()
        .find(|effect| effect.kind == EffectKind::RunnerStart)
        .expect("runner start intent");
    let admitted = store
        .admit_effect(&WriteContext::new(SYSTEM_ACTOR).expect("ctx"), &start.id)
        .expect("admit");
    assert!(matches!(admitted, Admission::Admitted(_)));
    let attempt_id: AttemptId = claimed.proof.attempt_id.clone();
    let session = harness
        .tmux()
        .start(&SessionStartSpec {
            board_name: "orphans".to_owned(),
            thread_number: thread_number(thread),
            attempt_id,
            actor: "claude-1".to_owned(),
            working_dir: harness.root(),
            proof_path: harness.root().join("unused-proof.json"),
            socket_path: None,
            command: vec!["sleep".to_owned(), "30".to_owned()],
        })
        .expect("start tmux")
        .expect("session handle");
    assert_eq!(harness.tmux().observe(&session), SessionState::Alive);
    (claimed.proof, session)
}

#[test]
fn runner_stop_without_a_session_handle_stops_the_deterministic_session() {
    if !tmux_available() {
        return;
    }
    let mut harness = Harness::new();
    fs::create_dir_all(harness.db.parent().expect("db dir")).expect("data dir");
    let mut store = BoardStore::open(
        &harness.db,
        std::sync::Arc::new(SystemClock::new()),
        std::sync::Arc::new(SystemIdSource),
    )
    .expect("open store");
    let human = WriteContext::new("human").expect("ctx");
    store
        .init_board(
            &human,
            &InitBoard {
                name: "orphans".to_owned(),
                repo_root: None,
                git_common_dir: None,
                default_channel: None,
            },
        )
        .expect("board");
    for title in ["released offline", "released live"] {
        store
            .create_thread(
                &human,
                &CreateThread {
                    board: "orphans".to_owned(),
                    channel: "general".to_owned(),
                    title: title.to_owned(),
                    labels: Vec::new(),
                },
            )
            .expect("thread");
    }
    let (offline_proof, offline) = orphaned_runner(&harness, &mut store, 1);
    let (live_proof, live) = orphaned_runner(&harness, &mut store, 2);
    // The first lease ends while the daemon is down, before any session was attached.
    store
        .release_lease(
            &WriteContext::new("claude-1").expect("ctx"),
            &ReleaseLease {
                board: "orphans".to_owned(),
                thread: thread_number(1),
                proof: offline_proof,
                done: false,
                keep_session: false,
            },
        )
        .expect("release offline");
    drop(store);

    // Startup recovery runs the stop by the deterministic session name.
    harness.spawn_daemon();
    assert_session_stopped(&harness.tmux(), &offline);
    // The second lease is still live, so its session keeps running.
    assert_eq!(harness.tmux().observe(&live), SessionState::Alive);

    // Releasing it through the daemon stops the session it never recorded a handle for.
    let client = harness.client();
    client
        .release_lease("orphans", thread_number(2), live_proof, false, false)
        .expect("release live");
    assert_session_stopped(&harness.tmux(), &live);
    harness.stop_daemon();
}
