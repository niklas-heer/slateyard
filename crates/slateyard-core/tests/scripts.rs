//! Script packages, hooks, atomic plan commits, and pinned read snapshots.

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

use serde_json::json;
use sha2::{Digest as _, Sha256};
use slateyard_core::{
    AddHook, ApplyScriptPlan, AttentionKind, BoardStore, CausalAncestry, ClaimThread, CreateThread,
    EventQuery, HookTrigger, InitBoard, PostCard, PublishScript, ReadSnapshot, ThreadFilter,
};
use slateyard_model::{
    AttemptDisposition, ErrorCode, EventSeq, Hook, LeaseProof, LockedDependency, ProposedMutation,
    RunnerKind, ScriptKind, ScriptRevision, ThreadNumber,
};
use support::{SimClock, SimIds, ctx, ctx_req, memory_store};

const BOARD: &str = "demo";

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
    store
        .init_board(
            &ctx("human"),
            &InitBoard {
                name: BOARD.into(),
                repo_root: None,
                git_common_dir: None,
                default_channel: None,
            },
        )
        .unwrap();
    for title in ["first", "second"] {
        store
            .create_thread(
                &ctx("human"),
                &CreateThread {
                    board: BOARD.into(),
                    channel: "general".into(),
                    title: title.into(),
                    labels: Vec::new(),
                    external_key: None,
                },
            )
            .unwrap();
    }
}

fn setup() -> BoardStore {
    let mut store = memory_store(&SimClock::new(), &SimIds::new());
    seed(&mut store);
    store
}

fn publish(
    store: &mut BoardStore,
    name: &str,
    kind: ScriptKind,
    source: &str,
    dependencies: Vec<LockedDependency>,
) -> Result<ScriptRevision, ErrorCode> {
    store
        .publish_script_revision(
            &ctx("agent-a"),
            &PublishScript {
                board: None,
                name: name.into(),
                kind,
                source: source.into(),
                digest: digest(source),
                dependencies,
            },
        )
        .map_err(|error| error.code())
}

fn locked(revision: &ScriptRevision) -> LockedDependency {
    LockedDependency {
        name: revision.name.clone(),
        revision: revision.revision,
        digest: revision.digest.clone(),
        revision_id: Some(revision.id.clone()),
    }
}

fn claim(store: &mut BoardStore, actor: &str, thread: u64) -> LeaseProof {
    store
        .claim_thread(
            &ctx(actor),
            &ClaimThread {
                board: BOARD.into(),
                thread: Some(n(thread)),
                runner: RunnerKind::None,
                ..ClaimThread::default()
            },
        )
        .unwrap()
        .proof
}

fn plan(
    script: &ScriptRevision,
    proof: Option<LeaseProof>,
    mutations: Vec<ProposedMutation>,
) -> ApplyScriptPlan {
    ApplyScriptPlan {
        board: BOARD.into(),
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

fn post(thread: u64, card_type: &str, data: serde_json::Value) -> ProposedMutation {
    ProposedMutation::PostCard {
        thread: n(thread),
        card_type: card_type.into(),
        data,
    }
}

fn card_types(store: &BoardStore, thread: u64) -> Vec<String> {
    store
        .get_thread(BOARD, n(thread))
        .unwrap()
        .cards
        .into_iter()
        .map(|card| card.card_type)
        .collect()
}

fn runnable(store: &mut BoardStore) -> ScriptRevision {
    publish(
        store,
        "review.handoff",
        ScriptKind::Runnable,
        "return function() end\n",
        Vec::new(),
    )
    .unwrap()
}

#[test]
fn publish_numbers_revisions_and_locks_only_published_libraries() {
    let mut store = setup();
    let v1 = publish(
        &mut store,
        "lib.cards",
        ScriptKind::Library,
        "return {}\n",
        Vec::new(),
    )
    .unwrap();
    let v2 = publish(
        &mut store,
        "lib.cards",
        ScriptKind::Library,
        "return { v = 2 }\n",
        Vec::new(),
    )
    .unwrap();
    assert_eq!((v1.revision, v2.revision), (1, 2));
    assert_eq!(v2.author, "agent-a");

    let entry = publish(
        &mut store,
        "review.handoff",
        ScriptKind::Runnable,
        "return function() end\n",
        vec![locked(&v1)],
    )
    .unwrap();
    assert_eq!(entry.dependencies, vec![locked(&v1)]);

    let mut tampered = locked(&v2);
    tampered.digest = digest("something else");
    assert_eq!(
        publish(
            &mut store,
            "review.other",
            ScriptKind::Runnable,
            "return function() end\n",
            vec![tampered],
        ),
        Err(ErrorCode::InvalidInput)
    );
    // Runnables cannot be required, unknown packages cannot be locked, and a package keeps
    // its kind.
    assert_eq!(
        publish(
            &mut store,
            "review.other",
            ScriptKind::Runnable,
            "return function() end\n",
            vec![locked(&entry)],
        ),
        Err(ErrorCode::InvalidInput)
    );
    let mut missing = locked(&v1);
    missing.name = "lib.missing".into();
    missing.revision_id = None;
    assert_eq!(
        publish(
            &mut store,
            "review.other",
            ScriptKind::Runnable,
            "return function() end\n",
            vec![missing],
        ),
        Err(ErrorCode::NotFound)
    );
    assert_eq!(
        publish(
            &mut store,
            "lib.cards",
            ScriptKind::Runnable,
            "return function() end\n",
            Vec::new(),
        ),
        Err(ErrorCode::InvalidInput)
    );
    let wrong_digest = store.publish_script_revision(
        &ctx("agent-a"),
        &PublishScript {
            board: None,
            name: "lib.bad".into(),
            kind: ScriptKind::Library,
            source: "return {}\n".into(),
            digest: digest("return nil\n"),
            dependencies: Vec::new(),
        },
    );
    assert_eq!(wrong_digest.unwrap_err().code(), ErrorCode::InvalidInput);

    let scripts = store.list_scripts(Some(BOARD)).unwrap();
    let names: Vec<(&str, u32)> = scripts
        .iter()
        .map(|package| (package.name.as_str(), package.latest_revision))
        .collect();
    assert_eq!(names, vec![("lib.cards", 2), ("review.handoff", 1)]);
    let latest = store
        .get_script_revision(Some(BOARD), "lib.cards", None)
        .unwrap();
    assert_eq!(latest.revision, v2);
    let first = store
        .get_script_revision(Some(BOARD), "lib.cards", Some(1))
        .unwrap();
    assert_eq!(first.revision, v1);
    assert_eq!(
        store
            .get_script_revision(Some(BOARD), "lib.cards", Some(3))
            .unwrap_err()
            .code(),
        ErrorCode::NotFound
    );

    // A run loads the exact locked library revision, not the latest one.
    let bundle = store
        .load_script_bundle(Some(BOARD), "review.handoff", None)
        .unwrap();
    assert_eq!(bundle.libraries, vec![v1]);
    let latest_revisions = store.latest_script_revisions(Some(BOARD)).unwrap();
    assert_eq!(latest_revisions.len(), 2);

    let published = store
        .list_events_since(&EventQuery {
            kinds: vec!["script.published".into()],
            ..EventQuery::default()
        })
        .unwrap();
    assert_eq!(published.len(), 3);
}

#[test]
fn a_plan_commits_every_mutation_or_none() {
    let mut store = setup();
    let script = runnable(&mut store);
    let proof = claim(&mut store, "agent-a", 1);
    store
        .post_card(
            &ctx("agent-a"),
            &PostCard {
                board: BOARD.into(),
                thread: n(1),
                card_type: "result".into(),
                data: json!({ "commit": "abc", "tests_failed": 0 }),
                proof: Some(proof.clone()),
            },
        )
        .unwrap();

    // The second mutation names a missing thread, so the note must not survive.
    let before = store.cursor().unwrap();
    let failed = store.apply_script_plan(
        &ctx("agent-a"),
        &plan(
            &script,
            Some(proof.clone()),
            vec![
                post(1, "note", json!({ "text": "half done" })),
                ProposedMutation::AddLabel {
                    thread: n(99),
                    label: "needs-review".into(),
                },
            ],
        ),
    );
    assert_eq!(failed.unwrap_err().code(), ErrorCode::NotFound);
    assert_eq!(store.cursor().unwrap(), before);
    assert_eq!(card_types(&store, 1), vec!["result"]);

    // An invalid card later in the plan rolls back earlier valid ones as well.
    let invalid = store.apply_script_plan(
        &ctx("agent-a"),
        &plan(
            &script,
            Some(proof.clone()),
            vec![
                post(1, "note", json!({ "text": "fine" })),
                post(1, "handoff", json!({ "summary": "" })),
            ],
        ),
    );
    assert_eq!(invalid.unwrap_err().code(), ErrorCode::SchemaValidation);
    assert_eq!(card_types(&store, 1), vec!["result"]);

    // A full handoff commits together and releases the lease.
    let applied = store
        .apply_script_plan(
            &ctx("agent-a"),
            &plan(
                &script,
                Some(proof.clone()),
                vec![
                    post(1, "handoff", json!({ "summary": "ready" })),
                    ProposedMutation::AddLabel {
                        thread: n(1),
                        label: "needs-review".into(),
                    },
                    ProposedMutation::ReleaseLease {
                        thread: n(1),
                        done: false,
                        keep_session: true,
                    },
                ],
            ),
        )
        .unwrap();
    assert_eq!(applied.cards.len(), 1);
    assert_eq!(applied.cards[0].attempt_id, Some(proof.attempt_id.clone()));
    assert_eq!(
        applied.released[0].disposition,
        AttemptDisposition::Released
    );
    let detail = store.get_thread(BOARD, n(1)).unwrap();
    assert!(detail.thread.active_lease.is_none());
    assert_eq!(detail.thread.labels, vec!["needs-review"]);
    assert_eq!(card_types(&store, 1), vec!["result", "handoff"]);

    // Every event of the plan carries the run's causal ID.
    let events = store
        .list_events_since(&EventQuery {
            since: Some(before),
            ..EventQuery::default()
        })
        .unwrap();
    assert!(!events.is_empty());
    assert!(
        events
            .iter()
            .all(|event| event.causal_id.as_deref() == Some(applied.causal_id.as_str())),
        "{events:?}"
    );

    // The released proof can no longer guard anything.
    let stale = store.apply_script_plan(
        &ctx("agent-a"),
        &plan(
            &script,
            Some(proof),
            vec![post(1, "status", json!({ "state": "late" }))],
        ),
    );
    assert_eq!(stale.unwrap_err().code(), ErrorCode::LeaseStale);
}

#[test]
fn progress_cards_and_lease_mutations_need_the_callers_proof_for_that_thread() {
    let mut store = setup();
    let script = runnable(&mut store);
    let proof = claim(&mut store, "agent-a", 1);
    let cases = [
        // The proof guards thread 1, not 2.
        (
            Some(proof.clone()),
            post(2, "status", json!({ "state": "busy" })),
        ),
        (
            Some(proof.clone()),
            ProposedMutation::RenewLease {
                thread: n(2),
                ttl_secs: None,
            },
        ),
        // No proof at all.
        (
            None,
            ProposedMutation::ReleaseLease {
                thread: n(1),
                done: false,
                keep_session: false,
            },
        ),
    ];
    for (proof, mutation) in cases {
        let error = store
            .apply_script_plan(&ctx("agent-a"), &plan(&script, proof, vec![mutation]))
            .unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidInput, "{error}");
    }
    // Renewing with the proof works and leaves the lease live.
    store
        .apply_script_plan(
            &ctx("agent-a"),
            &plan(
                &script,
                Some(proof),
                vec![ProposedMutation::RenewLease {
                    thread: n(1),
                    ttl_secs: Some(600),
                }],
            ),
        )
        .unwrap();
    let lease = store
        .get_thread(BOARD, n(1))
        .unwrap()
        .thread
        .active_lease
        .unwrap();
    assert_eq!(lease.remaining_ms, 600_000);
}

fn add_hook(store: &mut BoardStore, name: &str, event_kind: &str) -> Hook {
    store
        .add_hook(
            &ctx("operator"),
            &AddHook {
                board: Some(BOARD.into()),
                name: name.into(),
                script_name: "review.handoff".into(),
                script_revision: None,
                event_kind: event_kind.into(),
                channel_filter: None,
                ..AddHook::default()
            },
        )
        .unwrap()
}

fn hook_plan(
    script: &ScriptRevision,
    hook: &Hook,
    event_seq: EventSeq,
    mutations: Vec<ProposedMutation>,
) -> ApplyScriptPlan {
    ApplyScriptPlan {
        hook: Some(HookTrigger {
            hook_id: hook.id.clone(),
            event_seq,
            ancestry: CausalAncestry::default(),
        }),
        ..plan(script, None, mutations)
    }
}

#[test]
fn hooks_are_pinned_non_holders_that_run_once_per_event() {
    let mut store = setup();
    let script = runnable(&mut store);
    let hook = add_hook(&mut store, "echo", "card.posted");
    assert_eq!(hook.approved_by, "operator");
    assert_eq!(
        (hook.script_revision, hook.script_digest.as_str()),
        (1, script.digest.as_str())
    );
    let claimed = claim(&mut store, "agent-a", 1);
    let posted = store
        .post_card(
            &ctx("human"),
            &PostCard {
                board: BOARD.into(),
                thread: n(1),
                card_type: "note".into(),
                data: json!({ "text": "hello" }),
                proof: None,
            },
        )
        .unwrap();
    let trigger = store
        .list_events_since(&EventQuery {
            kinds: vec!["card.posted".into()],
            ..EventQuery::default()
        })
        .unwrap()
        .into_iter()
        .find(|event| event.entity_id == posted.card.id.as_str())
        .unwrap();
    let matching = store
        .list_matching_hooks(
            trigger.board_id.as_ref().unwrap(),
            "card.posted",
            Some("general"),
            trigger.seq,
            &json!({}),
        )
        .unwrap();
    assert_eq!(matching, vec![hook.clone()]);

    // Hooks never carry a proof: progress cards and lease mutations are rejected, even when
    // a caller proof is attached.
    let mut progress = hook_plan(
        &script,
        &hook,
        trigger.seq,
        vec![post(1, "status", json!({ "state": "x" }))],
    );
    progress.proof = Some(claimed);
    assert_eq!(
        store
            .apply_script_plan(&ctx("hook:echo"), &progress)
            .unwrap_err()
            .code(),
        ErrorCode::InvalidInput
    );
    let renew = hook_plan(
        &script,
        &hook,
        trigger.seq,
        vec![ProposedMutation::RenewLease {
            thread: n(1),
            ttl_secs: None,
        }],
    );
    assert_eq!(
        store
            .apply_script_plan(&ctx("hook:echo"), &renew)
            .unwrap_err()
            .code(),
        ErrorCode::InvalidInput
    );

    let lease_before = store
        .get_thread(BOARD, n(1))
        .unwrap()
        .thread
        .active_lease
        .unwrap();
    let note = hook_plan(
        &script,
        &hook,
        trigger.seq,
        vec![post(1, "note", json!({ "text": "seen" }))],
    );
    let applied = store.apply_script_plan(&ctx("hook:echo"), &note).unwrap();
    let run = applied.hook_run.clone().unwrap();
    assert_eq!(
        (run.status.as_str(), run.mutations_applied, run.event_seq),
        ("succeeded", 1, trigger.seq)
    );
    assert_eq!(applied.cards[0].attempt_id, None);
    // The hook's post did not renew the holder's lease.
    let lease_after = store
        .get_thread(BOARD, n(1))
        .unwrap()
        .thread
        .active_lease
        .unwrap();
    assert_eq!(lease_after.expires_at_ms, lease_before.expires_at_ms);

    // A second run for the same event is refused and changes nothing.
    let again = store.apply_script_plan(&ctx("hook:echo"), &note);
    assert_eq!(again.unwrap_err().code(), ErrorCode::AlreadyExists);
    assert!(store.hook_run_recorded(&hook.id, trigger.seq).unwrap());
    assert_eq!(card_types(&store, 1), vec!["note", "note"]);

    // Events the hook caused carry its ancestry, including `hook.ran`.
    let caused = store.hook_events_since(trigger.seq, 100).unwrap();
    let kinds: Vec<&str> = caused.iter().map(|item| item.event.kind.as_str()).collect();
    assert_eq!(kinds, vec!["card.posted", "hook.ran"]);
    for item in &caused {
        assert_eq!(item.ancestry.depth, 1);
        assert_eq!(item.ancestry.hooks, vec![hook.id.clone()]);
        assert_eq!(item.event.causal_id.as_deref(), Some(run.id.as_str()));
    }

    // A failed run is recorded once and needs attention until the hook succeeds again.
    let other = store
        .post_card(
            &ctx("human"),
            &PostCard {
                board: BOARD.into(),
                thread: n(2),
                card_type: "note".into(),
                data: json!({ "text": "again" }),
                proof: None,
            },
        )
        .unwrap();
    let second = store
        .list_events_since(&EventQuery {
            kinds: vec!["card.posted".into()],
            ..EventQuery::default()
        })
        .unwrap()
        .into_iter()
        .find(|event| event.entity_id == other.card.id.as_str())
        .unwrap();
    store
        .record_hook_run(&hook.id, second.seq, "failed", Some("boom"), 0)
        .unwrap();
    assert_eq!(
        store
            .record_hook_run(&hook.id, second.seq, "failed", Some("boom"), 0)
            .unwrap_err()
            .code(),
        ErrorCode::AlreadyExists
    );
    let status = store.status_snapshot(Some(BOARD)).unwrap();
    let failed: Vec<_> = status
        .attention
        .iter()
        .filter(|item| item.kind == AttentionKind::HookFailed)
        .collect();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].thread, Some(n(2)));
    assert!(failed[0].summary.contains("boom"), "{}", failed[0].summary);

    let listed = store.list_hooks(Some(BOARD)).unwrap();
    // The failed run counts towards the circuit breaker.
    assert_eq!(
        listed.hooks,
        vec![Hook {
            consecutive_failures: 1,
            ..hook.clone()
        }]
    );
    let statuses: Vec<&str> = listed
        .recent_runs
        .iter()
        .map(|run| run.status.as_str())
        .collect();
    assert_eq!(statuses, vec!["failed", "succeeded"]);

    // Removing the hook clears its attention item and stops it matching.
    let removed = store
        .remove_hook(&ctx("operator"), Some(BOARD), "echo")
        .unwrap();
    assert!(!removed.enabled);
    assert!(
        store
            .list_matching_hooks(
                trigger.board_id.as_ref().unwrap(),
                "card.posted",
                Some("general"),
                trigger.seq,
                &json!({})
            )
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .status_snapshot(Some(BOARD))
            .unwrap()
            .attention
            .iter()
            .all(|item| item.kind != AttentionKind::HookFailed)
    );
    assert_eq!(
        store
            .apply_script_plan(
                &ctx("hook:echo"),
                &hook_plan(&script, &hook, second.seq, Vec::new())
            )
            .unwrap_err()
            .code(),
        ErrorCode::NotFound
    );
}

#[test]
fn hook_names_kinds_and_channels_are_checked() {
    let mut store = setup();
    runnable(&mut store);
    publish(
        &mut store,
        "lib.cards",
        ScriptKind::Library,
        "return {}\n",
        Vec::new(),
    )
    .unwrap();
    add_hook(&mut store, "echo", "card.posted");
    let mut input = AddHook {
        board: Some(BOARD.into()),
        name: "echo".into(),
        script_name: "review.handoff".into(),
        script_revision: None,
        event_kind: "card.posted".into(),
        channel_filter: None,
        ..AddHook::default()
    };
    let code = |store: &mut BoardStore, input: &AddHook| {
        store.add_hook(&ctx("operator"), input).unwrap_err().code()
    };
    assert_eq!(code(&mut store, &input), ErrorCode::AlreadyExists);
    input.name = "library".into();
    input.script_name = "lib.cards".into();
    assert_eq!(code(&mut store, &input), ErrorCode::InvalidInput);
    input.script_name = "review.handoff".into();
    input.script_revision = Some(9);
    assert_eq!(code(&mut store, &input), ErrorCode::NotFound);
    input.script_revision = None;
    input.channel_filter = Some("missing".into());
    assert_eq!(code(&mut store, &input), ErrorCode::NotFound);
    input.channel_filter = Some("general".into());
    store.add_hook(&ctx("operator"), &input).unwrap();

    // A removed hook's name can be reused.
    store
        .remove_hook(&ctx("operator"), Some(BOARD), "echo")
        .unwrap();
    add_hook(&mut store, "echo", "lease.expired");
    assert_eq!(
        store
            .remove_hook(&ctx("operator"), Some(BOARD), "nope")
            .unwrap_err()
            .code(),
        ErrorCode::NotFound
    );
}

#[test]
fn the_hook_cursor_only_moves_forward() {
    let mut store = setup();
    let start = store.hook_cursor().unwrap();
    assert_eq!(start, EventSeq::new(0));
    let latest = store.cursor().unwrap();
    store.advance_hook_cursor(latest).unwrap();
    store.advance_hook_cursor(EventSeq::new(1)).unwrap();
    assert_eq!(store.hook_cursor().unwrap(), latest);
    assert!(store.hook_events_since(latest, 10).unwrap().is_empty());
    assert_eq!(
        store
            .hook_events_since(EventSeq::new(0), 10)
            .unwrap()
            .first()
            .map(|item| item.ancestry.depth),
        Some(0)
    );
}

#[test]
fn idempotent_plans_return_the_first_outcome() {
    let mut store = setup();
    let script = runnable(&mut store);
    let input = plan(
        &script,
        None,
        vec![post(1, "note", json!({ "text": "once" }))],
    );
    let first = store
        .apply_script_plan(&ctx_req("agent-a", "run-1"), &input)
        .unwrap();
    // A retry re-ran the script and got a different plan; the saved outcome still wins.
    let mut retry = input.clone();
    retry.mutations = vec![post(1, "note", json!({ "text": "twice" }))];
    let second = store
        .apply_script_plan(&ctx_req("agent-a", "run-1"), &retry)
        .unwrap();
    assert_eq!(first, second);
    assert_eq!(card_types(&store, 1), vec!["note"]);
}

#[test]
fn read_snapshots_stay_pinned_while_the_writer_moves_on() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("board.db");
    let clock = SimClock::new();
    let ids: Arc<SimIds> = SimIds::new();
    let mut store = BoardStore::open(&path, clock.clone(), ids).unwrap();
    seed(&mut store);
    let snapshot =
        ReadSnapshot::open(&path, Some(BOARD), slateyard_model::Clock::now(&*clock)).unwrap();
    let pinned = snapshot.cursor();
    assert_eq!(pinned, store.cursor().unwrap());

    store
        .post_card(
            &ctx("human"),
            &PostCard {
                board: BOARD.into(),
                thread: n(1),
                card_type: "note".into(),
                data: json!({ "text": "after the snapshot" }),
                proof: None,
            },
        )
        .unwrap();
    assert!(store.cursor().unwrap() > pinned);
    assert!(snapshot.cards(n(1), None, false, None).unwrap().is_empty());
    assert_eq!(snapshot.cursor(), pinned);
    assert_eq!(snapshot.threads(&ThreadFilter::default()).unwrap().len(), 2);
    assert!(snapshot.thread(n(7)).unwrap().is_none());
    assert_eq!(
        snapshot.cards(n(7), None, false, None).unwrap_err().code(),
        ErrorCode::NotFound
    );
    assert_eq!(snapshot.card_schema("note").unwrap().revision, 1);
    drop(snapshot);

    let fresh =
        ReadSnapshot::open(&path, Some(BOARD), slateyard_model::Clock::now(&*clock)).unwrap();
    let cards = fresh.cards(n(1), Some("note"), true, Some(1)).unwrap();
    assert_eq!(cards.len(), 1);
    assert_eq!(
        ReadSnapshot::open(&path, Some("missing"), slateyard_model::Clock::now(&*clock))
            .unwrap_err()
            .code(),
        ErrorCode::NotFound
    );
}

fn post_note(store: &mut BoardStore, thread: u64, text: &str) {
    store
        .post_card(
            &ctx("human"),
            &PostCard {
                board: BOARD.into(),
                thread: n(thread),
                card_type: "note".into(),
                data: json!({ "text": text }),
                proof: None,
            },
        )
        .unwrap();
}

#[test]
fn a_plan_that_read_a_stale_board_is_rejected_at_commit() {
    let mut store = setup();
    let script = runnable(&mut store);
    // Two runs read the same snapshot, both saw no card, and both propose to post one.
    let snapshot_seq = store.cursor().unwrap();
    let first = ApplyScriptPlan {
        expected_board_seq: Some(snapshot_seq),
        ..plan(
            &script,
            None,
            vec![post(1, "note", json!({ "text": "only once" }))],
        )
    };
    let second = first.clone();
    store.apply_script_plan(&ctx("agent-a"), &first).unwrap();
    let conflict = store
        .apply_script_plan(&ctx("agent-b"), &second)
        .unwrap_err();
    assert_eq!(conflict.code(), ErrorCode::RequestConflict);
    assert!(
        conflict
            .to_string()
            .contains("board changed while script ran"),
        "{conflict}"
    );
    assert_eq!(card_types(&store, 1), vec!["note"]);

    // A plan without mutations commits nothing, so a stale snapshot does not matter.
    let read_only = ApplyScriptPlan {
        expected_board_seq: Some(snapshot_seq),
        ..plan(&script, None, Vec::new())
    };
    store
        .apply_script_plan(&ctx("agent-b"), &read_only)
        .unwrap();

    // Re-reading the board (a fresh cursor) lets the retry through.
    let retry = ApplyScriptPlan {
        expected_board_seq: Some(store.cursor().unwrap()),
        ..second
    };
    store.apply_script_plan(&ctx("agent-b"), &retry).unwrap();
    assert_eq!(card_types(&store, 1), vec!["note", "note"]);
}

#[test]
fn a_script_run_receipt_is_found_before_the_script_runs_again() {
    let mut store = setup();
    let script = runnable(&mut store);
    let input = plan(&script, None, vec![post(1, "note", json!({ "text": "x" }))]);
    let key = ApplyScriptPlan {
        board: input.board.clone(),
        script_name: input.script_name.clone(),
        requested_revision: input.requested_revision,
        args: input.args.clone(),
        proof: None,
        ..ApplyScriptPlan::default()
    };
    assert_eq!(
        store
            .script_run_receipt(&ctx_req("agent-a", "run-1"), &key)
            .unwrap(),
        None
    );
    // No request ID means no receipt.
    assert_eq!(
        store.script_run_receipt(&ctx("agent-a"), &key).unwrap(),
        None
    );
    let applied = store
        .apply_script_plan(&ctx_req("agent-a", "run-1"), &input)
        .unwrap();
    assert_eq!(
        store
            .script_run_receipt(&ctx_req("agent-a", "run-1"), &key)
            .unwrap(),
        Some(applied)
    );
    let other_args = ApplyScriptPlan {
        args: json!({ "different": true }),
        ..key.clone()
    };
    assert_eq!(
        store
            .script_run_receipt(&ctx_req("agent-a", "run-1"), &other_args)
            .unwrap_err()
            .code(),
        ErrorCode::RequestConflict
    );
    // Receipts belong to one actor.
    assert_eq!(
        store
            .script_run_receipt(&ctx_req("agent-b", "run-1"), &key)
            .unwrap(),
        None
    );
}

#[test]
fn an_identical_publish_retry_ignores_newly_resolved_dependencies() {
    let mut store = setup();
    let lib_v1 = publish(
        &mut store,
        "lib.util",
        ScriptKind::Library,
        "return {}\n",
        Vec::new(),
    )
    .unwrap();
    let source = "local util = require(\"lib.util\")\n\nreturn function()\n\treturn util\nend\n";
    let request = |dependencies| PublishScript {
        board: None,
        name: "app.main".into(),
        kind: ScriptKind::Runnable,
        source: source.into(),
        digest: digest(source),
        dependencies,
    };
    let first = store
        .publish_script_revision(
            &ctx_req("agent-a", "pub-1"),
            &request(vec![locked(&lib_v1)]),
        )
        .unwrap();
    // The library moves on; a retry of the same publish resolves the newer revision.
    let lib_v2 = publish(
        &mut store,
        "lib.util",
        ScriptKind::Library,
        "return { v = 2 }\n",
        Vec::new(),
    )
    .unwrap();
    let retry = request(vec![locked(&lib_v2)]);
    assert_eq!(
        store
            .publish_receipt(&ctx_req("agent-a", "pub-1"), &retry)
            .unwrap(),
        Some(first.clone())
    );
    let second = store
        .publish_script_revision(&ctx_req("agent-a", "pub-1"), &retry)
        .unwrap();
    assert_eq!(second, first);
    assert_eq!(second.dependencies, vec![locked(&lib_v1)]);
    // Changing the source under the same request ID is still a conflict.
    let changed = "return function() end\n";
    let conflict = store
        .publish_script_revision(
            &ctx_req("agent-a", "pub-1"),
            &PublishScript {
                source: changed.into(),
                digest: digest(changed),
                dependencies: Vec::new(),
                ..request(Vec::new())
            },
        )
        .unwrap_err();
    assert_eq!(conflict.code(), ErrorCode::RequestConflict);
}

#[test]
fn published_bundles_are_capped_in_total_source_size() {
    let mut store = setup();
    // Each library stays under the per-source limit, but together they exceed the bundle cap.
    let chunk = slateyard_core::MAX_BUNDLE_SOURCE_BYTES / 16;
    let mut locks = Vec::new();
    for index in 0..17 {
        let source = format!("return \"{}\"\n", "x".repeat(chunk.saturating_sub(16)));
        let library = publish(
            &mut store,
            &format!("lib.big{index:02}"),
            ScriptKind::Library,
            &source,
            Vec::new(),
        )
        .unwrap();
        locks.push(locked(&library));
    }
    let entry = "return function() end\n";
    assert_eq!(
        publish(
            &mut store,
            "app.huge",
            ScriptKind::Runnable,
            entry,
            locks.clone()
        ),
        Err(ErrorCode::InvalidInput)
    );
    locks.truncate(15);
    assert!(
        publish(&mut store, "app.huge", ScriptKind::Runnable, entry, locks).is_ok(),
        "a bundle under the cap publishes"
    );
}

#[test]
fn a_new_hook_never_matches_events_from_before_its_approval() {
    let mut store = setup();
    runnable(&mut store);
    post_note(&mut store, 1, "before the hook");
    let before = store.cursor().unwrap();
    let hook = add_hook(&mut store, "late", "card.posted");
    let board_id = store
        .list_events_since(&EventQuery::default())
        .unwrap()
        .remove(0)
        .board_id
        .unwrap();
    // A dispatcher backlog still holding the older event must not run the new hook on it.
    assert!(
        store
            .list_matching_hooks(
                &board_id,
                "card.posted",
                Some("general"),
                before,
                &json!({})
            )
            .unwrap()
            .is_empty()
    );
    post_note(&mut store, 1, "after the hook");
    let after = store.cursor().unwrap();
    assert_eq!(
        store
            .list_matching_hooks(&board_id, "card.posted", Some("general"), after, &json!({}))
            .unwrap(),
        vec![hook]
    );
}

#[test]
fn snapshot_card_queries_filter_order_and_limit_in_sql() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("board.db");
    let clock = SimClock::new();
    let mut store = BoardStore::open(&path, clock.clone(), SimIds::new()).unwrap();
    seed(&mut store);
    for text in ["n1", "n2", "n3"] {
        post_note(&mut store, 1, text);
        store
            .post_card(
                &ctx("human"),
                &PostCard {
                    board: BOARD.into(),
                    thread: n(1),
                    card_type: "question".into(),
                    data: json!({ "text": format!("q-{text}") }),
                    proof: None,
                },
            )
            .unwrap();
    }
    let snapshot =
        ReadSnapshot::open(&path, Some(BOARD), slateyard_model::Clock::now(&*clock)).unwrap();
    let texts = |cards: Vec<slateyard_model::Card>| -> Vec<String> {
        cards
            .into_iter()
            .map(|card| {
                card.data
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .unwrap()
                    .to_owned()
            })
            .collect()
    };
    assert_eq!(
        texts(snapshot.cards(n(1), Some("note"), true, Some(1)).unwrap()),
        ["n3"]
    );
    assert_eq!(
        texts(snapshot.cards(n(1), Some("note"), false, Some(2)).unwrap()),
        ["n1", "n2"]
    );
    assert_eq!(
        texts(snapshot.cards(n(1), Some("question"), true, None).unwrap()),
        ["q-n3", "q-n2", "q-n1"]
    );
    assert_eq!(snapshot.cards(n(1), None, false, None).unwrap().len(), 6);
    assert!(
        snapshot
            .cards(n(1), Some("note"), true, Some(0))
            .unwrap()
            .is_empty()
    );
    assert!(
        snapshot
            .cards(n(1), Some("missing"), true, Some(5))
            .unwrap()
            .is_empty()
    );
}
