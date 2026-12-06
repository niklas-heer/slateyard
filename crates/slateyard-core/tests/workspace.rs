//! Workspace-shared scripts, hooks, and schedules: addressing, approval, circuit breakers,
//! fan-out and digest runs, and the attention fixes that came with them.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::too_many_lines,
    reason = "test helpers outside #[test] functions should fail loudly, as clippy.toml allows in tests; scenario tests read top to bottom"
)]

mod support;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use sha2::{Digest as _, Sha256};
use slateyard_core::{
    AddHook, AddSchedule, ApplyScriptPlan, AttentionKind, BoardStore, CIRCUIT_BREAKER_THRESHOLD,
    CausalAncestry, ClaimThread, CreateThread, EventQuery, HookTrigger, InitBoard, PostCard,
    PublishScript, ReadSnapshot,
};
use slateyard_model::{
    APPROVAL_APPROVED, APPROVAL_PENDING, ErrorCode, EventSeq, Hook, LeaseProof, LockedDependency,
    ProposedMutation, RunnerKind, ScheduleMode, ScriptKind, ScriptRevision, ThreadNumber,
};
use support::{SimClock, SimIds, ctx, memory_store};

const DEMO: &str = "demo";
const WEB: &str = "web";
const RUNNABLE: &str = "return function()\n\treturn { ok = true }\nend\n";

fn n(value: u64) -> ThreadNumber {
    ThreadNumber::new(value).unwrap()
}

fn digest(source: &str) -> String {
    Sha256::digest(source.as_bytes())
        .iter()
        .fold(String::new(), |mut hex, byte| {
            write!(hex, "{byte:02x}").unwrap();
            hex
        })
}

fn seed(store: &mut BoardStore) {
    for board in [DEMO, WEB] {
        store
            .init_board(
                &ctx("human"),
                &InitBoard {
                    name: board.into(),
                    repo_root: None,
                    git_common_dir: None,
                    default_channel: None,
                },
            )
            .unwrap();
        store
            .create_thread(
                &ctx("human"),
                &CreateThread {
                    board: board.into(),
                    channel: "general".into(),
                    title: format!("first on {board}"),
                    labels: Vec::new(),
                    external_key: None,
                },
            )
            .unwrap();
    }
}

fn setup() -> (Arc<SimClock>, BoardStore) {
    let clock = SimClock::new();
    let mut store = memory_store(&clock, &SimIds::new());
    seed(&mut store);
    (clock, store)
}

fn publish_input(board: Option<&str>, name: &str, kind: ScriptKind, source: &str) -> PublishScript {
    PublishScript {
        board: board.map(str::to_owned),
        name: name.into(),
        kind,
        source: source.into(),
        digest: digest(source),
        dependencies: Vec::new(),
    }
}

fn publish(
    store: &mut BoardStore,
    board: Option<&str>,
    name: &str,
    source: &str,
) -> Result<ScriptRevision, ErrorCode> {
    store
        .publish_script_revision(
            &ctx("agent-a"),
            &publish_input(board, name, ScriptKind::Runnable, source),
        )
        .map_err(|error| error.code())
}

fn note(store: &mut BoardStore, board: &str, actor: &str, card_type: &str, text: &str) -> EventSeq {
    store
        .post_card(
            &ctx(actor),
            &PostCard {
                board: board.into(),
                thread: n(1),
                card_type: card_type.into(),
                data: json!({ "text": text }),
                proof: None,
            },
        )
        .unwrap();
    store.cursor().unwrap()
}

fn claim(store: &mut BoardStore, board: &str, actor: &str) -> LeaseProof {
    store
        .claim_thread(
            &ctx(actor),
            &ClaimThread {
                board: board.into(),
                thread: Some(n(1)),
                runner: RunnerKind::None,
                ..ClaimThread::default()
            },
        )
        .unwrap()
        .proof
}

fn plan(
    board: &str,
    script: &ScriptRevision,
    proof: Option<LeaseProof>,
    mutations: Vec<ProposedMutation>,
) -> ApplyScriptPlan {
    ApplyScriptPlan {
        board: board.into(),
        script_name: script.name.clone(),
        requested_revision: None,
        args: json!({}),
        proof,
        script_revision: script.revision,
        script_revision_id: Some(script.id.clone()),
        script_digest: script.digest.clone(),
        result: json!({ "ok": true }),
        mutations,
        pinned_schemas: BTreeMap::new(),
        hook: None,
        schedule: None,
        expected_board_seq: None,
    }
}

fn attention(store: &BoardStore, board: Option<&str>, kind: AttentionKind) -> usize {
    store
        .status_snapshot(board)
        .unwrap()
        .attention
        .iter()
        .filter(|item| item.kind == kind)
        .count()
}

fn events(store: &BoardStore, kind: &str) -> usize {
    store
        .list_events_since(&EventQuery {
            kinds: vec![kind.into()],
            ..EventQuery::default()
        })
        .unwrap()
        .len()
}

#[test]
fn project_local_packages_never_shadow_workspace_packages() {
    let (_clock, mut store) = setup();
    let local = publish(&mut store, Some(DEMO), "foo", "return function()\nend\n").unwrap();
    assert_eq!(local.name, "local:foo");
    // A bare name only ever means the workspace package.
    let missing = store
        .get_script_revision(Some(DEMO), "foo", None)
        .unwrap_err();
    assert_eq!(missing.code(), ErrorCode::NotFound);
    assert!(missing.to_string().contains("local:foo"), "{missing}");

    let shared = publish(&mut store, None, "foo", RUNNABLE).unwrap();
    assert_eq!(shared.name, "foo");
    let bare = store.get_script_revision(Some(DEMO), "foo", None).unwrap();
    let prefixed = store
        .get_script_revision(Some(DEMO), "local:foo", None)
        .unwrap();
    assert_eq!(bare.revision, shared);
    assert_eq!(prefixed.revision, local);
    assert_ne!(bare.revision.digest, prefixed.revision.digest);
    // `local:` needs a project, and other projects never see it.
    assert_eq!(
        store
            .get_script_revision(None, "local:foo", None)
            .unwrap_err()
            .code(),
        ErrorCode::InvalidInput
    );
    assert_eq!(
        store
            .get_script_revision(Some(WEB), "local:foo", None)
            .unwrap_err()
            .code(),
        ErrorCode::NotFound
    );
    let web: Vec<String> = store
        .list_scripts(Some(WEB))
        .unwrap()
        .into_iter()
        .map(|package| package.address())
        .collect();
    assert_eq!(web, vec!["foo"]);
    let demo: Vec<String> = store
        .list_scripts(Some(DEMO))
        .unwrap()
        .into_iter()
        .map(|package| package.address())
        .collect();
    assert_eq!(demo, vec!["foo", "local:foo"]);
    assert_eq!(store.list_scripts(None).unwrap().len(), 2);

    // A new project-local package may not take a workspace name.
    publish(&mut store, None, "bar", RUNNABLE).unwrap();
    assert_eq!(
        publish(&mut store, Some(DEMO), "bar", RUNNABLE),
        Err(ErrorCode::AlreadyExists)
    );
    // `std.*` is reserved for built-ins.
    assert_eq!(
        publish(&mut store, None, "std.finish", RUNNABLE),
        Err(ErrorCode::InvalidInput)
    );
    assert_eq!(
        publish(&mut store, Some(DEMO), "std.mine", RUNNABLE),
        Err(ErrorCode::InvalidInput)
    );
    // A workspace package cannot lock a project-local library.
    let library = store
        .publish_script_revision(
            &ctx("agent-a"),
            &publish_input(Some(DEMO), "lib.util", ScriptKind::Library, "return {}\n"),
        )
        .unwrap();
    let mut entry = publish_input(None, "app", ScriptKind::Runnable, RUNNABLE);
    entry.dependencies = vec![LockedDependency {
        name: library.name.clone(),
        revision: library.revision,
        digest: library.digest.clone(),
        revision_id: Some(library.id.clone()),
    }];
    assert_eq!(
        store
            .publish_script_revision(&ctx("agent-a"), &entry)
            .unwrap_err()
            .code(),
        ErrorCode::InvalidInput
    );
    // The same lock is fine from inside the project, and records the exact revision.
    entry.board = Some(DEMO.into());
    let locked = store
        .publish_script_revision(&ctx("agent-a"), &entry)
        .unwrap();
    assert_eq!(locked.dependencies[0].revision_id, Some(library.id.clone()));
    let bundle = store
        .load_script_bundle(Some(DEMO), "local:app", None)
        .unwrap();
    assert_eq!(bundle.libraries, vec![library]);
    let by_id = store.load_script_bundle_by_id(&locked.id).unwrap();
    assert_eq!(by_id.revision, locked);
}

#[test]
fn built_in_packages_are_seeded_idempotently() {
    let (_clock, mut store) = setup();
    let input = publish_input(None, "std.finish", ScriptKind::Runnable, RUNNABLE);
    let first = store.seed_builtin_script(&input).unwrap();
    assert!(first.published);
    assert_eq!(first.revision.author, "slateyard");
    let again = store.seed_builtin_script(&input).unwrap();
    assert!(!again.published);
    assert_eq!(again.revision, first.revision);
    let changed = publish_input(
        None,
        "std.finish",
        ScriptKind::Runnable,
        "return function()\n\treturn { ok = false }\nend\n",
    );
    let upgraded = store.seed_builtin_script(&changed).unwrap();
    assert!(upgraded.published);
    assert_eq!(upgraded.revision.revision, 2);
    // Built-ins are workspace packages.
    let local = publish_input(Some(DEMO), "std.finish", ScriptKind::Runnable, RUNNABLE);
    assert_eq!(
        store.seed_builtin_script(&local).unwrap_err().code(),
        ErrorCode::InvalidInput
    );
}

#[test]
fn a_proof_for_another_projects_thread_is_rejected() {
    let (_clock, mut store) = setup();
    let script = publish(&mut store, None, "finish", RUNNABLE).unwrap();
    // Both projects have a thread #1; the proof only guards the one on `demo`.
    let proof = claim(&mut store, DEMO, "agent-a");
    claim(&mut store, WEB, "agent-b");
    let release = ProposedMutation::ReleaseLease {
        thread: n(1),
        done: true,
        keep_session: false,
    };
    let error = store
        .apply_script_plan(
            &ctx("agent-a"),
            &plan(WEB, &script, Some(proof.clone()), vec![release.clone()]),
        )
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::InvalidInput, "{error}");
    let progress = ProposedMutation::PostCard {
        thread: n(1),
        card_type: "result".into(),
        data: json!({ "commit": "abc123" }),
    };
    assert_eq!(
        store
            .apply_script_plan(
                &ctx("agent-a"),
                &plan(WEB, &script, Some(proof.clone()), vec![progress]),
            )
            .unwrap_err()
            .code(),
        ErrorCode::InvalidInput
    );
    let web = store.get_thread(WEB, n(1)).unwrap().thread;
    assert!(web.active_lease.is_some(), "web #1 keeps its lease");
    // On its own project the proof works.
    let applied = store
        .apply_script_plan(
            &ctx("agent-a"),
            &plan(DEMO, &script, Some(proof), vec![release]),
        )
        .unwrap();
    assert_eq!(applied.released.len(), 1);
}

#[test]
fn automation_notes_never_answer_a_question() {
    let (_clock, mut store) = setup();
    note(&mut store, DEMO, "agent-a", "question", "which port?");
    assert_eq!(attention(&store, Some(DEMO), AttentionKind::Question), 1);
    for actor in ["hook:triage", "schedule:sweep", "slateyard"] {
        note(&mut store, DEMO, actor, "note", "automated");
        assert_eq!(
            attention(&store, Some(DEMO), AttentionKind::Question),
            1,
            "a note from {actor} is not a reply"
        );
    }
    note(&mut store, DEMO, "human", "note", "use 8080");
    assert_eq!(attention(&store, Some(DEMO), AttentionKind::Question), 0);
}

fn workspace_hook(name: &str) -> AddHook {
    AddHook {
        board: None,
        name: name.into(),
        script_name: "triage".into(),
        event_kind: "card.posted".into(),
        ..AddHook::default()
    }
}

#[test]
fn workspace_hooks_filter_projects_card_types_and_labels_before_running() {
    let (_clock, mut store) = setup();
    let script = publish(&mut store, None, "triage", RUNNABLE).unwrap();
    publish(&mut store, Some(DEMO), "mine", RUNNABLE).unwrap();
    let hook = store
        .add_hook(
            &ctx("operator"),
            &AddHook {
                board_filter: vec![DEMO.into()],
                card_type_filter: Some("result".into()),
                ..workspace_hook("results")
            },
        )
        .unwrap();
    assert_eq!(hook.board, None);
    assert_eq!(hook.script_name, "triage");
    assert_eq!(hook.script_revision_id, script.id);
    assert_eq!(hook.approval_status, APPROVAL_APPROVED);

    let seq = note(&mut store, DEMO, "human", "note", "hello");
    let demo = store.get_board_by_name(DEMO).unwrap().id;
    let web = store.get_board_by_name(WEB).unwrap().id;
    let matching = |store: &BoardStore, board, payload| {
        store
            .list_matching_hooks(board, "card.posted", Some("general"), seq, &payload)
            .unwrap()
            .len()
    };
    assert_eq!(matching(&store, &demo, json!({ "card_type": "result" })), 1);
    assert_eq!(matching(&store, &demo, json!({ "card_type": "note" })), 0);
    assert_eq!(matching(&store, &web, json!({ "card_type": "result" })), 0);

    let labels = store
        .add_hook(
            &ctx("operator"),
            &AddHook {
                event_kind: "thread.labeled".into(),
                label_filter: Some("blocked".into()),
                ..workspace_hook("blocked")
            },
        )
        .unwrap();
    let seq = note(&mut store, WEB, "human", "note", "later");
    let labeled = store
        .list_matching_hooks(
            &web,
            "thread.labeled",
            None,
            seq,
            &json!({ "label": "blocked" }),
        )
        .unwrap();
    assert_eq!(labeled, vec![labels]);
    assert!(
        store
            .list_matching_hooks(&web, "thread.labeled", None, seq, &json!({ "label": "x" }))
            .unwrap()
            .is_empty()
    );

    // Listing: a project sees its own hooks and the workspace hooks that apply to it.
    let names = |board| -> Vec<String> {
        store
            .list_hooks(board)
            .unwrap()
            .hooks
            .into_iter()
            .map(|hook| hook.name)
            .collect()
    };
    assert_eq!(names(Some(DEMO)), vec!["blocked", "results"]);
    assert_eq!(names(Some(WEB)), vec!["blocked"]);
    assert_eq!(names(None), vec!["blocked", "results"]);

    // A workspace hook commits on the triggering event's project only.
    let trigger = |event_seq| HookTrigger {
        hook_id: hook.id.clone(),
        event_seq,
        ancestry: CausalAncestry::default(),
    };
    let demo_seq = note(&mut store, DEMO, "human", "note", "done");
    let on_web = ApplyScriptPlan {
        hook: Some(trigger(demo_seq)),
        ..plan(WEB, &script, None, Vec::new())
    };
    assert_eq!(
        store
            .apply_script_plan(&ctx("hook:results"), &on_web)
            .unwrap_err()
            .code(),
        ErrorCode::InvalidInput
    );
    let on_demo = ApplyScriptPlan {
        hook: Some(trigger(demo_seq)),
        ..plan(DEMO, &script, None, Vec::new())
    };
    let applied = store
        .apply_script_plan(&ctx("hook:results"), &on_demo)
        .unwrap();
    assert_eq!(applied.hook_run.unwrap().status, "succeeded");

    // Bad combinations.
    let error = |store: &mut BoardStore, input: &AddHook| {
        store.add_hook(&ctx("operator"), input).unwrap_err().code()
    };
    assert_eq!(
        error(
            &mut store,
            &AddHook {
                script_name: "local:mine".into(),
                ..workspace_hook("local")
            }
        ),
        ErrorCode::InvalidInput,
        "a workspace hook cannot run a project-local script"
    );
    assert_eq!(
        error(
            &mut store,
            &AddHook {
                board: Some(DEMO.into()),
                board_filter: vec![WEB.into()],
                ..workspace_hook("scoped")
            }
        ),
        ErrorCode::InvalidInput
    );
    assert_eq!(
        error(
            &mut store,
            &AddHook {
                board_filter: vec!["nope".into()],
                ..workspace_hook("unknown")
            }
        ),
        ErrorCode::NotFound
    );
    // A project hook may run a workspace script by its bare name or its own local script.
    store
        .add_hook(
            &ctx("operator"),
            &AddHook {
                board: Some(DEMO.into()),
                ..workspace_hook("shared")
            },
        )
        .unwrap();
    let own = store
        .add_hook(
            &ctx("operator"),
            &AddHook {
                board: Some(DEMO.into()),
                script_name: "local:mine".into(),
                ..workspace_hook("own")
            },
        )
        .unwrap();
    assert_eq!(own.script_name, "local:mine");
}

#[test]
fn pending_hooks_wait_for_an_operator() {
    let (_clock, mut store) = setup();
    publish(&mut store, None, "triage", RUNNABLE).unwrap();
    let pending = store
        .add_hook(
            &ctx("agent-a"),
            &AddHook {
                pending_approval: true,
                ..workspace_hook("proposed")
            },
        )
        .unwrap();
    assert!(!pending.enabled);
    assert_eq!(pending.approval_status, APPROVAL_PENDING);
    assert_eq!(pending.approved_by, "agent-a");
    assert_eq!(attention(&store, None, AttentionKind::ApprovalPending), 1);
    // A workspace proposal concerns every project, so each project's status shows it.
    assert_eq!(
        attention(&store, Some(DEMO), AttentionKind::ApprovalPending),
        1
    );
    let seq = note(&mut store, DEMO, "human", "note", "done");
    let demo = store.get_board_by_name(DEMO).unwrap().id;
    assert!(
        store
            .list_matching_hooks(&demo, "card.posted", Some("general"), seq, &json!({}))
            .unwrap()
            .is_empty(),
        "a pending hook never runs"
    );

    assert_eq!(
        store
            .set_hook_enabled(&ctx("agent-a"), None, "proposed", true, false)
            .unwrap_err()
            .code(),
        ErrorCode::PermissionDenied
    );
    let approved = store
        .set_hook_enabled(&ctx("operator"), None, "proposed", true, true)
        .unwrap();
    assert!(approved.enabled);
    assert_eq!(approved.approval_status, APPROVAL_APPROVED);
    assert_eq!(approved.approved_by, "operator");
    assert_eq!(events(&store, "hook.enabled"), 1);
    assert_eq!(attention(&store, None, AttentionKind::ApprovalPending), 0);

    // Once approved, anyone may pause and resume it.
    let paused = store
        .set_hook_enabled(&ctx("agent-a"), None, "proposed", false, false)
        .unwrap();
    assert!(!paused.enabled);
    let resumed = store
        .set_hook_enabled(&ctx("agent-a"), None, "proposed", true, false)
        .unwrap();
    assert!(resumed.enabled);
    assert_eq!(resumed.approved_by, "operator");
    assert_eq!(events(&store, "hook.disabled"), 1);
    assert_eq!(
        store
            .set_hook_enabled(&ctx("operator"), Some(DEMO), "proposed", true, true)
            .unwrap_err()
            .code(),
        ErrorCode::NotFound,
        "the workspace hook is not a project hook"
    );
}

#[test]
fn hooks_trip_the_circuit_breaker_after_consecutive_failures() {
    let (_clock, mut store) = setup();
    publish(&mut store, None, "triage", RUNNABLE).unwrap();
    let hook: Hook = store
        .add_hook(&ctx("operator"), &workspace_hook("flaky"))
        .unwrap();
    let fail = |store: &mut BoardStore| {
        let seq = note(store, DEMO, "human", "note", "tick");
        store
            .record_hook_run(&hook.id, seq, "failed", Some("boom"), 0)
            .unwrap();
    };
    for _ in 1..CIRCUIT_BREAKER_THRESHOLD {
        fail(&mut store);
    }
    // A success resets the count.
    let seq = note(&mut store, DEMO, "human", "note", "ok");
    store
        .record_hook_run(&hook.id, seq, "succeeded", None, 0)
        .unwrap();
    let listed = store.list_hooks(None).unwrap().hooks;
    assert_eq!(listed[0].consecutive_failures, 0);
    assert!(listed[0].enabled);

    for _ in 0..CIRCUIT_BREAKER_THRESHOLD {
        fail(&mut store);
    }
    let tripped = &store.list_hooks(None).unwrap().hooks[0];
    assert!(!tripped.enabled);
    assert_eq!(tripped.consecutive_failures, CIRCUIT_BREAKER_THRESHOLD);
    assert_eq!(
        tripped.disabled_reason.as_deref(),
        Some("circuit_breaker: disabled after 5 consecutive failures")
    );
    assert_eq!(events(&store, "hook.disabled"), 1);

    // An operator re-enable resets the breaker.
    let enabled = store
        .set_hook_enabled(&ctx("operator"), None, "flaky", true, true)
        .unwrap();
    assert!(enabled.enabled);
    assert_eq!(enabled.consecutive_failures, 0);
    assert_eq!(enabled.disabled_reason, None);
}

fn schedule(board: Option<&str>, name: &str, script: &str) -> AddSchedule {
    AddSchedule {
        board: board.map(str::to_owned),
        name: name.into(),
        every_secs: Some(60),
        script_name: Some(script.into()),
        ..AddSchedule::default()
    }
}

#[test]
fn workspace_fanout_schedules_run_once_per_project_per_slot() {
    let (clock, mut store) = setup();
    publish(&mut store, None, "sweep", RUNNABLE).unwrap();
    let added = store
        .add_schedule(&ctx("human"), &schedule(None, "sweep", "sweep"))
        .unwrap();
    assert_eq!(added.mode, ScheduleMode::ProjectFanout);
    assert!(added.script_revision_id.is_some());

    clock.advance(Duration::from_mins(1));
    let ticks = store.tick_due_schedules().unwrap();
    let boards: Vec<_> = ticks
        .iter()
        .map(|tick| tick.run.board.as_deref().unwrap())
        .collect();
    assert_eq!(boards, vec![DEMO, WEB]);
    assert_eq!(ticks[0].event.seq, ticks[1].event.seq, "one tick event");
    assert!(
        store.tick_due_schedules().unwrap().is_empty(),
        "deduplicated"
    );
    assert_eq!(store.pending_schedule_runs().unwrap().len(), 2);

    store
        .finish_schedule_run(&ticks[0].run.id, "failed", Some("boom"), 0, None)
        .unwrap();
    store
        .finish_schedule_run(&ticks[1].run.id, "succeeded", None, 0, None)
        .unwrap();
    let failed: Vec<_> = store
        .status_snapshot(None)
        .unwrap()
        .attention
        .into_iter()
        .filter(|item| item.kind == AttentionKind::ScheduleFailed)
        .collect();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].board.as_deref(), Some(DEMO));
    assert_eq!(
        attention(&store, Some(WEB), AttentionKind::ScheduleFailed),
        0
    );

    // A scheduled plan commits only on its run's project.
    clock.advance(Duration::from_mins(1));
    let ticks = store.tick_due_schedules().unwrap();
    let script = store
        .get_script_revision(None, "sweep", None)
        .unwrap()
        .revision;
    let scheduled = |board: &str, tick: &slateyard_core::DueScheduleTick| ApplyScriptPlan {
        schedule: Some(slateyard_core::ScheduleTrigger {
            schedule_id: tick.schedule.id.clone(),
            run_id: tick.run.id.clone(),
        }),
        result: json!({ "swept": board }),
        ..plan(board, &script, None, Vec::new())
    };
    assert_eq!(
        store
            .apply_script_plan(&ctx("schedule:sweep"), &scheduled(WEB, &ticks[0]))
            .unwrap_err()
            .code(),
        ErrorCode::InvalidInput
    );
    let applied = store
        .apply_script_plan(&ctx("schedule:sweep"), &scheduled(DEMO, &ticks[0]))
        .unwrap();
    let run = applied.schedule_run.unwrap();
    assert_eq!(run.status, "succeeded");
    assert_eq!(run.output, Some(json!({ "swept": DEMO })));
    assert_eq!(attention(&store, None, AttentionKind::ScheduleFailed), 0);
}

#[test]
fn workspace_digests_run_once_and_keep_their_output() {
    let (clock, mut store) = setup();
    publish(&mut store, None, "digest", RUNNABLE).unwrap();
    publish(&mut store, Some(DEMO), "mine", RUNNABLE).unwrap();
    let added = store
        .add_schedule(
            &ctx("human"),
            &AddSchedule {
                mode: Some(ScheduleMode::WorkspaceDigest),
                ..schedule(None, "weekly", "digest")
            },
        )
        .unwrap();
    assert_eq!(added.mode, ScheduleMode::WorkspaceDigest);
    clock.advance(Duration::from_mins(1));
    let ticks = store.tick_due_schedules().unwrap();
    assert_eq!(ticks.len(), 1);
    assert_eq!(ticks[0].run.board, None);
    let output = json!({ "projects": 2, "stale": [] });
    store
        .finish_schedule_run(&ticks[0].run.id, "succeeded", None, 0, Some(&output))
        .unwrap();
    let runs = store.list_schedules(None, true).unwrap().recent_runs;
    assert_eq!(runs[0].output, Some(output));

    // A workspace schedule runs workspace scripts only.
    assert_eq!(
        store
            .add_schedule(&ctx("human"), &schedule(None, "local", "local:mine"))
            .unwrap_err()
            .code(),
        ErrorCode::InvalidInput
    );
    // A project schedule may run its own local script.
    let own = store
        .add_schedule(&ctx("human"), &schedule(Some(DEMO), "own", "local:mine"))
        .unwrap();
    assert_eq!(own.script_name.as_deref(), Some("local:mine"));
    assert_eq!(own.mode, ScheduleMode::ProjectFanout);
}

#[test]
fn schedules_need_approval_and_trip_the_circuit_breaker() {
    let (clock, mut store) = setup();
    publish(&mut store, None, "sweep", RUNNABLE).unwrap();
    let pending = store
        .add_schedule(
            &ctx("agent-a"),
            &AddSchedule {
                pending_approval: true,
                ..schedule(None, "sweep", "sweep")
            },
        )
        .unwrap();
    assert!(!pending.enabled);
    assert_eq!(pending.approval_status, APPROVAL_PENDING);
    assert_eq!(attention(&store, None, AttentionKind::ApprovalPending), 1);
    clock.advance(Duration::from_mins(1));
    assert!(store.tick_due_schedules().unwrap().is_empty());
    assert_eq!(
        store
            .set_schedule_enabled(&ctx("agent-a"), None, "sweep", true, false)
            .unwrap_err()
            .code(),
        ErrorCode::PermissionDenied
    );
    let approved = store
        .set_schedule_enabled(&ctx("operator"), None, "sweep", true, true)
        .unwrap();
    assert_eq!(approved.approved_by, "operator");
    assert_eq!(approved.approval_status, APPROVAL_APPROVED);
    assert_eq!(attention(&store, None, AttentionKind::ApprovalPending), 0);

    // Every project failing in one slot counts as one failure.
    for slot in 1..=CIRCUIT_BREAKER_THRESHOLD {
        clock.advance(Duration::from_mins(1));
        let ticks = store.tick_due_schedules().unwrap();
        assert_eq!(ticks.len(), 2, "slot {slot}");
        for tick in &ticks {
            store
                .finish_schedule_run(&tick.run.id, "failed", Some("boom"), 0, None)
                .unwrap();
        }
        let current = &store.list_schedules(None, true).unwrap().schedules[0];
        assert_eq!(current.consecutive_failures, slot);
    }
    let tripped = &store.list_schedules(None, true).unwrap().schedules[0];
    assert!(!tripped.enabled);
    assert_eq!(
        tripped.disabled_reason.as_deref(),
        Some("circuit_breaker: disabled after 5 consecutive failures")
    );
    assert_eq!(events(&store, "schedule.disabled"), 1);
    clock.advance(Duration::from_mins(1));
    assert!(store.tick_due_schedules().unwrap().is_empty());

    let resumed = store
        .set_schedule_enabled(&ctx("operator"), None, "sweep", true, true)
        .unwrap();
    assert!(resumed.enabled);
    assert_eq!(resumed.consecutive_failures, 0);
    assert_eq!(resumed.disabled_reason, None);
}

#[test]
fn workspace_snapshots_read_projects_and_fleet_threads_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("board.db");
    let clock = SimClock::new();
    let mut store = BoardStore::open(&path, clock.clone(), SimIds::new()).unwrap();
    seed(&mut store);
    let snapshot = ReadSnapshot::open(&path, None, slateyard_model::Clock::now(&*clock)).unwrap();
    assert!(snapshot.board().is_none());
    let projects: Vec<String> = snapshot
        .projects()
        .unwrap()
        .into_iter()
        .map(|board| board.name)
        .collect();
    assert_eq!(projects, vec![DEMO, WEB]);
    let threads = snapshot.fleet_threads(None, Some(10)).unwrap();
    assert_eq!(threads.len(), 2);
    assert_eq!(
        snapshot.thread(n(1)).unwrap_err().code(),
        ErrorCode::InvalidInput
    );
    let project =
        ReadSnapshot::open(&path, Some(WEB), slateyard_model::Clock::now(&*clock)).unwrap();
    assert_eq!(project.board().unwrap().name, WEB);
    assert_eq!(project.fleet_threads(None, None).unwrap().len(), 2);
}
