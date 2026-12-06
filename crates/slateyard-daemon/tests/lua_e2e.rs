//! Real-process end-to-end tests for Release 0.2 Lua scripts and hooks.
//!
//! Each test drives the real daemon, the real confined `slateyard-lua-worker`, and the real
//! `slateyard` CLI. The harness in `support` isolates and cleans up every process.

#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test fixtures should fail loudly with context"
)]

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use slateyard_api::Response;
use slateyard_client::{InitBoardParams, RunScriptParams, SlateyardClient};
use slateyard_model::{
    APPROVAL_APPROVED, APPROVAL_PENDING, Card, HookRun, RequestId, RunnerKind, ScriptKind,
    ThreadNumber,
};

use support::{
    Harness, POLL, claim, cli_binary, deadline, init_git_board, lua_worker_path, path_str, post,
    thread_number,
};

const LIB_CARDS: &str = r#"local M = {}

function M.latest(host, thread_id, card_type)
	local cards = host.cards(thread_id, { type = card_type, order = "newest", limit = 1 })
	return cards[1]
end

return M
"#;

const REVIEW_HANDOFF: &str = r#"local cards = require("lib.cards")
local slateyard = require("slateyard")

return function(args)
	local latest = cards.latest(slateyard, args.thread, "result")
	if latest == nil then
		return { ok = false, reason = "no_result" }
	end
	if latest.data.tests_failed ~= nil and latest.data.tests_failed > 0 then
		return { ok = false, reason = "tests_failed" }
	end
	slateyard.post(args.thread, "handoff", { summary = args.summary })
	slateyard.label(args.thread, "needs-review")
	slateyard.release(args.thread)
	return { ok = true, thread = args.thread }
end
"#;

/// Valid on its own, but its second mutation names a thread that does not exist.
const HALF_BROKEN: &str = r#"local slateyard = require("slateyard")

return function(args)
	slateyard.post(args.thread, "note", { text = "first of two" })
	slateyard.label(999, "never")
	return { ok = true }
end
"#;

/// Not `StyLua`-formatted: the whole function sits on one line.
const UNFORMATTED: &str = "return function(args) return args end\n";

/// Formatted, but reads a global that does not exist.
const UNDEFINED_GLOBAL: &str = r"return function(args)
	return missing_helper(args)
end
";

/// Posts a note on the thread whose event triggered it.
const NOTIFY: &str = r#"local slateyard = require("slateyard")

return function(event)
	slateyard.post(event.thread_number, "note", { text = "hook saw event " .. tostring(event.seq) })
	return { seen = event.seq }
end
"#;

/// Always fails.
const EXPLODE: &str = r#"return function(event)
	error("cannot handle " .. event.kind)
end
"#;

const HOOK_TIMEOUT: Duration = Duration::from_secs(30);

/// The CLI and worker binaries, or `None` (and a skip message) when either is missing.
fn binaries() -> Option<PathBuf> {
    let cli = cli_binary()?;
    let worker = lua_worker_path();
    if worker.is_file() {
        Some(cli)
    } else {
        eprintln!(
            "skipping: {} is missing; run `cargo build -p slateyard-lua` or the workspace tests",
            worker.display()
        );
        None
    }
}

fn write_script(dir: &Path, file: &str, source: &str) -> String {
    let path = dir.join(file);
    fs::write(&path, source).expect("write script");
    path_str(&path)
}

/// Run the CLI expecting failure; return the exit code and the stderr JSON error.
fn cli_failure(harness: &Harness, cli: &Path, cwd: &Path, args: &[&str]) -> (i32, Value) {
    let output = harness.cli_output(cli, cwd, args);
    assert!(
        !output.status.success(),
        "slateyard {args:?} unexpectedly succeeded: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let error = serde_json::from_slice(&output.stderr).unwrap_or_else(|error| {
        panic!(
            "slateyard {args:?} printed a non-JSON error ({error}): {}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (output.status.code().expect("exit code"), error)
}

fn cards_of(client: &SlateyardClient, board: &str, thread: ThreadNumber) -> Vec<Card> {
    client.get_thread(board, thread).expect("get thread").cards
}

fn script_result(response: Response) -> (Value, Vec<Card>) {
    match response {
        Response::ScriptRan {
            plan, cards_posted, ..
        } => (plan.result, cards_posted),
        other => panic!("expected script_ran, got {other:?}"),
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the publish, lint, run, and rollback story reads best in order"
)]
fn scripts_publish_lint_and_commit_plans_atomically() {
    let Some(cli) = binaries() else {
        return;
    };
    let mut harness = Harness::new();
    harness.spawn_daemon();
    let client = harness.client();
    let root = harness.root();
    let repo = harness.init_repo();
    init_git_board(&client, "lua", &repo);
    let scripts = root.join("scripts");
    fs::create_dir_all(&scripts).expect("scripts dir");

    // (1) Publish a library and a runnable that requires it.
    let lib = write_script(&scripts, "cards.lua", LIB_CARDS);
    let published = harness.cli(
        &cli,
        &root,
        &[
            "--board",
            "lua",
            "script",
            "publish",
            "lib.cards",
            &lib,
            "--library",
        ],
    );
    let Response::ScriptPublished { revision, .. } = published else {
        panic!("expected script_published, got {published:?}");
    };
    assert_eq!(
        (revision.name.as_str(), revision.revision, revision.kind),
        ("lib.cards", 1, ScriptKind::Library)
    );
    let handoff = write_script(&scripts, "handoff.lua", REVIEW_HANDOFF);
    let published = harness.cli(
        &cli,
        &root,
        &[
            "--board",
            "lua",
            "script",
            "publish",
            "review.handoff",
            &handoff,
        ],
    );
    let Response::ScriptPublished { revision, .. } = published else {
        panic!("expected script_published, got {published:?}");
    };
    assert_eq!(revision.kind, ScriptKind::Runnable);
    let locked: Vec<_> = revision
        .dependencies
        .iter()
        .map(|dependency| (dependency.name.as_str(), dependency.revision))
        .collect();
    assert_eq!(locked, vec![("lib.cards", 1)]);
    let listed = harness.cli(&cli, &root, &["--board", "lua", "script", "list"]);
    let Response::Scripts { scripts: listed } = listed else {
        panic!("expected scripts, got {listed:?}");
    };
    // The seven starter `std.*` scripts are seeded next to the two published here.
    let mut names: Vec<_> = listed.iter().map(|package| package.name.as_str()).collect();
    names.retain(|name| !name.starts_with("std."));
    assert_eq!(names, vec!["lib.cards", "review.handoff"]);
    assert_eq!(listed.len(), 9);

    // (2) Unformatted and lint-failing sources are refused with positioned diagnostics.
    for (file, source, rule) in [
        ("unformatted.lua", UNFORMATTED, "stylua"),
        ("undefined.lua", UNDEFINED_GLOBAL, "undefined_variable"),
    ] {
        let path = write_script(&scripts, file, source);
        let (code, error) = cli_failure(
            &harness,
            &cli,
            &root,
            &["--board", "lua", "script", "publish", "bad.one", &path],
        );
        assert_eq!(code, 2, "{file}: {error}");
        assert_eq!(error["code"], "lint_failed", "{file}: {error}");
        let diagnostics = error["details"]["diagnostics"]
            .as_array()
            .unwrap_or_else(|| panic!("{file}: no diagnostics in {error}"));
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic["rule"] == rule
                    && diagnostic["line"].as_u64().is_some_and(|line| line >= 1)
                    && diagnostic["col"].as_u64().is_some_and(|col| col >= 1)
            }),
            "{file}: expected a positioned {rule} diagnostic in {error}"
        );
    }
    let failed = harness.cli_output(
        &cli,
        &root,
        &["--board", "lua", "script", "show", "bad.one"],
    );
    assert!(!failed.status.success(), "a refused script must not exist");

    // (3) A failing result makes the script decline: no handoff, the lease stays.
    let one = thread_number(1);
    client
        .create_thread("lua", "general", "Fix the redirect loop", Vec::new())
        .expect("create thread");
    let claimed = client
        .claim_thread(claim("lua", 1, "alice", RunnerKind::None, true))
        .expect("claim");
    let worktree = PathBuf::from(&claimed.worktree.expect("worktree").path);
    harness.cli(
        &cli,
        &worktree,
        &[
            "--agent",
            "alice",
            "post",
            "1",
            "result",
            "--data",
            r#"{"commit":"abc1234","tests_passed":3,"tests_failed":1}"#,
        ],
    );
    let run_args = [
        "--agent",
        "alice",
        "run",
        "review.handoff",
        "--arg",
        "thread=1",
        "--arg",
        "summary=done",
    ];
    let (result, posted) = script_result(harness.cli(&cli, &worktree, &run_args));
    assert_eq!(result, json!({ "ok": false, "reason": "tests_failed" }));
    assert!(posted.is_empty());
    let detail = client.get_thread("lua", one).expect("thread");
    assert!(
        detail.thread.active_lease.is_some(),
        "the lease must stay held"
    );
    assert!(
        detail.cards.iter().all(|card| card.card_type != "handoff"),
        "no handoff may be posted"
    );

    // (4) A green result: handoff, label, and release commit together, using the
    // worktree's proof that the CLI picked up on its own.
    harness.cli(
        &cli,
        &worktree,
        &[
            "--agent",
            "alice",
            "post",
            "1",
            "result",
            "--data",
            r#"{"commit":"def5678","tests_passed":4,"tests_failed":0}"#,
        ],
    );
    let (result, posted) = script_result(harness.cli(&cli, &worktree, &run_args));
    assert_eq!(result, json!({ "ok": true, "thread": 1 }));
    assert_eq!(posted.len(), 1);
    assert_eq!(posted[0].card_type, "handoff");
    assert_eq!(posted[0].data, json!({ "summary": "done" }));
    assert_eq!(posted[0].actor, "alice");
    let detail = client.get_thread("lua", one).expect("thread");
    assert!(
        detail.thread.active_lease.is_none(),
        "the lease must be released"
    );
    assert!(
        detail.thread.labels.contains(&"needs-review".to_owned()),
        "labels: {:?}",
        detail.thread.labels
    );
    assert_eq!(
        detail
            .cards
            .iter()
            .filter(|card| card.card_type == "handoff")
            .count(),
        1
    );

    // (6) If the second mutation fails, the first one is rolled back.
    let broken = write_script(&scripts, "broken.lua", HALF_BROKEN);
    harness.cli(
        &cli,
        &root,
        &[
            "--board",
            "lua",
            "script",
            "publish",
            "half.broken",
            &broken,
        ],
    );
    let notes_before = cards_of(&client, "lua", one).len();
    let (code, error) = cli_failure(
        &harness,
        &cli,
        &root,
        &[
            "--board",
            "lua",
            "--agent",
            "bob",
            "run",
            "half.broken",
            "--arg",
            "thread=1",
        ],
    );
    assert_eq!(code, 1, "{error}");
    assert_eq!(error["code"], "not_found", "{error}");
    assert_eq!(
        cards_of(&client, "lua", one).len(),
        notes_before,
        "the first mutation must have been rolled back"
    );

    harness.stop_daemon();
}

/// Poll the hook list until `done` holds for its recent runs.
fn wait_for_runs(
    client: &SlateyardClient,
    board: &str,
    done: impl Fn(&[HookRun]) -> bool,
) -> Vec<HookRun> {
    let deadline = deadline(HOOK_TIMEOUT);
    loop {
        let runs = client
            .list_hooks(Some(board))
            .expect("list hooks")
            .recent_runs;
        if done(&runs) {
            return runs;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "hook runs did not settle: {runs:?}"
        );
        thread::sleep(POLL);
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the hook lifecycle reads best as one story"
)]
fn hooks_run_in_the_worker_and_never_trigger_themselves() {
    let Some(cli) = binaries() else {
        return;
    };
    let mut harness = Harness::new();
    harness.spawn_daemon();
    let client = harness.client();
    let root = harness.root();
    client
        .init_board(InitBoardParams {
            name: "hooks".to_owned(),
            repo_root: None,
            git_common_dir: None,
            default_channel: None,
        })
        .expect("init board");
    let notify = write_script(&root, "notify.lua", NOTIFY);
    harness.cli(
        &cli,
        &root,
        &["--board", "hooks", "script", "publish", "notify", &notify],
    );
    let added = harness.cli(
        &cli,
        &root,
        &[
            "--board",
            "hooks",
            "--agent",
            "carol",
            "hook",
            "add",
            "notify",
            "--on",
            "card.posted",
            "--script",
            "notify",
        ],
    );
    let Response::Hook { hook } = added else {
        panic!("expected hook, got {added:?}");
    };
    assert_eq!(hook.name, "notify");
    assert_eq!(hook.board, None, "a hook is workspace-wide by default");
    assert_eq!(hook.script_revision, 1);
    // An agent can only propose a hook: it waits, disabled, until an operator approves it.
    assert_eq!(
        (
            hook.approval_status.as_str(),
            hook.enabled,
            hook.approved_by.as_str()
        ),
        (APPROVAL_PENDING, false, "carol")
    );
    let status = client.status(Some("hooks")).expect("status");
    assert!(
        status
            .attention
            .iter()
            .any(|item| item.kind == "approval_pending" && item.summary.contains("notify")),
        "{:?}",
        status.attention
    );
    let (code, error) = cli_failure(
        &harness,
        &cli,
        &root,
        &["--agent", "carol", "hook", "enable", "notify"],
    );
    assert_eq!(
        (code, &error["code"]),
        (2, &json!("permission_denied")),
        "{error}"
    );
    // Socket callers cannot borrow the daemon's internal identities to approve.
    for reserved in ["slateyard", "hook:notify", "schedule:nightly"] {
        let (code, error) = cli_failure(
            &harness,
            &cli,
            &root,
            &["--agent", reserved, "hook", "enable", "notify"],
        );
        assert_eq!(
            (code, &error["code"]),
            (2, &json!("invalid_input")),
            "{reserved}: {error}"
        );
    }
    let approved = harness.cli(&cli, &root, &["hook", "enable", "notify"]);
    let Response::Hook { hook } = approved else {
        panic!("expected hook, got {approved:?}");
    };
    assert_eq!(
        (hook.approval_status.as_str(), hook.enabled),
        (APPROVAL_APPROVED, true)
    );
    assert_ne!(hook.approved_by, "carol", "the operator approves the hook");

    // (5) A card triggers the hook once. The hook's own card would trigger it again, but
    // the dispatcher sees the hook in that event's ancestry and skips it.
    let one = thread_number(1);
    client
        .create_thread("hooks", "general", "Watch me", Vec::new())
        .expect("create thread");
    harness.cli(
        &cli,
        &root,
        &[
            "--board", "hooks", "--agent", "dave", "post", "1", "note", "hello",
        ],
    );
    let runs = wait_for_runs(&client, "hooks", |runs| {
        runs.iter().any(|run| run.status == "succeeded")
            && runs.iter().any(|run| run.status == "skipped")
    });
    let succeeded: Vec<_> = runs
        .iter()
        .filter(|run| run.status == "succeeded")
        .collect();
    assert_eq!(succeeded.len(), 1, "{runs:?}");
    assert_eq!(succeeded[0].mutations_applied, 1);
    let skipped: Vec<_> = runs.iter().filter(|run| run.status == "skipped").collect();
    assert_eq!(skipped.len(), 1, "{runs:?}");
    assert!(
        skipped[0]
            .error
            .as_deref()
            .is_some_and(|reason| reason.contains("causal chain")),
        "{runs:?}"
    );
    let cards = cards_of(&client, "hooks", one);
    let by_hook = cards
        .iter()
        .filter(|card| card.actor == "hook:notify")
        .count();
    assert_eq!(by_hook, 1, "exactly one hook card: {cards:?}");
    assert_eq!(cards.len(), 2, "{cards:?}");

    // A failing hook records a failed run and asks a human for attention.
    let explode = write_script(&root, "explode.lua", EXPLODE);
    harness.cli(
        &cli,
        &root,
        &["--board", "hooks", "script", "publish", "explode", &explode],
    );
    harness.cli(
        &cli,
        &root,
        &[
            "--board",
            "hooks",
            "hook",
            "add",
            "boom",
            "--on",
            "thread.opened",
            "--script",
            "explode",
        ],
    );
    client
        .create_thread("hooks", "general", "Trigger the failing hook", Vec::new())
        .expect("create thread");
    let runs = wait_for_runs(&client, "hooks", |runs| {
        runs.iter().any(|run| run.status == "failed")
    });
    let failed = runs
        .iter()
        .find(|run| run.status == "failed")
        .expect("failed run");
    assert!(
        failed
            .error
            .as_deref()
            .is_some_and(|error| error.contains("cannot handle thread.opened")),
        "{failed:?}"
    );
    let status = client.status(Some("hooks")).expect("status");
    assert!(
        status
            .attention
            .iter()
            .any(|item| item.kind == "hook_failed" && item.summary.contains("boom")),
        "{:?}",
        status.attention
    );

    // Hooks run once per event, even across a restart.
    harness.stop_daemon();
    harness.spawn_daemon();
    let client = harness.client();
    let after = client.list_hooks(Some("hooks")).expect("list hooks");
    assert_eq!(
        after.recent_runs.len(),
        runs.len(),
        "{:?}",
        after.recent_runs
    );

    let removed = harness.cli(&cli, &root, &["--board", "hooks", "hook", "remove", "boom"]);
    assert!(matches!(removed, Response::HookRemoved { ref name } if name == "boom"));
    let remaining = client.list_hooks(Some("hooks")).expect("list hooks").hooks;
    assert_eq!(
        remaining
            .iter()
            .map(|hook| hook.name.as_str())
            .collect::<Vec<_>>(),
        vec!["notify"]
    );
    let checks = client.doctor().expect("doctor");
    assert!(
        checks
            .iter()
            .any(|check| check.name == "lua_worker" && check.ok),
        "{checks:?}"
    );

    harness.stop_daemon();
}

#[test]
fn a_missing_worker_fails_runs_and_doctor_but_not_the_daemon() {
    let Some(cli) = binaries() else {
        return;
    };
    let mut harness = Harness::new();
    let root = harness.root();
    harness.lua_worker = root.join("no-such-worker");
    harness.spawn_daemon();
    let client = harness.client();
    client
        .init_board(InitBoardParams {
            name: "nowork".to_owned(),
            repo_root: None,
            git_common_dir: None,
            default_channel: None,
        })
        .expect("init board");
    let checks = client.doctor().expect("doctor");
    let lua = checks
        .iter()
        .find(|check| check.name == "lua_worker")
        .expect("lua_worker check");
    assert!(!lua.ok, "{lua:?}");
    assert!(lua.detail.contains("no-such-worker"), "{lua:?}");

    // Publishing needs no worker; running does, and fails cleanly.
    let notify = write_script(&root, "notify.lua", NOTIFY);
    harness.cli(
        &cli,
        &root,
        &["--board", "nowork", "script", "publish", "notify", &notify],
    );
    let (code, error) = cli_failure(
        &harness,
        &cli,
        &root,
        &[
            "--board",
            "nowork",
            "run",
            "notify",
            "--data",
            r#"{"seq":1}"#,
        ],
    );
    assert_eq!(code, 1, "{error}");
    assert_eq!(error["code"], "internal", "{error}");
    client.ping().expect("the daemon keeps serving");
    harness.stop_daemon();
}

/// Counts the notes it can see, then adds one.
const COUNT_AND_NOTE: &str = r#"local slateyard = require("slateyard")

return function(args)
	local seen = #slateyard.cards(args.thread, { type = "note" })
	slateyard.post(args.thread, "note", { text = "counted" })
	return { seen = seen }
end
"#;

#[test]
fn retried_publishes_and_runs_return_the_first_outcome_without_running_again() {
    if binaries().is_none() {
        return;
    }
    let mut harness = Harness::new();
    harness.spawn_daemon();
    let client = harness.client();
    client
        .init_board(InitBoardParams {
            name: "retry".to_owned(),
            repo_root: None,
            git_common_dir: None,
            default_channel: None,
        })
        .expect("init board");
    client
        .create_thread("retry", "general", "Count notes", Vec::new())
        .expect("thread");

    let publisher = harness
        .client()
        .with_request_id(Some(RequestId::new("publish-1").expect("request id")));
    let first = publisher
        .publish_script(None, "count", ScriptKind::Runnable, COUNT_AND_NOTE, false)
        .expect("publish");
    let again = publisher
        .publish_script(None, "count", ScriptKind::Runnable, COUNT_AND_NOTE, false)
        .expect("identical publish retry");
    assert_eq!(again.revision, first.revision);
    assert_eq!(again.digest, first.digest);

    let runner = harness
        .client()
        .with_request_id(Some(RequestId::new("run-1").expect("request id")));
    let params = RunScriptParams {
        board: "retry".to_owned(),
        name: "count".to_owned(),
        revision: None,
        args: json!({ "thread": 1 }),
        proof: None,
        dry_run: false,
    };
    let ran = runner.run_script(params.clone()).expect("run");
    assert_eq!(ran.plan.result, json!({ "seen": 0 }));

    // The board changes, so running the script again would see two notes and plan differently.
    client
        .post_card(post("retry", 1, "note", json!({ "text": "by hand" }), None))
        .expect("post note");
    let replayed = runner.run_script(params).expect("identical run retry");
    assert_eq!(replayed.plan.result, json!({ "seen": 0 }));
    assert_eq!(cards_of(&client, "retry", thread_number(1)).len(), 2);
    harness.stop_daemon();
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the starter catalog story reads best in order"
)]
fn starter_scripts_are_seeded_checked_previewed_and_finish_a_thread() {
    let Some(cli) = binaries() else {
        return;
    };
    let mut harness = Harness::new();
    harness.spawn_daemon();
    let client = harness.client();
    let root = harness.root();
    let repo = harness.init_repo();
    init_git_board(&client, "fin", &repo);

    // The daemon seeds every starter script as a workspace package, once.
    let names = |client: &SlateyardClient| -> Vec<String> {
        client
            .list_scripts(None)
            .expect("list scripts")
            .into_iter()
            .map(|package| package.name)
            .collect()
    };
    let seeded = names(&client);
    for script in [
        "std.finish",
        "std.result_gate",
        "std.review_flag",
        "std.lease_expired_triage",
        "std.stale_sweep",
        "std.maintenance_digest",
        "std.automation_audit",
    ] {
        assert!(seeded.iter().any(|name| name == script), "{seeded:?}");
    }
    harness.stop_daemon();
    harness.spawn_daemon();
    let client = harness.client();
    assert_eq!(names(&client), seeded, "a restart seeds nothing new");
    let finish = client
        .get_script(None, "std.finish", None)
        .expect("std.finish");
    assert_eq!(finish.revision.revision, 1);

    // `std.*` is reserved for the starter catalog.
    let mine = write_script(&root, "mine.lua", "return function()\nend\n");
    let (code, error) = cli_failure(
        &harness,
        &cli,
        &root,
        &["--board", "fin", "script", "publish", "std.mine", &mine],
    );
    assert_eq!(code, 2, "{error}");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| message.contains("std.")),
        "{error}"
    );

    // `script check --format` rewrites the file and publishes nothing.
    let messy = write_script(
        &root,
        "messy.lua",
        "return function(args)\n  return {ok=args}\nend",
    );
    let checked = harness.cli(
        &cli,
        &root,
        &["script", "check", "messy", &messy, "--format"],
    );
    assert!(
        matches!(&checked, Response::ScriptChecked { name, formatted: Some(_), .. } if name == "messy"),
        "{checked:?}"
    );
    assert_eq!(
        fs::read_to_string(&messy).expect("read formatted"),
        "return function(args)\n\treturn { ok = args }\nend\n"
    );
    assert!(!names(&client).iter().any(|name| name == "messy"));

    // A dry run shows the plan and changes nothing.
    let one = thread_number(1);
    client
        .create_thread("fin", "general", "Ship the fix", Vec::new())
        .expect("create thread");
    let claimed = client
        .claim_thread(claim("fin", 1, "alice", RunnerKind::None, true))
        .expect("claim");
    let worktree = PathBuf::from(&claimed.worktree.expect("worktree").path);
    let cursor = client.ping().expect("ping").cursor;
    let finish_args = |dry_run: bool| {
        let mut args = vec![
            "--agent",
            "alice",
            "script",
            "run",
            "std.finish",
            "--arg",
            "thread=1",
            "--arg",
            "commit=0123456",
            "--arg",
            "handoff=Ready for review",
        ];
        if dry_run {
            args.push("--dry-run");
        }
        args
    };
    let preview = harness.cli(&cli, &worktree, &finish_args(true));
    let Response::ScriptRan {
        plan,
        cards_posted,
        mutations_applied,
        dry_run,
        ..
    } = preview
    else {
        panic!("expected script_ran, got {preview:?}");
    };
    assert!(dry_run);
    assert_eq!(mutations_applied, 0);
    assert!(cards_posted.is_empty());
    assert_eq!(plan.mutations.len(), 3, "{plan:?}");
    assert_eq!(
        client.ping().expect("ping").cursor,
        cursor,
        "a dry run writes no event"
    );
    let detail = client.get_thread("fin", one).expect("thread");
    assert!(detail.thread.active_lease.is_some());
    assert!(detail.cards.is_empty(), "{:?}", detail.cards);

    // The real run posts the result and handoff and releases the lease, together.
    let (result, posted) = script_result(harness.cli(&cli, &worktree, &finish_args(false)));
    assert_eq!(
        result,
        json!({ "thread": "fin#1", "commit": "0123456", "released": true })
    );
    let kinds: Vec<_> = posted.iter().map(|card| card.card_type.as_str()).collect();
    assert_eq!(kinds, vec!["result", "handoff"]);
    assert_eq!(posted[0].data["commit"], "0123456");
    let detail = client.get_thread("fin", one).expect("thread");
    assert!(detail.thread.active_lease.is_none());
    assert_eq!(detail.thread.state, slateyard_model::ThreadState::Done);

    // The automation audit reads every project and reports recurring work, changing nothing.
    for (title, labels) in [
        ("Bump serde", vec!["deps", "needs-review"]),
        ("Bump tokio", vec!["deps"]),
        ("Bump clap", vec!["deps"]),
    ] {
        client
            .create_thread(
                "fin",
                "general",
                title,
                labels.into_iter().map(str::to_owned).collect(),
            )
            .expect("create thread");
    }
    let cursor = client.ping().expect("ping").cursor;
    let audit = harness.cli(
        &cli,
        &root,
        &["--board", "fin", "script", "run", "std.automation_audit"],
    );
    let Response::ScriptRan {
        plan,
        mutations_applied,
        ..
    } = audit
    else {
        panic!("expected script_ran, got {audit:?}");
    };
    assert_eq!(mutations_applied, 0);
    assert!(plan.mutations.is_empty(), "{plan:?}");
    assert_eq!(
        client.ping().expect("ping").cursor,
        cursor,
        "a report writes nothing"
    );
    let report = plan.result;
    assert_eq!(report["project_count"], json!(1));
    assert_eq!(
        report["projects"]["fin"],
        json!({ "open": 3, "done": 1, "leased": 0, "unclaimed": 3 })
    );
    assert_eq!(
        report["top_labels"][0],
        json!({ "name": "deps", "count": 3 })
    );
    assert_eq!(report["flagged"]["needs-review"], json!(["fin#2"]));
    let kinds: Vec<_> = report["opportunities"]
        .as_array()
        .expect("opportunities")
        .iter()
        .map(|item| item["kind"].as_str().expect("kind"))
        .collect();
    assert_eq!(kinds, ["channel_triage", "label_hook", "review_digest"]);
}
