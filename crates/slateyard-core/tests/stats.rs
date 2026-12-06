//! Workspace statistics and the structured question and approval details of attention items.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::too_many_lines,
    reason = "test helpers outside #[test] functions should fail loudly, as clippy.toml allows in tests; scenario tests read top to bottom"
)]

mod support;

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use slateyard_core::{
    AddHook, AttentionKind, BoardStore, ClaimThread, CreateThread, InitBoard, PostCard,
    PublishScript, ReleaseLease,
};
use slateyard_model::{
    DEFAULT_LEASE_TTL_SECS, DEFAULT_STATS_DAYS, ErrorCode, LeaseProof, MAX_STATS_DAYS, RunnerKind,
    ScriptKind, ThreadNumber, WorkspaceStats,
};
use support::{SimClock, SimIds, ctx, memory_store};

const DEMO: &str = "demo";
const WEB: &str = "web";
const RUNNABLE: &str = "return function()\n\treturn { ok = true }\nend\n";
/// The simulated clock starts on this UTC day (`2026-09-21T10:13:20Z`).
const TODAY: &str = "2026-09-21";

fn n(value: u64) -> ThreadNumber {
    ThreadNumber::new(value).unwrap()
}

fn setup() -> (Arc<SimClock>, BoardStore) {
    let clock = SimClock::new();
    let mut store = memory_store(&clock, &SimIds::new());
    for (board, threads) in [(DEMO, 3), (WEB, 1)] {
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
        for index in 1..=threads {
            store
                .create_thread(
                    &ctx("human"),
                    &CreateThread {
                        board: board.into(),
                        channel: "general".into(),
                        title: format!("{board} {index}"),
                        labels: Vec::new(),
                        external_key: None,
                    },
                )
                .unwrap();
        }
    }
    (clock, store)
}

fn claim(store: &mut BoardStore, board: &str, actor: &str, thread: u64) -> LeaseProof {
    store
        .claim_thread(
            &ctx(actor),
            &ClaimThread {
                board: board.into(),
                thread: Some(n(thread)),
                runner: RunnerKind::None,
                ..ClaimThread::default()
            },
        )
        .unwrap()
        .proof
}

fn post(
    store: &mut BoardStore,
    board: &str,
    actor: &str,
    thread: u64,
    card_type: &str,
    data: Value,
) -> Result<(), ErrorCode> {
    store
        .post_card(
            &ctx(actor),
            &PostCard {
                board: board.into(),
                thread: n(thread),
                card_type: card_type.into(),
                data,
                proof: None,
            },
        )
        .map(drop)
        .map_err(|error| error.code())
}

fn complete(store: &mut BoardStore, board: &str, proof: LeaseProof) {
    let actor = proof.actor.clone();
    store
        .release_lease(
            &ctx(&actor),
            &ReleaseLease {
                board: board.into(),
                thread: proof.thread_number,
                proof,
                done: true,
                keep_session: false,
            },
        )
        .unwrap();
}

fn stats(store: &BoardStore, boards: &[&str], days: u32) -> WorkspaceStats {
    let boards: Vec<String> = boards.iter().map(|name| (*name).to_owned()).collect();
    store.workspace_stats(&boards, days).unwrap()
}

/// Demo: claude-1 completes #1 after 90 s and keeps #3; codex-2 lets #2 expire. Web: a
/// question and a reply on #1.
fn busy_workspace() -> (Arc<SimClock>, BoardStore) {
    let (clock, mut store) = setup();
    let first = claim(&mut store, DEMO, "claude-1", 1);
    store
        .post_card(
            &ctx("claude-1"),
            &PostCard {
                board: DEMO.into(),
                thread: n(1),
                card_type: "status".into(),
                data: json!({"state": "testing"}),
                proof: Some(first.clone()),
            },
        )
        .unwrap();
    clock.advance(Duration::from_secs(90));
    complete(&mut store, DEMO, first);
    claim(&mut store, DEMO, "codex-2", 2);
    clock.advance(Duration::from_secs(DEFAULT_LEASE_TTL_SECS));
    store.sweep_expired().unwrap();
    claim(&mut store, DEMO, "claude-1", 3);
    clock.advance(Duration::from_secs(1));
    post(
        &mut store,
        WEB,
        "codex-2",
        1,
        "question",
        json!({"text": "ship it?", "choices": ["yes", "no"]}),
    )
    .unwrap();
    post(
        &mut store,
        WEB,
        "human",
        1,
        "note",
        json!({"text": "yes", "to": "codex-2", "reaction": "approved"}),
    )
    .unwrap();
    (clock, store)
}

#[test]
fn workspace_stats_count_threads_cards_leases_actors_and_card_types() {
    let (_clock, store) = busy_workspace();
    let all = stats(&store, &[], 14);
    assert_eq!(all.days, 14);
    let totals = all.totals;
    assert_eq!(
        (
            totals.threads_open,
            totals.threads_done,
            totals.threads_cancelled
        ),
        (3, 1, 0)
    );
    assert_eq!(totals.cards_total, 3);
    assert_eq!(
        (
            totals.leases_active,
            totals.leases_completed,
            totals.leases_expired,
            totals.leases_released,
            totals.leases_invalidated
        ),
        (1, 1, 1, 0, 0)
    );
    assert_eq!(totals.hook_runs_succeeded, 0);
    assert_eq!(totals.scripts_published, 0);

    // The most recently active project comes first.
    let projects: Vec<&str> = all.projects.iter().map(|p| p.board.as_str()).collect();
    assert_eq!(projects, [WEB, DEMO]);
    let demo = &all.projects[1];
    assert_eq!(
        (
            demo.threads_open,
            demo.threads_done,
            demo.cards_total,
            demo.leases_active,
            demo.leases_completed,
            demo.leases_expired
        ),
        (2, 1, 1, 1, 1, 1)
    );
    assert!(demo.last_activity_ms < all.projects[0].last_activity_ms);

    // Ranked by completed leases plus posted cards, then by name.
    let actors: Vec<(&str, u64, u64, u64, u64)> = all
        .actors
        .iter()
        .map(|a| {
            (
                a.actor.as_str(),
                a.cards_posted,
                a.leases_claimed,
                a.leases_completed,
                a.leases_expired,
            )
        })
        .collect();
    assert_eq!(
        actors,
        [
            ("claude-1", 1, 2, 1, 0),
            ("codex-2", 1, 1, 0, 1),
            ("human", 1, 0, 0, 0),
        ]
    );
    // claude-1 closed one lease after 90 s; the open one does not count.
    assert_eq!(all.actors[0].avg_lease_secs, Some(90));
    assert_eq!(
        all.actors[1].avg_lease_secs,
        Some(DEFAULT_LEASE_TTL_SECS),
        "an expired lease counts until the sweep closed it"
    );
    assert_eq!(all.actors[2].avg_lease_secs, None);

    let types: Vec<(&str, u64)> = all
        .card_types
        .iter()
        .map(|t| (t.name.as_str(), t.count))
        .collect();
    assert_eq!(types, [("note", 1), ("question", 1), ("status", 1)]);
}

#[test]
fn workspace_stats_narrow_to_the_named_projects() {
    let (_clock, store) = busy_workspace();
    let web = stats(&store, &[WEB], 14);
    assert_eq!(web.projects.len(), 1);
    assert_eq!(web.projects[0].board, WEB);
    assert_eq!(web.totals.threads_open, 1);
    assert_eq!(web.totals.cards_total, 2);
    assert_eq!(web.totals.leases_completed, 0);
    let actors: Vec<&str> = web.actors.iter().map(|a| a.actor.as_str()).collect();
    assert_eq!(actors, ["codex-2", "human"]);
    assert!(web.actors[0].avg_lease_secs.is_none());

    let both = stats(&store, &[WEB, DEMO], 14);
    assert_eq!(both.totals, stats(&store, &[], 14).totals);
    let unknown = stats(&store, &["nope"], 14);
    assert!(unknown.projects.is_empty());
    assert_eq!(unknown.totals.cards_total, 0);
    assert_eq!(unknown.daily.len(), 14);
}

#[test]
fn daily_activity_is_zero_filled_oldest_first_and_days_are_clamped() {
    let (clock, mut store) = busy_workspace();
    let three = stats(&store, &[], 3);
    let dates: Vec<&str> = three.daily.iter().map(|d| d.date.as_str()).collect();
    assert_eq!(dates, ["2026-09-19", "2026-09-20", TODAY]);
    assert_eq!(three.daily[0].total(), 0);
    assert_eq!(three.daily[1].total(), 0);
    let today = &three.daily[2];
    assert_eq!(
        (
            today.threads_opened,
            today.cards_posted,
            today.leases_completed,
            today.automation_runs
        ),
        (4, 3, 1, 0)
    );

    clock.advance(Duration::from_hours(24));
    post(
        &mut store,
        DEMO,
        "human",
        2,
        "note",
        json!({"text": "next day"}),
    )
    .unwrap();
    let two = stats(&store, &[], 2);
    assert_eq!(two.daily[0].date, TODAY);
    assert_eq!(two.daily[0].cards_posted, 3);
    assert_eq!(two.daily[1].date, "2026-09-22");
    assert_eq!(two.daily[1].cards_posted, 1);
    assert_eq!(two.daily[1].threads_opened, 0);

    let default = stats(&store, &[], 0);
    assert_eq!(default.days, DEFAULT_STATS_DAYS);
    assert_eq!(default.daily.len(), 14);
    let clamped = stats(&store, &[], 500);
    assert_eq!(clamped.days, MAX_STATS_DAYS);
    assert_eq!(clamped.daily.len(), 90);
    assert_eq!(clamped.daily.last().unwrap().date, "2026-09-22");
}

fn publish_triage(store: &mut BoardStore) {
    let digest = {
        use sha2::{Digest as _, Sha256};
        use std::fmt::Write as _;
        Sha256::digest(RUNNABLE.as_bytes())
            .iter()
            .fold(String::new(), |mut hex, byte| {
                write!(hex, "{byte:02x}").unwrap();
                hex
            })
    };
    store
        .publish_script_revision(
            &ctx("agent-a"),
            &PublishScript {
                board: None,
                name: "triage".into(),
                kind: ScriptKind::Runnable,
                source: RUNNABLE.into(),
                digest,
                dependencies: Vec::new(),
            },
        )
        .unwrap();
}

#[test]
fn hook_runs_count_for_the_project_they_ran_on() {
    let (_clock, mut store) = setup();
    publish_triage(&mut store);
    let hook = store
        .add_hook(
            &ctx("operator"),
            &AddHook {
                board: None,
                name: "triage".into(),
                script_name: "triage".into(),
                event_kind: "card.posted".into(),
                ..AddHook::default()
            },
        )
        .unwrap();
    for (status, mutations) in [("succeeded", 2), ("succeeded", 1), ("failed", 0)] {
        post(
            &mut store,
            DEMO,
            "human",
            1,
            "note",
            json!({"text": "tick"}),
        )
        .unwrap();
        let seq = store.cursor().unwrap();
        store
            .record_hook_run(&hook.id, seq, status, None, mutations)
            .unwrap();
    }

    let demo = stats(&store, &[DEMO], 14);
    assert_eq!(demo.totals.hook_runs_succeeded, 2);
    assert_eq!(demo.totals.hook_runs_failed, 1);
    assert_eq!(demo.totals.automation_mutations_applied, 3);
    assert_eq!(demo.totals.hooks_active, 1);
    assert_eq!(demo.totals.scripts_published, 1);
    assert_eq!(demo.daily.last().unwrap().automation_runs, 3);
    assert_eq!(demo.top_scripts.len(), 1);
    let script = &demo.top_scripts[0];
    assert_eq!(
        (
            script.script_name.as_str(),
            script.runs_succeeded,
            script.runs_failed,
            script.mutations_applied
        ),
        ("triage", 2, 1, 3)
    );
    assert!(demo.actors.iter().all(|actor| actor.actor != "slateyard"));

    // The runs belong to demo; the workspace hook still applies to web.
    let web = stats(&store, &[WEB], 14);
    assert_eq!(web.totals.hook_runs_succeeded, 0);
    assert_eq!(web.totals.automation_mutations_applied, 0);
    assert!(web.top_scripts.is_empty());
    assert_eq!(web.totals.hooks_active, 1);
    assert_eq!(stats(&store, &[], 14).totals.hook_runs_succeeded, 2);
}

#[test]
fn questions_carry_their_asker_and_choices_into_attention() {
    let (_clock, mut store) = setup();
    post(
        &mut store,
        DEMO,
        "claude-1",
        1,
        "question",
        json!({
            "text": "Which port?",
            "to": "human",
            "context": "8080 is taken",
            "choices": ["8081", "9090"]
        }),
    )
    .unwrap();
    post(
        &mut store,
        DEMO,
        "claude-1",
        2,
        "question",
        json!({"text": "Plain question"}),
    )
    .unwrap();
    assert_eq!(
        post(
            &mut store,
            DEMO,
            "claude-1",
            3,
            "question",
            json!({"text": "bad", "choices": "8081"}),
        ),
        Err(ErrorCode::SchemaValidation)
    );

    let attention = store.status_snapshot(None).unwrap().attention;
    let questions: Vec<_> = attention
        .iter()
        .filter(|item| item.kind == AttentionKind::Question)
        .collect();
    assert_eq!(questions.len(), 2);
    assert_eq!(questions[0].actor.as_deref(), Some("claude-1"));
    assert_eq!(
        questions[0].choices,
        Some(vec!["8081".to_owned(), "9090".to_owned()])
    );
    assert_eq!(questions[1].choices, None);
    assert_eq!(questions[1].target_kind, None);

    // A reply with a reaction answers the question.
    post(
        &mut store,
        DEMO,
        "human",
        1,
        "note",
        json!({"text": "8081", "to": "claude-1", "reaction": "8081"}),
    )
    .unwrap();
    let remaining = store.status_snapshot(None).unwrap().attention;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].thread, Some(n(2)));
}

#[test]
fn pending_approvals_name_their_proposer_and_target() {
    let (_clock, mut store) = setup();
    publish_triage(&mut store);
    store
        .add_hook(
            &ctx("agent-a"),
            &AddHook {
                board: Some(DEMO.into()),
                name: "proposed".into(),
                script_name: "triage".into(),
                event_kind: "card.posted".into(),
                pending_approval: true,
                ..AddHook::default()
            },
        )
        .unwrap();
    let attention = store.status_snapshot(Some(DEMO)).unwrap().attention;
    assert_eq!(attention.len(), 1);
    let item = &attention[0];
    assert_eq!(item.kind, AttentionKind::ApprovalPending);
    assert_eq!(item.board.as_deref(), Some(DEMO));
    assert_eq!(item.actor.as_deref(), Some("agent-a"));
    assert_eq!(item.target_name.as_deref(), Some("proposed"));
    assert_eq!(item.target_kind.as_deref(), Some("hook"));
    assert_eq!(item.choices, None);
}
