//! T3 Code runner end to end: the real daemon and CLI, with `t3` replaced by a fake that
//! records every call and answers like `t3 v0.1.14`.

#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "test fixtures should fail loudly with context"
)]

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use slateyard_api::Response;
use slateyard_model::{ErrorCode, RunnerKind, SessionState, ThreadState};
use slateyard_workbench::T3_STOP_NOTICE;
use support::{Harness, POLL, cli_binary, deadline, path_str};

const FAKE_T3: &str = r#"#!/bin/sh
state='@STATE@'
last=''
for arg in "$@"; do last=$arg; done
printf '%s\n' "$*" >> "$state/calls"
if [ "$1" = "--version" ]; then
    echo "t3 v0.1.14-fake"
    exit 0
fi
case "$1 $2" in
"project add")
    printf '%s\n' "$@" > "$state/project-args"
    echo "ProjectAlreadyExistsError: An active project already exists for '$last'." >&2
    exit 1
    ;;
"thread start")
    printf '%s\n' "$@" > "$state/start-args"
    cat > "$state/start-prompt"
    echo '{"thread":{"threadId":"t3-thread-1","link":"https://app.t3.codes/threads/env/t3-thread-1"}}'
    ;;
"thread show")
    printf '{"thread":{"threadId":"%s","link":"https://app.t3.codes/threads/env/%s","status":"running"},"messages":[{"role":"user","runId":"r1","text":"Fix bug"},{"role":"assistant","runId":"r1","text":"Patched the parser; all tests pass."}],"error":null}\n' "$last" "$last"
    ;;
"thread send")
    printf '%s\n' "$@" >> "$state/send-args"
    cat >> "$state/sent"
    printf '\n--\n' >> "$state/sent"
    echo '{"queued":true}'
    ;;
*)
    echo "unexpected call: $*" >&2
    exit 64
    ;;
esac
"#;

/// Write the fake `t3` and run it once, so a concurrent fork that briefly held its write
/// handle (ETXTBSY) cannot fail the daemon's first call.
fn install_fake_t3(root: &Path) -> (PathBuf, PathBuf) {
    let state = root.join("t3-state");
    fs::create_dir_all(&state).expect("t3 state dir");
    let program = root.join("fake-t3");
    fs::write(
        &program,
        FAKE_T3.replace("@STATE@", state.to_str().expect("UTF-8 path")),
    )
    .expect("write fake t3");
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).expect("chmod fake t3");
    for _ in 0..50 {
        match Command::new(&program)
            .arg("--version")
            .stdout(Stdio::null())
            .status()
        {
            Ok(status) if status.success() => {
                fs::remove_file(state.join("calls")).expect("reset calls");
                return (program, state);
            }
            Err(error) if error.raw_os_error() == Some(26) => thread::sleep(POLL),
            other => panic!("fake t3 does not run: {other:?}"),
        }
    }
    panic!("fake t3 stayed busy");
}

fn read(state: &Path, name: &str) -> String {
    fs::read_to_string(state.join(name)).unwrap_or_default()
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the whole T3 Code lifecycle reads best as one story"
)]
fn claim_status_send_and_release_drive_a_t3_code_thread() {
    let Some(cli) = cli_binary() else {
        return;
    };
    let mut harness = Harness::new();
    let (fake_t3, state) = install_fake_t3(&harness.root());
    harness.extra_flags = vec![
        "--t3-bin".to_owned(),
        path_str(&fake_t3),
        "--t3-base-dir".to_owned(),
        path_str(&harness.root().join("t3-home")),
    ];
    let repo = harness.init_repo();
    harness.spawn_daemon();

    let Response::Board { .. } = harness.cli(&cli, &repo, &["init"]) else {
        panic!("init did not return a board");
    };
    let Response::Thread { .. } = harness.cli(&cli, &repo, &["thread", "new", "Fix the parser"])
    else {
        panic!("thread new did not return a thread");
    };

    // Claim: a worktree is provisioned and a T3 Code thread is started inside it.
    let Response::Claimed {
        worktree, session, ..
    } = harness.cli(
        &cli,
        &repo,
        &[
            "--agent",
            "claude-1",
            "claim",
            "1",
            "--runner",
            "t3",
            "--t3-provider",
            "claudeAgent",
            "--t3-model",
            "claude-opus-5-5",
            "--",
            "Fix bug",
        ],
    )
    else {
        panic!("claim did not return a claim");
    };
    let worktree = worktree.expect("worktree provisioned");
    let worktree_path = PathBuf::from(&worktree.path);
    assert!(worktree_path.is_dir());
    let session = session.expect("T3 Code thread started");
    assert_eq!(session.kind, RunnerKind::T3);
    assert_eq!(session.session_id, "t3-thread-1");
    assert_eq!(
        session.link.as_deref(),
        Some("https://app.t3.codes/threads/env/t3-thread-1")
    );

    let base_dir = path_str(&harness.root().join("t3-home"));
    let project_args = read(&state, "project-args");
    assert_eq!(
        project_args.lines().collect::<Vec<_>>(),
        [
            "project",
            "add",
            "--base-dir",
            base_dir.as_str(),
            "--title",
            "slateyard:repo#1",
            worktree.path.as_str(),
        ]
    );
    let start_args = read(&state, "start-args");
    assert_eq!(
        start_args.lines().collect::<Vec<_>>(),
        [
            "thread",
            "start",
            "--base-dir",
            base_dir.as_str(),
            "--title",
            "repo#1: Fix the parser",
            "--provider",
            "claudeAgent",
            "--model",
            "claude-opus-5-5",
            "--json",
            worktree.path.as_str(),
            "-",
        ]
    );
    let prompt = read(&state, "start-prompt");
    assert!(prompt.starts_with("Fix bug\n"), "{prompt}");
    for expected in [
        "- Board: repo",
        "- Thread: #1 Fix the parser",
        &format!("- Worktree: {}", worktree.path),
        &format!("- SLATEYARD_SOCKET: {}", path_str(&harness.socket)),
        "SLATEYARD_PROOF_PATH",
        "slateyard release 1 --done",
    ] {
        assert!(
            prompt.contains(expected),
            "missing {expected:?} in:\n{prompt}"
        );
    }

    // Status: the thread is alive and its latest assistant message is previewed.
    let Response::Status { active, .. } = harness.cli(&cli, &repo, &["status"]) else {
        panic!("status did not return a snapshot");
    };
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].session_state, Some(SessionState::Alive));
    let preview = active[0].session_preview.as_deref().unwrap_or_default();
    assert!(
        preview.contains("[assistant] Patched the parser; all tests pass."),
        "{preview}"
    );
    let lease = active[0].thread.active_lease.clone().expect("active lease");
    assert_eq!(lease.session.as_ref(), Some(&session));

    // Attach shows the thread through `t3 thread show`.
    let attach = harness.cli_output(&cli, &repo, &["attach", "1"]);
    assert!(attach.status.success(), "{attach:?}");
    let spec: serde_json::Value = serde_json::from_slice(&attach.stdout).expect("attach JSON");
    assert_eq!(spec["program"], path_str(&fake_t3));
    assert_eq!(
        spec["args"],
        serde_json::json!([
            "thread",
            "show",
            "--base-dir",
            base_dir,
            "--messages",
            "20",
            "t3-thread-1"
        ])
    );

    // Send: a human steers the agent through Slateyard.
    let Response::SessionMessageSent { thread, session_id } = harness.cli(
        &cli,
        &repo,
        &[
            "send",
            "1",
            "Please",
            "also",
            "add",
            "a",
            "regression",
            "test",
        ],
    ) else {
        panic!("send did not return a confirmation");
    };
    assert_eq!(thread.get(), 1);
    assert_eq!(session_id, "t3-thread-1");
    assert_eq!(
        read(&state, "sent"),
        "Please also add a regression test\n--\n"
    );

    // Release: the agent completed its own work, so the finished T3 Code thread is not
    // woken with a lease-closed notice.
    let sends_before = read(&state, "calls").matches("thread send").count();
    let Response::Released {
        state: thread_state,
        ..
    } = harness.cli(
        &cli,
        &worktree_path,
        &["--agent", "claude-1", "release", "1", "--done"],
    )
    else {
        panic!("release did not return a release");
    };
    assert_eq!(thread_state, ThreadState::Done);
    assert_eq!(
        read(&state, "sent"),
        "Please also add a regression test\n--\n"
    );
    assert_eq!(
        read(&state, "calls").matches("thread send").count(),
        sends_before,
        "release --done must not call `t3 thread send`"
    );
    assert!(worktree_path.is_dir(), "release must preserve the worktree");

    // With the lease gone there is no session left to steer.
    let refused = harness.cli_output(&cli, &repo, &["send", "1", "hello"]);
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    let error: serde_json::Value = serde_json::from_slice(&refused.stderr).expect("error JSON");
    assert_eq!(error["code"], "not_found");

    // Every `t3` call the daemon made was one of the expected commands.
    let calls = read(&state, "calls");
    assert!(
        calls.lines().all(
            |call| ["project add", "thread start", "thread show", "thread send"]
                .iter()
                .any(|prefix| call.starts_with(prefix))
        ),
        "{calls}"
    );
}

/// Number of lease-closed notices the fake `t3` received.
fn notices(state: &Path) -> usize {
    read(state, "sent").matches(T3_STOP_NOTICE).count()
}

/// Claim `thread` with the T3 Code runner and return its worktree.
fn claim_t3(harness: &Harness, cli: &Path, repo: &Path, agent: &str, thread: &str) -> PathBuf {
    let Response::Claimed { worktree, .. } = harness.cli(
        cli,
        repo,
        &[
            "--agent", agent, "claim", thread, "--runner", "t3", "--", "Work",
        ],
    ) else {
        panic!("claim did not return a claim");
    };
    PathBuf::from(worktree.expect("worktree provisioned").path)
}

#[test]
fn only_expiry_sends_the_t3_stop_notice_never_a_voluntary_release() {
    let Some(cli) = cli_binary() else {
        return;
    };
    let mut harness = Harness::new();
    let (fake_t3, state) = install_fake_t3(&harness.root());
    harness.extra_flags = vec![
        "--t3-bin".to_owned(),
        path_str(&fake_t3),
        "--t3-base-dir".to_owned(),
        path_str(&harness.root().join("t3-home")),
    ];
    let repo = harness.init_repo();
    harness.spawn_daemon();
    let Response::Board { .. } = harness.cli(&cli, &repo, &["init"]) else {
        panic!("init did not return a board");
    };
    for title in ["Done cleanly", "Handed back", "Abandoned"] {
        let Response::Thread { .. } = harness.cli(&cli, &repo, &["thread", "new", title]) else {
            panic!("thread new did not return a thread");
        };
    }

    // `release --done`: the agent finished; no `t3 thread send` at all.
    let done = claim_t3(&harness, &cli, &repo, "claude-1", "1");
    let Response::Released { .. } = harness.cli(
        &cli,
        &done,
        &["--agent", "claude-1", "release", "1", "--done"],
    ) else {
        panic!("release did not return a release");
    };
    assert_eq!(notices(&state), 0);
    assert!(!read(&state, "calls").contains("thread send"));

    // A release without `--done` is voluntary too: the holder let go, so no notice.
    let handed_back = claim_t3(&harness, &cli, &repo, "claude-2", "2");
    let Response::Released { .. } =
        harness.cli(&cli, &handed_back, &["--agent", "claude-2", "release", "2"])
    else {
        panic!("release did not return a release");
    };
    assert_eq!(notices(&state), 0);
    assert!(!read(&state, "calls").contains("thread send"));

    // Expiry: the lease deadline passes (simulated by moving it into the past while the
    // daemon is down), and the sweep tells the agent its lease is gone.
    claim_t3(&harness, &cli, &repo, "claude-3", "3");
    harness.stop_daemon();
    let db = rusqlite::Connection::open(&harness.db).expect("open board database");
    let changed = db
        .execute(
            "UPDATE lease_attempts SET deadline_ns = 0 WHERE disposition = 'active'",
            [],
        )
        .expect("age the lease");
    assert_eq!(changed, 1);
    drop(db);
    harness.spawn_daemon();
    let until = deadline(std::time::Duration::from_secs(20));
    while notices(&state) < 1 {
        assert!(
            std::time::Instant::now() < until,
            "expiry sent no stop notice:\n{}",
            harness.log()
        );
        thread::sleep(POLL);
    }
    assert_eq!(notices(&state), 1);
}

#[test]
fn doctor_reports_t3_and_only_t3_sessions_can_be_steered() {
    let Some(cli) = cli_binary() else {
        return;
    };
    let mut harness = Harness::new();
    let (fake_t3, _state) = install_fake_t3(&harness.root());
    harness.extra_flags = vec!["--t3-bin".to_owned(), path_str(&fake_t3)];
    harness.spawn_daemon();

    let checks = harness.client().doctor().expect("doctor");
    let t3 = checks
        .iter()
        .find(|check| check.name == "t3")
        .expect("t3 check");
    assert!(t3.ok, "{t3:?}");
    assert!(t3.detail.starts_with("t3 v0.1.14-fake"), "{t3:?}");

    // A board thread without a runner session cannot receive messages.
    let repo = harness.init_repo();
    let Response::Board { .. } = harness.cli(&cli, &repo, &["init"]) else {
        panic!("init did not return a board");
    };
    let Response::Thread { .. } = harness.cli(&cli, &repo, &["thread", "new", "Docs"]) else {
        panic!("thread new did not return a thread");
    };
    let Response::Claimed { .. } = harness.cli(
        &cli,
        &repo,
        &["--agent", "codex-1", "claim", "1", "--no-worktree"],
    ) else {
        panic!("claim did not return a claim");
    };
    let refused = harness
        .client()
        .send_session_message("repo", support::thread_number(1), "hello")
        .expect_err("no session to steer");
    assert_eq!(support::api_code(&refused), ErrorCode::NotFound);

    // A tmux session cannot be steered with messages.
    if !support::tmux_available() {
        return;
    }
    let Response::Thread { .. } = harness.cli(&cli, &repo, &["thread", "new", "Tests"]) else {
        panic!("thread new did not return a thread");
    };
    let Response::Claimed { session, .. } = harness.cli(
        &cli,
        &repo,
        &[
            "--agent", "codex-1", "claim", "2", "--runner", "tmux", "--", "sleep", "30",
        ],
    ) else {
        panic!("claim did not return a claim");
    };
    assert_eq!(session.expect("tmux session").kind, RunnerKind::Tmux);
    let refused = harness
        .client()
        .send_session_message("repo", support::thread_number(2), "hello")
        .expect_err("tmux cannot be steered");
    assert_eq!(support::api_code(&refused), ErrorCode::InvalidInput);
}

#[test]
fn doctor_treats_a_missing_t3_as_optional() {
    let mut harness = Harness::new();
    harness.extra_flags = vec![
        "--t3-bin".to_owned(),
        path_str(&harness.root().join("no-such-t3")),
    ];
    harness.spawn_daemon();
    let checks = harness.client().doctor().expect("doctor");
    let t3 = checks
        .iter()
        .find(|check| check.name == "t3")
        .expect("t3 check");
    assert!(t3.ok, "a missing t3 must not fail doctor: {t3:?}");
    assert!(t3.detail.contains("optional"), "{t3:?}");
}
