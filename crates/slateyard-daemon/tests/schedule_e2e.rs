//! Real-process end-to-end tests for the built-in scheduler and the fleet read APIs.
//!
//! Each test drives the real daemon (ticking every 100 ms), the real confined
//! `slateyard-lua-worker`, and the real `slateyard` CLI.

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
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use slateyard_api::Response;
use slateyard_client::{InitBoardParams, ListEventsParams, ScheduleList, SlateyardClient};
use slateyard_model::{APPROVAL_APPROVED, APPROVAL_PENDING, BoardEvent, ScheduleSpec, ThreadState};

use support::{Harness, POLL, cli_binary, deadline, lua_worker_path, path_str, thread_number};

/// Posts a note on thread 1 for every tick it is run for.
const STAMP: &str = r#"local slateyard = require("slateyard")

return function(event)
	slateyard.post(1, "note", { text = "tick at " .. tostring(event.payload.tick_slot_ms) })
	return { slot = event.payload.tick_slot_ms }
end
"#;

/// Always fails.
const EXPLODE: &str = r#"return function(event)
	error("cannot handle " .. event.kind)
end
"#;

const SETTLE_TIMEOUT: Duration = Duration::from_secs(30);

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

fn init_board(client: &SlateyardClient, name: &str) {
    client
        .init_board(InitBoardParams {
            name: name.to_owned(),
            repo_root: None,
            git_common_dir: None,
            default_channel: None,
        })
        .expect("init board");
}

/// Publish a workspace script, or a project-local one on `board` with `--project-only`.
fn publish(harness: &Harness, cli: &Path, board: &str, name: &str, source: &str) {
    let root = harness.root();
    let (flag, file) = name
        .strip_prefix("local:")
        .map_or((None, name), |local| (Some("--project-only"), local));
    let path = root.join(format!("{file}.lua"));
    fs::write(&path, source).expect("write script");
    let path = path_str(&path);
    let mut args = vec!["--board", board, "script", "publish", file, path.as_str()];
    args.extend(flag);
    harness.cli(cli, &root, &args);
}

/// Run the CLI expecting failure; return the stderr JSON error.
fn cli_failure(harness: &Harness, cli: &Path, args: &[&str]) -> Value {
    let output = harness.cli_output(cli, &harness.root(), args);
    assert!(
        !output.status.success(),
        "slateyard {args:?} unexpectedly succeeded: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    serde_json::from_slice(&output.stderr).expect("error JSON")
}

fn wait_event(harness: &Harness, cli: &Path, args: &[&str]) -> BoardEvent {
    match harness.cli(cli, &harness.root(), args) {
        Response::Event { event } => event,
        other => panic!("expected an event, got {other:?}"),
    }
}

fn wait_for_schedules(
    client: &SlateyardClient,
    done: impl Fn(&ScheduleList) -> bool,
) -> ScheduleList {
    let until = deadline(SETTLE_TIMEOUT);
    loop {
        let list = client.list_schedules(None, true).expect("list schedules");
        if done(&list) {
            return list;
        }
        assert!(Instant::now() < until, "schedules did not settle: {list:?}");
        thread::sleep(POLL);
    }
}

fn ticks(client: &SlateyardClient) -> Vec<BoardEvent> {
    client
        .list_events(ListEventsParams {
            kinds: vec!["schedule.tick".to_owned()],
            limit: Some(1_000),
            ..ListEventsParams::default()
        })
        .expect("list events")
        .events
        .into_iter()
        .map(|item| item.event)
        .collect()
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the schedule lifecycle reads best as one story"
)]
fn interval_ticks_wake_board_and_fleet_waiters_and_obey_pause_and_remove() {
    let Some(cli) = binaries() else {
        return;
    };
    let mut harness = Harness::new();
    harness.spawn_daemon();
    let client = harness.client();
    init_board(&client, "sched");

    // A fleet-wide schedule belongs to no board, and `wait` without a board sees it.
    let Response::Schedule { schedule } = harness.cli(
        &cli,
        &harness.root(),
        &[
            "--agent",
            "carol",
            "schedule",
            "add",
            "heartbeat",
            "--every",
            "1s",
            "--all",
        ],
    ) else {
        panic!("schedule add did not return a schedule");
    };
    assert_eq!(schedule.board, None);
    assert_eq!(schedule.spec, ScheduleSpec::Every { seconds: 1 });
    assert_eq!(schedule.approved_by, "carol");
    // An agent only proposes a schedule; it stays paused until an operator resumes it.
    assert_eq!(
        (schedule.approval_status.as_str(), schedule.enabled),
        (APPROVAL_PENDING, false)
    );
    let denied = cli_failure(
        &harness,
        &cli,
        &[
            "--agent",
            "carol",
            "schedule",
            "resume",
            "heartbeat",
            "--all",
        ],
    );
    assert_eq!(denied["code"], "permission_denied", "{denied}");
    // The daemon's own actor name is reserved: it can neither resume nor propose.
    let reserved = cli_failure(
        &harness,
        &cli,
        &[
            "--agent",
            "slateyard",
            "schedule",
            "resume",
            "heartbeat",
            "--all",
        ],
    );
    assert_eq!(reserved["code"], "invalid_input", "{reserved}");
    let Response::Schedule { schedule } = harness.cli(
        &cli,
        &harness.root(),
        &["schedule", "resume", "heartbeat", "--all"],
    ) else {
        panic!("schedule resume did not return a schedule");
    };
    assert_eq!(
        (schedule.approval_status.as_str(), schedule.enabled),
        (APPROVAL_APPROVED, true)
    );
    let fleet_tick = wait_event(
        &harness,
        &cli,
        &["wait", "--event", "schedule.tick", "--timeout", "20s"],
    );
    assert_eq!(fleet_tick.board_id, None);
    assert_eq!(fleet_tick.payload["name"], "heartbeat");
    let again = wait_event(
        &harness,
        &cli,
        &[
            "wait",
            "--all",
            "--event",
            "schedule.tick",
            "--since",
            &fleet_tick.seq.to_string(),
            "--timeout",
            "20s",
        ],
    );
    assert_eq!(again.payload["name"], "heartbeat");
    assert!(again.seq > fleet_tick.seq);

    let Response::Schedule { schedule } = harness.cli(
        &cli,
        &harness.root(),
        &["schedule", "pause", "heartbeat", "--all"],
    ) else {
        panic!("schedule pause did not return a schedule");
    };
    assert!(!schedule.enabled);

    // A board schedule ticks on its board; a board-scoped wait wakes on it.
    let cursor = client.ping().expect("ping").cursor;
    let Response::Schedule { schedule } = harness.cli(
        &cli,
        &harness.root(),
        &[
            "--board", "sched", "schedule", "add", "pulse", "--every", "1",
        ],
    ) else {
        panic!("schedule add did not return a schedule");
    };
    assert_eq!(schedule.board.as_deref(), Some("sched"));
    let board_tick = wait_event(
        &harness,
        &cli,
        &[
            "--board",
            "sched",
            "wait",
            "--event",
            "schedule.tick",
            "--since",
            &cursor.to_string(),
            "--timeout",
            "20s",
        ],
    );
    assert_eq!(
        board_tick.board_id,
        Some(schedule.board_id.clone().expect("board id"))
    );
    assert_eq!(board_tick.payload["name"], "pulse");
    assert_eq!(board_tick.actor, "schedule:pulse");

    // The fleet activity feed names each tick's board.
    let feed = client
        .list_events(ListEventsParams {
            kinds: vec!["schedule.tick".to_owned()],
            limit: Some(1),
            ..ListEventsParams::default()
        })
        .expect("list events");
    assert_eq!(feed.events.len(), 1);
    assert_eq!(feed.events[0].board.as_deref(), Some("sched"));

    // Listing: the board's schedules, or every schedule with --all.
    let Response::Schedules { schedules, .. } = harness.cli(
        &cli,
        &harness.root(),
        &["--board", "sched", "schedule", "list"],
    ) else {
        panic!("schedule list did not return schedules");
    };
    assert_eq!(
        schedules
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>(),
        ["pulse"]
    );
    let Response::Schedules {
        schedules,
        recent_runs,
    } = harness.cli(&cli, &harness.root(), &["schedule", "list", "--all"])
    else {
        panic!("schedule list did not return schedules");
    };
    assert_eq!(schedules.len(), 2);
    assert!(
        recent_runs.iter().all(|run| run.status == "emitted"),
        "{recent_runs:?}"
    );

    // Every tick has exactly one run, and no slot fires twice, even across a restart.
    harness.stop_daemon();
    harness.spawn_daemon();
    let client = harness.client();
    let list = wait_for_schedules(&client, |list| {
        list.recent_runs
            .iter()
            .filter(|run| run.schedule_id == schedule.id)
            .count()
            >= 3
    });
    let tick_events = ticks(&client);
    assert_eq!(tick_events.len(), list.recent_runs.len());
    let mut slots: Vec<(String, i64)> = list
        .recent_runs
        .iter()
        .map(|run| (run.schedule_id.to_string(), run.tick_slot_ms))
        .collect();
    let total = slots.len();
    slots.sort_unstable();
    slots.dedup();
    assert_eq!(slots.len(), total, "a slot fired twice");

    // Removing stops the ticks; resuming starts from the next slot after now.
    let Response::Schedule { schedule } = harness.cli(
        &cli,
        &harness.root(),
        &["--board", "sched", "schedule", "remove", "pulse"],
    ) else {
        panic!("schedule remove did not return a schedule");
    };
    assert!(!schedule.enabled);
    let before = ticks(&client).len();
    thread::sleep(Duration::from_millis(1_500));
    assert_eq!(ticks(&client).len(), before, "a removed schedule ticked");
    let resumed_at = client.ping().expect("ping");
    let Response::Schedule { schedule } = harness.cli(
        &cli,
        &harness.root(),
        &["schedule", "resume", "heartbeat", "--all"],
    ) else {
        panic!("schedule resume did not return a schedule");
    };
    assert!(schedule.enabled);
    let next = wait_event(
        &harness,
        &cli,
        &[
            "wait",
            "--event",
            "schedule.tick",
            "--since",
            &resumed_at.cursor.to_string(),
            "--timeout",
            "20s",
        ],
    );
    assert_eq!(next.payload["name"], "heartbeat");
    let names: Vec<String> = client
        .list_schedules(None, true)
        .expect("list schedules")
        .schedules
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(names, ["heartbeat"]);

    // Bad specs fail cleanly.
    for args in [
        &[
            "--board",
            "sched",
            "schedule",
            "add",
            "x",
            "--cron",
            "61 * * * *",
        ][..],
        &[
            "--board",
            "sched",
            "schedule",
            "add",
            "x",
            "--cron",
            "0 9 * * *",
            "--tz",
            "Nowhere/Land",
        ][..],
        &["--board", "sched", "schedule", "add", "x", "--every", "0"][..],
    ] {
        let error = cli_failure(&harness, &cli, args);
        assert_eq!(error["code"], "invalid_input", "{args:?}: {error}");
    }
    harness.stop_daemon();
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the scheduled script lifecycle reads best as one story"
)]
fn scheduled_scripts_mutate_the_board_and_failures_need_attention() {
    let Some(cli) = binaries() else {
        return;
    };
    let mut harness = Harness::new();
    harness.spawn_daemon();
    let client = harness.client();
    init_board(&client, "ops");
    client
        .create_thread("ops", "general", "Nightly report", Vec::new())
        .expect("create thread");
    publish(&harness, &cli, "ops", "stamp", STAMP);
    publish(&harness, &cli, "ops", "explode", EXPLODE);
    publish(&harness, &cli, "ops", "local:tidy", STAMP);

    // A project-local script belongs to one project, so a workspace schedule cannot run it.
    let error = cli_failure(
        &harness,
        &cli,
        &[
            "schedule",
            "add",
            "x",
            "--every",
            "1s",
            "--all",
            "--script",
            "local:tidy",
        ],
    );
    assert_eq!(error["code"], "invalid_input");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| message.contains("project-local")),
        "{error}"
    );

    // A pinned script runs on every tick as `schedule:<name>` and mutates the board.
    let Response::Schedule { schedule } = harness.cli(
        &cli,
        &harness.root(),
        &[
            "--board", "ops", "schedule", "add", "stamp", "--every", "1s", "--script", "stamp@1",
        ],
    ) else {
        panic!("schedule add did not return a schedule");
    };
    assert_eq!(schedule.script_name.as_deref(), Some("stamp"));
    assert_eq!(schedule.script_revision, Some(1));
    let list = wait_for_schedules(&client, |list| {
        list.recent_runs
            .iter()
            .any(|run| run.schedule_id == schedule.id && run.status == "succeeded")
    });
    let run = list
        .recent_runs
        .iter()
        .find(|run| run.schedule_id == schedule.id && run.status == "succeeded")
        .expect("succeeded run");
    assert_eq!(run.mutations_applied, 1);
    let cards = client
        .get_thread("ops", thread_number(1))
        .expect("get thread")
        .cards;
    let stamped: Vec<_> = cards
        .iter()
        .filter(|card| card.actor == "schedule:stamp")
        .collect();
    assert!(!stamped.is_empty(), "{cards:?}");
    assert!(
        stamped[0].data["text"]
            .as_str()
            .is_some_and(|text| text.starts_with("tick at ")),
        "{stamped:?}"
    );
    let ran = client
        .list_events(ListEventsParams {
            board: Some("ops".to_owned()),
            kinds: vec!["schedule.ran".to_owned()],
            ..ListEventsParams::default()
        })
        .expect("list events");
    assert!(
        ran.events
            .iter()
            .any(|item| item.event.payload["status"] == "succeeded"),
        "{ran:?}"
    );

    // A failing script records a failed run and asks a human for attention.
    let Response::Schedule { schedule: boom } = harness.cli(
        &cli,
        &harness.root(),
        &[
            "--board", "ops", "schedule", "add", "boom", "--every", "1s", "--script", "explode",
        ],
    ) else {
        panic!("schedule add did not return a schedule");
    };
    let list = wait_for_schedules(&client, |list| {
        list.recent_runs
            .iter()
            .any(|run| run.schedule_id == boom.id && run.status == "failed")
    });
    let failed = list
        .recent_runs
        .iter()
        .find(|run| run.schedule_id == boom.id && run.status == "failed")
        .expect("failed run");
    assert!(
        failed
            .error
            .as_deref()
            .is_some_and(|error| error.contains("cannot handle schedule.tick")),
        "{failed:?}"
    );
    let status = client.status(Some("ops")).expect("status");
    let item = status
        .attention
        .iter()
        .find(|item| item.kind == "schedule_failed")
        .unwrap_or_else(|| panic!("no schedule_failed item: {:?}", status.attention));
    assert_eq!(item.board.as_deref(), Some("ops"));
    assert!(item.summary.contains("boom"), "{item:?}");

    // Pausing and removing quiets the schedules; a removed one leaves Attention.
    harness.cli(
        &cli,
        &harness.root(),
        &["--board", "ops", "schedule", "pause", "stamp"],
    );
    harness.cli(
        &cli,
        &harness.root(),
        &["--board", "ops", "schedule", "remove", "boom"],
    );
    let status = client.status(Some("ops")).expect("status");
    assert!(
        status
            .attention
            .iter()
            .all(|item| item.kind != "schedule_failed"),
        "{:?}",
        status.attention
    );
    let settled = client
        .get_thread("ops", thread_number(1))
        .expect("get thread")
        .cards
        .len();
    thread::sleep(Duration::from_millis(1_500));
    assert_eq!(
        client
            .get_thread("ops", thread_number(1))
            .expect("get thread")
            .cards
            .len(),
        settled,
        "a paused schedule ran its script"
    );

    // The fleet thread list spans boards with their names.
    init_board(&client, "web");
    client
        .create_thread("web", "general", "Landing page", Vec::new())
        .expect("create thread");
    let fleet = client
        .list_fleet_threads(Some(ThreadState::Open), Vec::new(), None)
        .expect("fleet threads");
    let mut boards: Vec<&str> = fleet.threads.iter().map(|t| t.board.as_str()).collect();
    boards.sort_unstable();
    assert_eq!(boards, ["ops", "web"]);
    harness.stop_daemon();
}

/// Reports every project's open thread count; read-only.
const DIGEST: &str = r#"local slateyard = require("slateyard")

return function()
	local counts = {}
	for _, project in ipairs(slateyard.projects()) do
		counts[project.name] = 0
	end
	for _, thread in ipairs(slateyard.fleet_threads({ state = "open" })) do
		counts[thread.project] = counts[thread.project] + 1
	end
	return { open = counts, project = slateyard.context().project or "none" }
end
"#;

/// Tries to write from a digest.
const WRITING_DIGEST: &str = r#"local slateyard = require("slateyard")

return function()
	slateyard.post(1, "note", { text = "digests cannot write" })
end
"#;

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the fan-out, digest, and read-only failure story reads best in order"
)]
fn workspace_schedules_fan_out_per_project_and_digests_keep_their_output() {
    let Some(cli) = binaries() else {
        return;
    };
    let mut harness = Harness::new();
    harness.spawn_daemon();
    let client = harness.client();
    for project in ["alpha", "beta"] {
        init_board(&client, project);
        client
            .create_thread(project, "general", "Nightly report", Vec::new())
            .expect("create thread");
    }
    client
        .create_thread("beta", "general", "Second task", Vec::new())
        .expect("create thread");
    publish(&harness, &cli, "alpha", "stamp", STAMP);
    publish(&harness, &cli, "alpha", "census", DIGEST);
    publish(&harness, &cli, "alpha", "scribble", WRITING_DIGEST);

    // A workspace fan-out runs the script once per project per tick, on that project.
    let Response::Schedule { schedule: fanout } = harness.cli(
        &cli,
        &harness.root(),
        &[
            "schedule", "add", "stamp", "--every", "1s", "--all", "--script", "stamp", "--fanout",
        ],
    ) else {
        panic!("schedule add did not return a schedule");
    };
    assert_eq!(fanout.board, None);
    let list = wait_for_schedules(&client, |list| {
        ["alpha", "beta"].iter().all(|project| {
            list.recent_runs.iter().any(|run| {
                run.schedule_id == fanout.id
                    && run.status == "succeeded"
                    && run.board.as_deref() == Some(*project)
            })
        })
    });
    let first = list
        .recent_runs
        .iter()
        .find(|run| run.schedule_id == fanout.id && run.status == "succeeded")
        .expect("succeeded run");
    let slot_runs = list
        .recent_runs
        .iter()
        .filter(|run| (&run.schedule_id, run.tick_slot_ms) == (&fanout.id, first.tick_slot_ms))
        .count();
    assert_eq!(slot_runs, 2, "one run per project per slot");
    for project in ["alpha", "beta"] {
        let cards = client
            .get_thread(project, thread_number(1))
            .expect("get thread")
            .cards;
        assert!(
            cards.iter().any(|card| card.actor == "schedule:stamp"),
            "{project}: {cards:?}"
        );
    }
    harness.cli(
        &cli,
        &harness.root(),
        &["schedule", "remove", "stamp", "--all"],
    );

    // A workspace digest runs once, reads every project, and keeps its result.
    let Response::Schedule { schedule: digest } = harness.cli(
        &cli,
        &harness.root(),
        &[
            "schedule", "add", "census", "--every", "1s", "--all", "--script", "census", "--digest",
        ],
    ) else {
        panic!("schedule add did not return a schedule");
    };
    let list = wait_for_schedules(&client, |list| {
        list.recent_runs
            .iter()
            .any(|run| run.schedule_id == digest.id && run.status == "succeeded")
    });
    let run = list
        .recent_runs
        .iter()
        .find(|run| run.schedule_id == digest.id && run.status == "succeeded")
        .expect("digest run");
    assert_eq!(run.board, None);
    assert_eq!(run.mutations_applied, 0);
    assert_eq!(
        run.output,
        Some(json!({"open": {"alpha": 1, "beta": 2}, "project": "none"}))
    );

    // A digest that tries to write fails and asks a human for attention.
    let Response::Schedule { schedule: scribble } = harness.cli(
        &cli,
        &harness.root(),
        &[
            "schedule", "add", "scribble", "--every", "1s", "--all", "--script", "scribble",
            "--digest",
        ],
    ) else {
        panic!("schedule add did not return a schedule");
    };
    let list = wait_for_schedules(&client, |list| {
        list.recent_runs
            .iter()
            .any(|run| run.schedule_id == scribble.id && run.status == "failed")
    });
    let failed = list
        .recent_runs
        .iter()
        .find(|run| run.schedule_id == scribble.id && run.status == "failed")
        .expect("failed digest");
    assert!(
        failed
            .error
            .as_deref()
            .is_some_and(|error| error.contains("read-only")),
        "{failed:?}"
    );
    let status = client.status(None).expect("status");
    assert!(
        status
            .attention
            .iter()
            .any(|item| item.kind == "schedule_failed" && item.summary.contains("scribble")),
        "{:?}",
        status.attention
    );
    harness.cli(
        &cli,
        &harness.root(),
        &["schedule", "remove", "scribble", "--all"],
    );
    harness.cli(
        &cli,
        &harness.root(),
        &["schedule", "remove", "census", "--all"],
    );
}
