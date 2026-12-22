//! Real-process end-to-end tests for Release 0.1. The harness in `support` gives every test
//! its own daemon, socket, database, worktree root, and tmux server, and cleans them up.

#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "test fixtures should fail loudly with context"
)]

mod support;

use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;
use slateyard_api::Response;
use slateyard_client::{
    ClientError, InitBoardParams, SlateyardClient, WaitParams, discover_lease_proof,
};
use slateyard_core::{
    Admission, BoardStore, ClaimThread, CreateThread, InitBoard, ReleaseLease, SYSTEM_ACTOR,
    SystemClock, WriteContext,
};
use slateyard_model::{
    AttemptDisposition, AttemptId, EffectKind, ErrorCode, LeaseProof, RequestId, RunnerKind,
    SessionHandle, SessionState, SystemIdSource, ThreadState,
};
use slateyard_workbench::{
    SessionBackend as _, SessionStartSpec, WorktreeManager, tmux_session_name,
};
use support::{
    DAEMON, EXIT_TIMEOUT, Harness, POLL, READY_TIMEOUT, SCRUBBED_ENV, api_code,
    assert_session_stopped, claim, cli_binary, deadline, git, init_git_board, isolate, path_str,
    post, thread_number, tmux_available, wait_for_exit,
};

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

    let Response::Thread { thread, .. } = harness.cli(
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
fn keyed_thread_new_returns_the_open_thread_until_it_is_done() {
    let Some(cli) = cli_binary() else {
        return;
    };
    let mut harness = Harness::new();
    let repo = harness.init_repo();
    harness.spawn_daemon();
    let Response::Board { board, .. } = harness.cli(&cli, &repo, &["init"]) else {
        panic!("init did not return a board");
    };
    let board = board.name;

    let new = [
        "thread",
        "new",
        "Weekly maintenance",
        "--key",
        "maintenance/2026-w49",
    ];
    let keyed = |harness: &Harness| match harness.cli(&cli, &repo, &new) {
        Response::Thread {
            thread,
            created: Some(created),
        } => (thread, created),
        other => panic!("thread new returned {other:?}"),
    };
    let (first, created) = keyed(&harness);
    assert!(created);
    assert_eq!(first.external_key.as_deref(), Some("maintenance/2026-w49"));
    let (again, created) = keyed(&harness);
    assert!(
        !created,
        "an open thread with the key is returned, not duplicated"
    );
    assert_eq!(again.number, first.number);
    let Response::Threads { threads, .. } = harness.cli(
        &cli,
        &repo,
        &["thread", "list", "--key", "maintenance/2026-w49"],
    ) else {
        panic!("thread list did not return threads");
    };
    assert_eq!(threads.len(), 1);

    let client = harness.client();
    let claimed = client
        .claim_thread(claim(
            &board,
            first.number.get(),
            "codex-1",
            RunnerKind::None,
            false,
        ))
        .expect("claim");
    client
        .release_lease(&board, first.number, claimed.proof, true, false)
        .expect("release");

    let (next, created) = keyed(&harness);
    assert!(created, "a done thread frees its key for the next cycle");
    assert_ne!(next.number, first.number);
    let Response::Threads { threads, .. } = harness.cli(
        &cli,
        &repo,
        &["thread", "list", "--key", "maintenance/2026-w49"],
    ) else {
        panic!("thread list did not return threads");
    };
    let states: Vec<_> = threads.iter().map(|t| t.state).collect();
    assert_eq!(states, [ThreadState::Done, ThreadState::Open]);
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
    // The waiter can observe the committed card before the posting client gets its reply.
    let post_started_at = started.elapsed();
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
        woke_at >= post_started_at,
        "the waiter returned before the post started"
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
    let partial = harness.root().join("seen-proof.json.partial");
    let mut params = claim("plain", 1, "codex-1", RunnerKind::Tmux, true);
    // Copy, then rename, so the poll below never sees a created but still empty file.
    params.command = vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        format!(
            "cp \"$SLATEYARD_PROOF_PATH\" '{}' && mv '{}' '{}' && echo preview-marker && sleep 30",
            path_str(&partial),
            path_str(&partial),
            path_str(&copy)
        ),
    ];
    let claimed = client.claim_thread(params).expect("claim");
    assert!(claimed.worktree.is_none(), "a plain board has no worktree");
    let session = claimed.session.clone().expect("tmux session");

    let proof_deadline = deadline(READY_TIMEOUT);
    while !copy.is_file() {
        assert!(
            Instant::now() < proof_deadline,
            "the session never read its proof"
        );
        thread::sleep(POLL);
    }
    let seen: LeaseProof =
        serde_json::from_str(&fs::read_to_string(&copy).expect("copied proof")).expect("proof");
    assert_eq!(seen, claimed.proof);

    // Status carries a read-only tail of the runner's terminal.
    let preview_deadline = deadline(READY_TIMEOUT);
    loop {
        let status = client.status(Some("plain")).expect("status");
        let preview = status
            .active
            .first()
            .and_then(|active| active.session_preview.clone())
            .unwrap_or_default();
        if preview.contains("preview-marker") {
            break;
        }
        assert!(
            Instant::now() < preview_deadline,
            "the session preview never showed the output: {preview:?}"
        );
        thread::sleep(POLL);
    }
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
        link: None,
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
            runner_options: slateyard_model::RunnerOptions::default(),
            thread_title: None,
        })
        .expect("start tmux")
        .expect("session handle");
    assert_eq!(harness.tmux().observe(&session), SessionState::Alive);
    (claimed.proof, session)
}

#[test]
fn doctor_treats_a_missing_tmux_as_optional() {
    let mut harness = Harness::new();
    // Git is the only program on this daemon's PATH.
    let bin = harness.root().join("bin");
    fs::create_dir(&bin).expect("bin dir");
    let git = std::env::var_os("PATH")
        .and_then(|path| {
            std::env::split_paths(&path)
                .map(|dir| dir.join("git"))
                .find(|git| git.is_file())
        })
        .expect("git on PATH");
    std::os::unix::fs::symlink(git, bin.join("git")).expect("link git");
    harness.path = Some(bin.clone());
    harness.spawn_daemon();
    let tmux_check = || {
        let checks = harness.client().doctor().expect("doctor");
        assert!(
            checks.iter().any(|check| check.name == "git" && check.ok),
            "{checks:?}"
        );
        checks
            .into_iter()
            .find(|check| check.name == "tmux")
            .expect("tmux check")
    };

    let missing = tmux_check();
    assert!(
        missing.ok,
        "a missing tmux must not fail doctor: {missing:?}"
    );
    assert!(missing.detail.contains("optional"), "{missing:?}");

    // An installed tmux that does not work is still a failure.
    let broken = bin.join("tmux");
    fs::write(&broken, "#!/bin/sh\necho 'no libevent' >&2\nexit 1\n").expect("broken tmux");
    fs::set_permissions(&broken, fs::Permissions::from_mode(0o755)).expect("chmod broken tmux");
    let failed = tmux_check();
    assert!(!failed.ok, "a broken tmux must fail doctor: {failed:?}");
    assert!(failed.detail.contains("no libevent"), "{failed:?}");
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
                    external_key: None,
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

#[test]
fn cancel_and_reopen_through_the_client() {
    let mut harness = Harness::new();
    harness.spawn_daemon();
    let client = harness.client().with_actor(Some("human".to_owned()));
    client
        .init_board(InitBoardParams {
            name: "tidy".to_owned(),
            repo_root: None,
            git_common_dir: None,
            default_channel: None,
        })
        .expect("board");
    let first = thread_number(1);
    client
        .create_thread("tidy", "general", "Stale idea", Vec::new())
        .expect("thread");
    let since = client.ping().expect("ping").cursor;
    let wait = |kind: &str| {
        client
            .wait_event(WaitParams {
                board: Some("tidy".to_owned()),
                channel: None,
                kinds: vec![kind.to_owned()],
                since: Some(since),
                timeout_ms: 10_000,
            })
            .expect("event")
    };

    // A live lease blocks the cancel; releasing it does not.
    let claimed = client
        .claim_thread(claim("tidy", 1, "claude-1", RunnerKind::None, false))
        .expect("claim");
    let held = client
        .cancel_thread("tidy", first, None)
        .expect_err("a held thread cannot be cancelled");
    assert_eq!(api_code(&held), ErrorCode::LeaseHeld);
    harness
        .client()
        .release_lease("tidy", first, claimed.proof, false, false)
        .expect("release");

    let keyed = client
        .clone()
        .with_request_id(Some(RequestId::new("cancel-1").expect("request id")));
    let cancelled = keyed
        .cancel_thread("tidy", first, Some("superseded"))
        .expect("cancel");
    assert_eq!(cancelled.state, ThreadState::Cancelled);
    let event = wait("thread.cancelled");
    assert_eq!(event.actor, "human");
    assert_eq!(event.payload, json!({ "reason": "superseded" }));
    let refused = client
        .claim_thread(claim("tidy", 1, "claude-1", RunnerKind::None, false))
        .expect_err("a cancelled thread cannot be claimed");
    assert_eq!(api_code(&refused), ErrorCode::InvalidInput);

    let reopened = client.reopen_thread("tidy", first).expect("reopen");
    assert_eq!(reopened.state, ThreadState::Open);
    assert_eq!(
        wait("thread.reopened").payload,
        json!({ "previous_state": "cancelled" })
    );
    // A late retry of the cancel replays its answer without closing the thread again.
    let replay = keyed
        .cancel_thread("tidy", first, Some("superseded"))
        .expect("retry");
    assert_eq!(replay, cancelled);
    client
        .claim_thread(claim("tidy", 1, "claude-1", RunnerKind::None, false))
        .expect("a reopened thread can be claimed");
    harness.stop_daemon();
}

#[test]
fn cancelling_before_the_sweep_stops_the_expired_runner() {
    if !tmux_available() {
        return;
    }
    let mut harness = Harness::new();
    // Keep the sweep out of the way, so the cancel itself has to expire the lease.
    harness.sweep_interval_ms = 600_000;
    harness.spawn_daemon();
    let client = harness.client();
    client
        .init_board(InitBoardParams {
            name: "tidy".to_owned(),
            repo_root: None,
            git_common_dir: None,
            default_channel: None,
        })
        .expect("board");
    client
        .create_thread("tidy", "general", "Abandoned", Vec::new())
        .expect("thread");
    let claimed = client
        .claim_thread(claim("tidy", 1, "claude-1", RunnerKind::Tmux, false))
        .expect("claim");
    let session = claimed.session.expect("tmux session");
    assert_eq!(harness.tmux().observe(&session), SessionState::Alive);
    let expired = rusqlite::Connection::open(&harness.db)
        .expect("open database")
        .execute("UPDATE lease_attempts SET deadline_ns = 0", [])
        .expect("expire the lease");
    assert_eq!(expired, 1);

    let cancelled = client
        .cancel_thread("tidy", thread_number(1), None)
        .expect("cancel");
    assert_eq!(cancelled.state, ThreadState::Cancelled);
    assert_session_stopped(&harness.tmux(), &session);
    let detail = client.get_thread("tidy", thread_number(1)).expect("thread");
    assert_eq!(detail.attempts[0].disposition, AttemptDisposition::Expired);
    harness.stop_daemon();
}
