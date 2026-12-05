//! Latchrun aliases, lease-gated admission, and secret-free completion records.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::too_many_lines,
    reason = "test helpers outside #[test] functions should fail loudly, as clippy.toml allows in tests; scenario tests read top to bottom"
)]

mod support;

use std::time::Duration;

use serde_json::json;
use slateyard_core::{
    AddLatchrunAlias, AdmitLatchrunExec, AttentionKind, BoardStore, ClaimThread,
    CompleteLatchrunExec, CreateThread, InitBoard, LatchrunCompletion, PostCard,
};
use slateyard_model::{EffectKind, EffectStatus, ErrorCode, LeaseProof, RunnerKind, ThreadNumber};
use support::{SimClock, SimIds, ctx, memory_store};

const BOARD: &str = "demo";
const SECRET_ARG: &str = "--token=hunter2";

fn n(value: u64) -> ThreadNumber {
    ThreadNumber::new(value).unwrap()
}

fn setup(clock: &std::sync::Arc<SimClock>) -> BoardStore {
    let mut store = memory_store(clock, &SimIds::new());
    store
        .init_board(
            &ctx("human"),
            &InitBoard {
                name: BOARD.into(),
                repo_root: Some("/repo".into()),
                git_common_dir: Some("/repo/.git".into()),
                default_channel: None,
            },
        )
        .unwrap();
    store
        .create_thread(
            &ctx("human"),
            &CreateThread {
                board: BOARD.into(),
                channel: "general".into(),
                title: "deploy".into(),
                labels: Vec::new(),
                external_key: None,
            },
        )
        .unwrap();
    store
}

fn alias(name: &str) -> AddLatchrunAlias {
    AddLatchrunAlias {
        board: BOARD.into(),
        name: name.into(),
        session: "deploy-creds".into(),
        argv: vec!["/usr/bin/deploy".into(), SECRET_ARG.into()],
        worktree_root_prefix: None,
    }
}

fn claim(store: &mut BoardStore, actor: &str) -> LeaseProof {
    store
        .claim_thread(
            &ctx(actor),
            &ClaimThread {
                board: BOARD.into(),
                thread: Some(n(1)),
                ttl_secs: Some(120),
                runner: RunnerKind::None,
                ..ClaimThread::default()
            },
        )
        .unwrap()
        .proof
}

fn admit(
    store: &mut BoardStore,
    actor: &str,
    proof: &LeaseProof,
) -> Result<slateyard_core::LatchrunAdmission, ErrorCode> {
    store
        .admit_latchrun_exec(
            &ctx(actor),
            &AdmitLatchrunExec {
                board: BOARD.into(),
                thread: n(1),
                alias: "deploy".into(),
                proof: proof.clone(),
            },
        )
        .map_err(|error| error.code())
}

#[test]
fn aliases_are_validated_listed_and_removed() {
    let clock = SimClock::new();
    let mut store = setup(&clock);
    let added = store
        .add_latchrun_alias(&ctx("operator"), &alias("deploy"))
        .unwrap();
    assert_eq!(added.approved_by, "operator");
    assert_eq!(added.repo_common_dir.as_deref(), Some("/repo/.git"));
    assert_eq!(
        store
            .add_latchrun_alias(&ctx("operator"), &alias("deploy"))
            .unwrap_err()
            .code(),
        ErrorCode::AlreadyExists
    );
    for bad in [
        AddLatchrunAlias {
            argv: vec!["deploy".into()],
            ..alias("relative")
        },
        AddLatchrunAlias {
            argv: Vec::new(),
            ..alias("empty")
        },
        AddLatchrunAlias {
            session: "bad session".into(),
            ..alias("session")
        },
        AddLatchrunAlias {
            worktree_root_prefix: Some("relative/root".into()),
            ..alias("prefix")
        },
        alias("bad name!"),
    ] {
        assert_eq!(
            store
                .add_latchrun_alias(&ctx("operator"), &bad)
                .unwrap_err()
                .code(),
            ErrorCode::InvalidInput,
            "{bad:?}"
        );
    }
    assert!(store.latchrun_aliases_configured().unwrap());
    assert_eq!(
        store.list_latchrun_aliases(BOARD).unwrap(),
        vec![added.clone()]
    );
    assert_eq!(store.get_latchrun_alias(BOARD, "deploy").unwrap(), added);
    let removed = store
        .remove_latchrun_alias(&ctx("operator"), BOARD, "deploy")
        .unwrap();
    assert_eq!(removed.name, "deploy");
    assert!(store.list_latchrun_aliases(BOARD).unwrap().is_empty());
    assert!(!store.latchrun_aliases_configured().unwrap());
    assert_eq!(
        store
            .get_latchrun_alias(BOARD, "deploy")
            .unwrap_err()
            .code(),
        ErrorCode::NotFound
    );
}

#[test]
fn only_a_live_lease_holder_can_admit_and_records_stay_secret_free() {
    let clock = SimClock::new();
    let mut store = setup(&clock);
    store
        .add_latchrun_alias(&ctx("operator"), &alias("deploy"))
        .unwrap();
    let proof = claim(&mut store, "agent-a");
    // Another actor cannot use the holder's proof.
    assert_eq!(
        admit(&mut store, "agent-b", &proof).unwrap_err(),
        ErrorCode::LeaseStale
    );
    let first = admit(&mut store, "agent-a", &proof).unwrap();
    assert_eq!(first.effect.kind, EffectKind::LatchrunExec);
    assert_eq!(first.effect.status, EffectStatus::Admitted);
    assert_eq!(first.alias.argv[1], SECRET_ARG);
    assert!(first.operation_id.starts_with("sy-"));
    let second = admit(&mut store, "agent-a", &proof).unwrap();
    assert_ne!(
        first.operation_id, second.operation_id,
        "operation IDs are fresh"
    );

    // A refusal fails the intent and posts a secret-free card as the agent.
    let denied = store
        .complete_latchrun_exec(
            &ctx("agent-a"),
            &CompleteLatchrunExec {
                effect_id: first.effect.id.clone(),
                completion: LatchrunCompletion::PolicyDenied {
                    reason: "command is not on the allowlist".into(),
                },
            },
        )
        .unwrap();
    assert_eq!(denied.effect.status, EffectStatus::Failed);
    let card = denied.policy_denied_card.unwrap();
    assert_eq!(card.card_type, "policy_denied");
    assert_eq!(card.actor, "agent-a");
    assert_eq!(
        card.data,
        json!({
            "alias": "deploy",
            "operation_id": first.operation_id,
            "reason": "command is not on the allowlist",
        })
    );
    // A finished intent cannot be completed again.
    assert_eq!(
        store
            .complete_latchrun_exec(
                &ctx("agent-a"),
                &CompleteLatchrunExec {
                    effect_id: first.effect.id,
                    completion: LatchrunCompletion::Completed { exit_code: 0 },
                },
            )
            .unwrap_err()
            .code(),
        ErrorCode::InvalidInput
    );

    // A lost reply leaves the intent unresolved for a human.
    let unknown = store
        .complete_latchrun_exec(
            &ctx("agent-a"),
            &CompleteLatchrunExec {
                effect_id: second.effect.id,
                completion: LatchrunCompletion::Unknown {
                    reason: "the reply was lost".into(),
                },
            },
        )
        .unwrap();
    assert_eq!(unknown.effect.status, EffectStatus::Unresolved);
    assert!(unknown.policy_denied_card.is_none());

    let status = store.status_snapshot(Some(BOARD)).unwrap();
    let kinds: Vec<_> = status.attention.iter().map(|item| item.kind).collect();
    assert!(kinds.contains(&AttentionKind::PolicyDenied), "{kinds:?}");
    assert!(
        kinds.contains(&AttentionKind::UnresolvedEffect),
        "{kinds:?}"
    );
    let everything = serde_json::to_string(&status).unwrap()
        + &serde_json::to_string(&store.get_thread(BOARD, n(1)).unwrap()).unwrap()
        + &serde_json::to_string(
            &store
                .list_events_since(&slateyard_core::EventQuery {
                    limit: 1000,
                    ..slateyard_core::EventQuery::default()
                })
                .unwrap(),
        )
        .unwrap()
        + &serde_json::to_string(&store.list_open_effects(None).unwrap()).unwrap();
    assert!(
        !everything.contains(SECRET_ARG),
        "argv leaked: {everything}"
    );

    // The agent's own follow-ups keep the denial visible; a reply from someone else clears it.
    for (actor, visible) in [("agent-a", true), ("human", false)] {
        store
            .post_card(
                &ctx(actor),
                &PostCard {
                    board: BOARD.into(),
                    thread: n(1),
                    card_type: "note".into(),
                    data: json!({ "text": "seen" }),
                    proof: None,
                },
            )
            .unwrap();
        let shown = store
            .status_snapshot(Some(BOARD))
            .unwrap()
            .attention
            .iter()
            .any(|item| item.kind == AttentionKind::PolicyDenied);
        assert_eq!(shown, visible, "after a note from {actor}");
    }

    // Once the lease expires, nothing more is admitted.
    clock.advance(Duration::from_mins(4));
    assert_eq!(
        admit(&mut store, "agent-a", &proof).unwrap_err(),
        ErrorCode::LeaseExpired
    );
}
