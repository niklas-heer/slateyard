//! End-to-end behaviour of the public `BoardStore` API against real `SQLite` databases.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "test helpers outside #[test] functions should fail loudly, as clippy.toml allows in tests"
)]

mod support;

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use slateyard_core::{
    AddSchedule, AddSchema, Admission, AttentionKind, BoardStore, CancelThread, Cancelled,
    ClaimThread, Claimed, CreateChannel, CreateThread, EventQuery, InitBoard, LabelThread,
    PostCard, PublishScript, ReleaseLease, RenewLease, ReopenThread, SystemClock, ThreadFilter,
};
use slateyard_model::{
    AttemptDisposition, EffectKind, EffectStatus, ErrorCode, EventSeq, LeaseProof, RunnerKind,
    RunnerOptions, ScheduleMode, ScheduleSpec, ScriptKind, SessionHandle, SystemIdSource,
    ThreadNumber, ThreadState, WorktreeBinding,
};
use support::{SimClock, SimIds, ctx, ctx_req, memory_store};

const BOARD: &str = "demo";
const TTL_SECS: u64 = 300;
const TTL_MS: u64 = 300_000;
const TTL_NS: u64 = 300_000_000_000;

fn n(value: u64) -> ThreadNumber {
    ThreadNumber::new(value).unwrap()
}

fn setup() -> (Arc<SimClock>, BoardStore) {
    let clock = SimClock::new();
    let ids = SimIds::new();
    let mut store = memory_store(&clock, &ids);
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
    for title in ["first", "second", "third"] {
        store
            .create_thread(
                &ctx("human"),
                &CreateThread {
                    board: BOARD.into(),
                    channel: "general".into(),
                    title: title.into(),
                    labels: vec!["backend".into()],
                    external_key: None,
                },
            )
            .unwrap();
    }
    (clock, store)
}

fn claim_input(thread: u64, runner: RunnerKind) -> ClaimThread {
    ClaimThread {
        board: BOARD.into(),
        thread: Some(n(thread)),
        ttl_secs: Some(TTL_SECS),
        worktree: true,
        runner,
        ..ClaimThread::default()
    }
}

fn claim(store: &mut BoardStore, actor: &str, thread: u64) -> Claimed {
    store
        .claim_thread(&ctx(actor), &claim_input(thread, RunnerKind::Tmux))
        .unwrap()
}

fn post(
    store: &mut BoardStore,
    actor: &str,
    thread: u64,
    card_type: &str,
    proof: Option<&LeaseProof>,
) -> Result<slateyard_core::CardPosted, slateyard_core::CoreError> {
    let data = match card_type {
        "status" => json!({"state": "working"}),
        "result" => json!({"commit": "abc123", "tests_passed": 3}),
        "handoff" => json!({"summary": "over to you"}),
        _ => json!({"text": "hello"}),
    };
    store.post_card(
        &ctx(actor),
        &PostCard {
            board: BOARD.into(),
            thread: n(thread),
            card_type: card_type.into(),
            data,
            proof: proof.cloned(),
        },
    )
}

fn renew(
    store: &mut BoardStore,
    proof: &LeaseProof,
) -> Result<slateyard_core::Renewed, slateyard_core::CoreError> {
    store.renew_lease(
        &ctx(&proof.actor),
        &RenewLease {
            board: BOARD.into(),
            thread: proof.thread_number,
            proof: proof.clone(),
            ttl_secs: None,
        },
    )
}

fn deadline_of(store: &BoardStore, thread: u64, attempt: &slateyard_model::AttemptId) -> u64 {
    store
        .get_thread(BOARD, n(thread))
        .unwrap()
        .attempts
        .into_iter()
        .find(|a| &a.attempt_id == attempt)
        .unwrap()
        .deadline_ns
}

fn events(store: &BoardStore, kind: &str) -> Vec<slateyard_model::BoardEvent> {
    store
        .list_events_since(&EventQuery {
            kinds: vec![kind.into()],
            limit: 1_000,
            ..EventQuery::default()
        })
        .unwrap()
}

#[test]
fn file_database_reopens_with_stable_identity_and_builtin_schemas() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("board.db");
    let clock = SimClock::new();
    let ids = SimIds::new();
    let first = BoardStore::open(&path, clock.clone(), ids.clone()).unwrap();
    let instance = first.instance_id().unwrap();
    drop(first);
    let mut store = BoardStore::open(&path, clock, ids).unwrap();
    assert_eq!(store.instance_id().unwrap(), instance);
    let created = store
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
    assert!(created.created);
    let again = store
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
    assert!(!again.created);
    assert_eq!(again.board, created.board);
    let schemas = store.list_schemas(BOARD).unwrap();
    let types: Vec<_> = schemas.iter().map(|s| s.card_type.as_str()).collect();
    for builtin in slateyard_model::BUILTIN_CARD_TYPES {
        assert!(types.contains(builtin), "{types:?}");
    }
    assert_eq!(store.list_boards().unwrap().len(), 1);
    assert_eq!(store.get_board_by_name(BOARD).unwrap().name, BOARD);
    assert_eq!(
        store.get_board_by_name("nope").unwrap_err().code(),
        ErrorCode::NotFound
    );
}

#[test]
fn system_clock_and_ids_drive_a_real_claim() {
    let mut store =
        BoardStore::open_in_memory(Arc::new(SystemClock::new()), Arc::new(SystemIdSource)).unwrap();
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
    store
        .create_thread(
            &ctx("human"),
            &CreateThread {
                board: BOARD.into(),
                channel: "general".into(),
                title: "t".into(),
                labels: vec![],
                external_key: None,
            },
        )
        .unwrap();
    let claimed = store
        .claim_thread(&ctx("claude-1"), &claim_input(1, RunnerKind::None))
        .unwrap();
    assert!(claimed.remaining_ms <= TTL_MS);
    assert!(
        claimed.effects.is_empty(),
        "non-git board must not provision worktrees"
    );
    renew(&mut store, &claimed.proof).unwrap();
}

#[test]
fn channels_labels_and_thread_listing() {
    let (_clock, mut store) = setup();
    store
        .create_channel(
            &ctx("human"),
            &CreateChannel {
                board: BOARD.into(),
                name: "backend".into(),
                default_schema_id: None,
            },
        )
        .unwrap();
    let dup = store
        .create_channel(
            &ctx("human"),
            &CreateChannel {
                board: BOARD.into(),
                name: "backend".into(),
                default_schema_id: None,
            },
        )
        .unwrap_err();
    assert_eq!(dup.code(), ErrorCode::AlreadyExists);
    assert_eq!(store.list_channels(BOARD).unwrap().len(), 2);
    store
        .create_thread(
            &ctx("human"),
            &CreateThread {
                board: BOARD.into(),
                channel: "backend".into(),
                title: "api".into(),
                labels: vec![],
                external_key: None,
            },
        )
        .unwrap();
    let thread = store
        .label_thread(
            &ctx("human"),
            &LabelThread {
                board: BOARD.into(),
                thread: n(4),
                label: "urgent".into(),
                add: true,
            },
        )
        .unwrap();
    assert_eq!(thread.labels, vec!["urgent".to_owned()]);
    let listed = store
        .list_threads(
            BOARD,
            &ThreadFilter {
                channel: Some("backend".into()),
                ..ThreadFilter::default()
            },
        )
        .unwrap();
    assert_eq!(listed.threads.len(), 1);
    assert_eq!(listed.cursor, store.cursor().unwrap());
    let labeled = store
        .list_threads(
            BOARD,
            &ThreadFilter {
                label: Some("backend".into()),
                ..ThreadFilter::default()
            },
        )
        .unwrap();
    assert_eq!(labeled.threads.len(), 3);
    let bad = store
        .create_thread(
            &ctx("human"),
            &CreateThread {
                board: BOARD.into(),
                channel: "missing".into(),
                title: "x".into(),
                labels: vec![],
                external_key: None,
            },
        )
        .unwrap_err();
    assert_eq!(bad.code(), ErrorCode::NotFound);
}

#[test]
fn custom_schemas_validate_and_reject_external_refs() {
    let (_clock, mut store) = setup();
    let schema = store
        .add_schema(
            &ctx("human"),
            &AddSchema {
                board: BOARD.into(),
                card_type: "bench".into(),
                schema: json!({"type": "object", "required": ["ms"], "properties": {"ms": {"type": "number"}}}),
            },
        )
        .unwrap();
    assert_eq!(schema.revision, 1);
    let ok = store
        .post_card(
            &ctx("bot"),
            &PostCard {
                board: BOARD.into(),
                thread: n(1),
                card_type: "bench".into(),
                data: json!({"ms": 3.5}),
                proof: None,
            },
        )
        .unwrap();
    assert_eq!(ok.card.schema_id, schema.id);
    let err = store
        .post_card(
            &ctx("bot"),
            &PostCard {
                board: BOARD.into(),
                thread: n(1),
                card_type: "bench".into(),
                data: json!({"ms": "slow"}),
                proof: None,
            },
        )
        .unwrap_err();
    assert_eq!(err.code(), ErrorCode::SchemaValidation);
    assert!(
        err.details().unwrap()["errors"][0]
            .as_str()
            .unwrap()
            .contains("/ms")
    );
    let reserved = store
        .add_schema(
            &ctx("human"),
            &AddSchema {
                board: BOARD.into(),
                card_type: "note".into(),
                schema: json!({}),
            },
        )
        .unwrap_err();
    assert_eq!(reserved.code(), ErrorCode::InvalidInput);
    let external = store
        .add_schema(
            &ctx("human"),
            &AddSchema {
                board: BOARD.into(),
                card_type: "ext".into(),
                schema: json!({"$ref": "https://x.test/s.json"}),
            },
        )
        .unwrap_err();
    assert_eq!(external.code(), ErrorCode::InvalidInput);
    let unknown = post(&mut store, "bot", 1, "nope", None).unwrap_err();
    assert_eq!(unknown.code(), ErrorCode::NotFound);
}

#[test]
fn claim_conflicts_report_holder_details() {
    let (_clock, mut store) = setup();
    let claimed = claim(&mut store, "claude-1", 1);
    assert_eq!(claimed.proof.epoch.get(), 1);
    let kinds: Vec<_> = claimed.effects.iter().map(|e| e.kind).collect();
    assert_eq!(
        kinds,
        vec![EffectKind::WorktreeProvision, EffectKind::RunnerStart]
    );
    let err = store
        .claim_thread(&ctx("codex-2"), &claim_input(1, RunnerKind::None))
        .unwrap_err();
    assert_eq!(err.code(), ErrorCode::LeaseHeld);
    let details = err.details().unwrap();
    assert_eq!(details["holder"], "claude-1");
    assert_eq!(details["remaining_ms"], TTL_MS);
    assert_eq!(details["expires_at_ms"], claimed.expires_at_ms);
    let bad_ttl = store
        .claim_thread(
            &ctx("codex-2"),
            &ClaimThread {
                ttl_secs: Some(1),
                ..claim_input(2, RunnerKind::None)
            },
        )
        .unwrap_err();
    assert_eq!(bad_ttl.code(), ErrorCode::InvalidInput);
    assert!(slateyard_core::WriteContext::new("  ").is_err());
    let next = store
        .claim_thread(
            &ctx("codex-2"),
            &ClaimThread {
                thread: None,
                ..claim_input(1, RunnerKind::None)
            },
        )
        .unwrap();
    assert_eq!(next.thread, n(2), "claim --next skips the held thread");
}

#[test]
fn progress_posts_need_live_proofs_and_renew_atomically() {
    let (clock, mut store) = setup();
    let claimed = claim(&mut store, "claude-1", 1);
    let attempt = claimed.proof.attempt_id.clone();
    let missing = post(&mut store, "claude-1", 1, "status", None).unwrap_err();
    assert_eq!(missing.code(), ErrorCode::InvalidInput);

    clock.advance(Duration::from_mins(1));
    let before = deadline_of(&store, 1, &attempt);
    let note = post(&mut store, "human", 1, "note", None).unwrap();
    assert!(!note.renewed);
    assert_eq!(
        deadline_of(&store, 1, &attempt),
        before,
        "unguarded posts never renew"
    );

    let status = post(&mut store, "claude-1", 1, "status", Some(&claimed.proof)).unwrap();
    assert!(status.renewed);
    assert_eq!(status.remaining_ms, Some(TTL_MS));
    assert_eq!(status.card.attempt_id.as_ref(), Some(&attempt));
    assert_eq!(
        deadline_of(&store, 1, &attempt),
        clock.monotonic_ns().checked_add(TTL_NS).unwrap()
    );

    let wrong_actor = post(&mut store, "codex-2", 1, "status", Some(&claimed.proof)).unwrap_err();
    assert_eq!(wrong_actor.code(), ErrorCode::LeaseStale);
    let mut forged = claimed.proof.clone();
    forged.token = "guess".into();
    assert_eq!(
        renew(&mut store, &forged).unwrap_err().code(),
        ErrorCode::LeaseStale
    );

    let renewed_events = events(&store, "lease.renewed");
    assert_eq!(renewed_events.len(), 1);
    assert_eq!(renewed_events[0].payload["via"], "post_card");
}

#[test]
fn exact_deadline_renew_loses_to_takeover_with_unified_cleanup() {
    let (clock, mut store) = setup();
    let claimed = claim(&mut store, "claude-1", 1);
    clock.advance_ns(TTL_NS.checked_sub(1).unwrap());
    renew(&mut store, &claimed.proof).unwrap();
    clock.advance(Duration::from_secs(TTL_SECS));
    let err = renew(&mut store, &claimed.proof).unwrap_err();
    assert_eq!(err.code(), ErrorCode::LeaseExpired);

    let taken = claim(&mut store, "codex-2", 1);
    assert_eq!(taken.proof.epoch.get(), 2);
    let old = taken.took_over.as_ref().unwrap();
    assert_eq!(old.attempt_id, claimed.proof.attempt_id);
    assert_eq!(old.disposition, AttemptDisposition::Expired);
    assert!(old.grant_revoked_at_ms.is_some());
    assert!(
        taken
            .effects
            .iter()
            .any(|e| e.kind == EffectKind::RunnerStop && e.attempt_id == old.attempt_id)
    );
    let expired = events(&store, "lease.expired");
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].payload["cause"], "takeover");

    let stale = post(&mut store, "claude-1", 1, "result", Some(&claimed.proof)).unwrap_err();
    assert_eq!(stale.code(), ErrorCode::LeaseExpired);
}

#[test]
fn sweep_uses_the_same_expiry_transition() {
    let (clock, mut store) = setup();
    let a = claim(&mut store, "claude-1", 1);
    let b = store
        .claim_thread(&ctx("codex-2"), &claim_input(2, RunnerKind::None))
        .unwrap();
    clock.advance(Duration::from_secs(TTL_SECS));
    let report = store.sweep_expired().unwrap();
    assert_eq!(report.expired.len(), 2);
    assert_eq!(
        report.effects.len(),
        1,
        "only the tmux attempt needs a runner stop"
    );
    assert_eq!(report.effects[0].attempt_id, a.proof.attempt_id);
    let expired = events(&store, "lease.expired");
    assert_eq!(expired.len(), 2);
    assert!(expired.iter().all(|e| e.payload["cause"] == "sweep"));
    assert_eq!(
        renew(&mut store, &b.proof).unwrap_err().code(),
        ErrorCode::LeaseExpired
    );
    assert!(store.sweep_expired().unwrap().expired.is_empty());
}

#[test]
fn release_and_complete() {
    let (_clock, mut store) = setup();
    let a = claim(&mut store, "claude-1", 1);
    let released = store
        .release_lease(
            &ctx("claude-1"),
            &ReleaseLease {
                board: BOARD.into(),
                thread: n(1),
                proof: a.proof.clone(),
                done: false,
                keep_session: true,
            },
        )
        .unwrap();
    assert_eq!(released.state, ThreadState::Open);
    assert!(
        released.effects.is_empty(),
        "keep_session skips the runner stop"
    );
    assert_eq!(
        renew(&mut store, &a.proof).unwrap_err().code(),
        ErrorCode::LeaseStale
    );

    let b = claim(&mut store, "codex-2", 1);
    assert_eq!(b.proof.epoch.get(), 2);
    let done = store
        .release_lease(
            &ctx("codex-2"),
            &ReleaseLease {
                board: BOARD.into(),
                thread: n(1),
                proof: b.proof,
                done: true,
                keep_session: false,
            },
        )
        .unwrap();
    assert_eq!(done.state, ThreadState::Done);
    assert_eq!(done.attempt.disposition, AttemptDisposition::Completed);
    assert_eq!(done.effects[0].kind, EffectKind::RunnerStop);
    let closed = store
        .claim_thread(&ctx("x"), &claim_input(1, RunnerKind::None))
        .unwrap_err();
    assert_eq!(closed.code(), ErrorCode::InvalidInput);
}

#[test]
fn resume_and_from_attempt() {
    let (clock, mut store) = setup();
    let a = claim(&mut store, "claude-1", 1);
    clock.advance(Duration::from_mins(15));
    let other = store
        .claim_thread(
            &ctx("codex-2"),
            &ClaimThread {
                resume: true,
                ..claim_input(1, RunnerKind::None)
            },
        )
        .unwrap_err();
    assert_eq!(other.code(), ErrorCode::InvalidInput);
    let resumed = store
        .claim_thread(
            &ctx("claude-1"),
            &ClaimThread {
                resume: true,
                ..claim_input(1, RunnerKind::None)
            },
        )
        .unwrap();
    assert_eq!(
        resumed.prior_attempt.as_ref().unwrap().attempt_id,
        a.proof.attempt_id
    );
    assert_eq!(
        resumed
            .effects
            .iter()
            .find(|e| e.kind == EffectKind::WorktreeProvision)
            .unwrap()
            .payload["from_attempt"],
        json!(a.proof.attempt_id)
    );
    store
        .release_lease(
            &ctx("claude-1"),
            &ReleaseLease {
                board: BOARD.into(),
                thread: n(1),
                proof: resumed.proof,
                done: false,
                keep_session: false,
            },
        )
        .unwrap();
    let carried = store
        .claim_thread(
            &ctx("codex-2"),
            &ClaimThread {
                from_attempt: Some(a.proof.attempt_id.clone()),
                ..claim_input(1, RunnerKind::None)
            },
        )
        .unwrap();
    assert_eq!(
        carried.prior_attempt.unwrap().attempt_id,
        a.proof.attempt_id
    );
}

#[test]
fn duplicate_request_ids_return_receipts_and_never_renew_twice() {
    let (clock, mut store) = setup();
    let claim_ctx = ctx_req("claude-1", "claim-1");
    let first = store
        .claim_thread(&claim_ctx, &claim_input(1, RunnerKind::None))
        .unwrap();
    let retry = store
        .claim_thread(&claim_ctx, &claim_input(1, RunnerKind::None))
        .unwrap();
    assert_eq!(first, retry);
    let conflict = store
        .claim_thread(&claim_ctx, &claim_input(2, RunnerKind::None))
        .unwrap_err();
    assert_eq!(conflict.code(), ErrorCode::RequestConflict);

    clock.advance(Duration::from_secs(10));
    let renew_ctx = ctx_req("claude-1", "renew-1");
    let input = RenewLease {
        board: BOARD.into(),
        thread: n(1),
        proof: first.proof.clone(),
        ttl_secs: None,
    };
    let renewed = store.renew_lease(&renew_ctx, &input).unwrap();
    let deadline = deadline_of(&store, 1, &first.proof.attempt_id);
    clock.advance(Duration::from_secs(10));
    assert_eq!(store.renew_lease(&renew_ctx, &input).unwrap(), renewed);
    assert_eq!(deadline_of(&store, 1, &first.proof.attempt_id), deadline);

    let post_ctx = ctx_req("claude-1", "post-1");
    let card = PostCard {
        board: BOARD.into(),
        thread: n(1),
        card_type: "status".into(),
        data: json!({"state": "a"}),
        proof: Some(first.proof.clone()),
    };
    let posted = store.post_card(&post_ctx, &card).unwrap();
    let deadline = deadline_of(&store, 1, &first.proof.attempt_id);
    clock.advance(Duration::from_mins(10));
    assert_eq!(
        store.post_card(&post_ctx, &card).unwrap(),
        posted,
        "receipt survives expiry"
    );
    assert_eq!(deadline_of(&store, 1, &first.proof.attempt_id), deadline);
    assert_eq!(store.get_thread(BOARD, n(1)).unwrap().cards.len(), 1);
    let changed = PostCard {
        data: json!({"state": "b"}),
        ..card
    };
    assert_eq!(
        store.post_card(&post_ctx, &changed).unwrap_err().code(),
        ErrorCode::RequestConflict
    );
}

#[test]
fn reboot_invalidates_but_same_boot_restart_preserves() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("board.db");
    let clock = SimClock::new();
    let ids = SimIds::new();
    let mut store = BoardStore::open(&path, clock.clone(), ids.clone()).unwrap();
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
    store
        .create_thread(
            &ctx("human"),
            &CreateThread {
                board: BOARD.into(),
                channel: "general".into(),
                title: "t".into(),
                labels: vec![],
                external_key: None,
            },
        )
        .unwrap();
    let a = claim(&mut store, "claude-1", 1);
    drop(store);

    let mut store = BoardStore::open(&path, clock.clone(), ids.clone()).unwrap();
    let report = store.reconcile_on_startup().unwrap();
    assert!(report.invalidated.is_empty());
    renew(&mut store, &a.proof).unwrap();
    drop(store);

    clock.reboot(Duration::from_secs(30));
    let mut store = BoardStore::open(&path, clock, ids).unwrap();
    assert!(
        store
            .get_thread(BOARD, n(1))
            .unwrap()
            .thread
            .active_lease
            .is_none()
    );
    let report = store.reconcile_on_startup().unwrap();
    assert_eq!(report.invalidated.len(), 1);
    assert_eq!(
        report.invalidated[0].disposition,
        AttemptDisposition::Invalidated
    );
    assert_eq!(report.effects.len(), 1);
    assert!(
        report
            .open_effects
            .iter()
            .any(|e| e.kind == EffectKind::RunnerStop)
    );
    assert_eq!(events(&store, "lease.invalidated").len(), 1);
    assert_eq!(
        renew(&mut store, &a.proof).unwrap_err().code(),
        ErrorCode::LeaseStale
    );
    let resumed = store
        .claim_thread(
            &ctx("claude-1"),
            &ClaimThread {
                resume: true,
                ..claim_input(1, RunnerKind::None)
            },
        )
        .unwrap();
    assert_eq!(resumed.proof.epoch.get(), 2);
}

#[test]
fn backup_restore_rotates_identity_and_flags_intents() {
    let dir = tempfile::tempdir().unwrap();
    let clock = SimClock::new();
    let ids = SimIds::new();
    let (_c, mut store) = {
        let mut store =
            BoardStore::open(dir.path().join("live.db"), clock.clone(), ids.clone()).unwrap();
        store
            .init_board(
                &ctx("human"),
                &InitBoard {
                    name: BOARD.into(),
                    repo_root: Some("/r".into()),
                    git_common_dir: Some("/r/.git".into()),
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
                    title: "t".into(),
                    labels: vec![],
                    external_key: None,
                },
            )
            .unwrap();
        (clock.clone(), store)
    };
    let a = claim(&mut store, "claude-1", 1);
    let backup = dir.path().join("backup.db");
    store.backup_to(&backup).unwrap();
    assert_eq!(
        store.backup_to(&backup).unwrap_err().code(),
        ErrorCode::AlreadyExists
    );
    drop(store);

    let mut restored = BoardStore::open(&backup, clock, ids).unwrap();
    let before = restored.instance_id().unwrap();
    let report = restored.rotate_instance_after_restore().unwrap();
    assert_eq!(report.previous_instance_id, before);
    assert_ne!(report.instance_id, before);
    assert_eq!(report.invalidated.len(), 1);
    assert_eq!(
        report.unresolved.len(),
        2,
        "worktree provision + runner start"
    );
    assert!(
        report
            .unresolved
            .iter()
            .all(|e| e.status == EffectStatus::Unresolved)
    );
    assert_eq!(
        renew(&mut restored, &a.proof).unwrap_err().code(),
        ErrorCode::LeaseStale
    );
    let status = restored.status_snapshot(Some(BOARD)).unwrap();
    assert!(status.active.is_empty());
    assert_eq!(
        status
            .attention
            .iter()
            .filter(|i| i.kind == AttentionKind::UnresolvedEffect)
            .count(),
        2
    );
    let b = claim(&mut restored, "codex-2", 1);
    assert_eq!(b.proof.epoch.get(), 2);
    assert_eq!(b.proof.instance_id, report.instance_id);
}

#[test]
fn status_snapshot_tracks_questions_and_active_leases() {
    let (clock, mut store) = setup();
    let a = claim(&mut store, "claude-1", 1);
    post(&mut store, "claude-1", 1, "question", None).unwrap();
    let status = store.status_snapshot(None).unwrap();
    assert_eq!(status.active.len(), 1);
    assert_eq!(
        status.active[0]
            .thread
            .active_lease
            .as_ref()
            .unwrap()
            .attempt_id,
        a.proof.attempt_id
    );
    assert_eq!(status.attention.len(), 1);
    assert_eq!(status.attention[0].kind, AttentionKind::Question);
    assert_eq!(status.cursor, store.cursor().unwrap());
    post(&mut store, "human", 1, "note", None).unwrap();
    assert!(store.status_snapshot(None).unwrap().attention.is_empty());
    clock.advance(Duration::from_secs(TTL_SECS));
    assert!(store.status_snapshot(None).unwrap().active.is_empty());
}

#[test]
fn event_queries_filter_and_page() {
    let (_clock, mut store) = setup();
    claim(&mut store, "claude-1", 1);
    let all = store
        .list_events_since(&EventQuery {
            limit: 1_000,
            ..EventQuery::default()
        })
        .unwrap();
    assert!(all.windows(2).all(|w| w[0].seq < w[1].seq));
    let opened = events(&store, "thread.opened");
    assert_eq!(opened.len(), 3);
    let since = store
        .list_events_since(&EventQuery {
            since: Some(opened[1].seq),
            kinds: vec!["thread.opened".into()],
            ..EventQuery::default()
        })
        .unwrap();
    assert_eq!(since.len(), 1);
    let page = store
        .list_events_since(&EventQuery {
            limit: 2,
            ..EventQuery::default()
        })
        .unwrap();
    assert_eq!(page.len(), 2);
    let none = store
        .list_events_since(&EventQuery {
            channel: Some("other".into()),
            ..EventQuery::default()
        })
        .unwrap();
    assert!(none.is_empty());
    let after_all = store
        .list_events_since(&EventQuery {
            since: Some(EventSeq::new(store.cursor().unwrap().get())),
            ..EventQuery::default()
        })
        .unwrap();
    assert!(after_all.is_empty());
}

#[test]
fn bindings_and_effect_status_transitions() {
    let (clock, mut store) = setup();
    let a = claim(&mut store, "claude-1", 1);
    let provision = a
        .effects
        .iter()
        .find(|e| e.kind == EffectKind::WorktreeProvision)
        .unwrap();
    let daemon = ctx("slateyard");
    store
        .record_effect_status(&daemon, &provision.id, EffectStatus::Admitted, None)
        .unwrap();
    let worktree = WorktreeBinding {
        path: "/wt/1".into(),
        branch: "slateyard/1-x".into(),
        base_commit: "abc".into(),
        git_common_dir: "/repo/.git".into(),
    };
    let attempt = store
        .attach_worktree(&daemon, &a.proof.attempt_id, &worktree)
        .unwrap();
    assert_eq!(attempt.worktree.as_ref(), Some(&worktree));
    let done = store
        .record_effect_status(
            &daemon,
            &provision.id,
            EffectStatus::Succeeded,
            Some(&json!({"path": "/wt/1"})),
        )
        .unwrap();
    assert_eq!(done.payload["outcome"]["path"], "/wt/1");
    let back = store
        .record_effect_status(&daemon, &provision.id, EffectStatus::Pending, None)
        .unwrap_err();
    assert_eq!(back.code(), ErrorCode::InvalidInput);

    let handle = SessionHandle {
        kind: RunnerKind::Tmux,
        attempt_id: a.proof.attempt_id.clone(),
        session_id: "sy-1".into(),
        pane_id: Some("%1".into()),
        link: None,
    };
    store
        .attach_session(&daemon, &a.proof.attempt_id, &handle)
        .unwrap();
    let wrong = SessionHandle {
        attempt_id: slateyard_model::AttemptId::new("other").unwrap(),
        ..handle.clone()
    };
    assert_eq!(
        store
            .attach_session(&daemon, &a.proof.attempt_id, &wrong)
            .unwrap_err()
            .code(),
        ErrorCode::InvalidInput
    );

    let start = a
        .effects
        .iter()
        .find(|e| e.kind == EffectKind::RunnerStart)
        .unwrap();
    store
        .record_effect_status(&daemon, &start.id, EffectStatus::Admitted, None)
        .unwrap();

    clock.advance(Duration::from_secs(TTL_SECS));
    let report = store.sweep_expired().unwrap();
    assert_eq!(report.effects[0].payload["session"]["session_id"], "sy-1");
    // A late outcome is still recorded against the expired attempt.
    store
        .record_effect_status(&daemon, &start.id, EffectStatus::Succeeded, None)
        .unwrap();
    let open = store.list_open_effects(Some(BOARD)).unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].kind, EffectKind::RunnerStop);
    assert_eq!(
        store
            .list_attempt_effects(&a.proof.attempt_id)
            .unwrap()
            .len(),
        3
    );
}

fn own(claimed: &Claimed, kind: EffectKind) -> slateyard_model::EffectIntent {
    claimed
        .effects
        .iter()
        .find(|e| e.kind == kind && e.attempt_id == claimed.proof.attempt_id)
        .unwrap()
        .clone()
}

fn effect_status(store: &BoardStore, claimed: &Claimed, kind: EffectKind) -> EffectStatus {
    store
        .list_attempt_effects(&claimed.proof.attempt_id)
        .unwrap()
        .into_iter()
        .find(|e| e.kind == kind)
        .unwrap()
        .status
}

#[test]
fn t3_claims_carry_runner_options_and_bind_a_linked_session() {
    let (clock, mut store) = setup();
    let options = RunnerOptions {
        provider: Some("claudeAgent".into()),
        model: Some("claude-opus-5-5".into()),
        options: vec!["effort=high".into()],
    };
    // Provider and model options are only meaningful for the t3 runner.
    let refused = store
        .claim_thread(
            &ctx("claude-1"),
            &ClaimThread {
                runner_options: options.clone(),
                ..claim_input(1, RunnerKind::Tmux)
            },
        )
        .unwrap_err();
    assert_eq!(refused.code(), ErrorCode::InvalidInput);

    let claimed = store
        .claim_thread(
            &ctx("claude-1"),
            &ClaimThread {
                command: vec!["Fix bug".into()],
                runner_options: options,
                ..claim_input(1, RunnerKind::T3)
            },
        )
        .unwrap();
    let start = own(&claimed, EffectKind::RunnerStart);
    assert_eq!(start.payload["runner"], "t3");
    assert_eq!(start.payload["command"], json!(["Fix bug"]));
    assert_eq!(start.payload["title"], "first");
    assert_eq!(
        start.payload["runner_options"],
        json!({
            "provider": "claudeAgent",
            "model": "claude-opus-5-5",
            "options": ["effort=high"],
        })
    );

    let session = SessionHandle {
        kind: RunnerKind::T3,
        attempt_id: claimed.proof.attempt_id.clone(),
        session_id: "c7e716b4-2656-43cc-8cd0-5db22dd70e14".into(),
        pane_id: None,
        link: Some("https://app.t3.codes/threads/env/c7e716b4".into()),
    };
    store
        .attach_session(&ctx("slateyard"), &claimed.proof.attempt_id, &session)
        .unwrap();
    let detail = store.get_thread(BOARD, n(1)).unwrap();
    let lease = detail.thread.active_lease.unwrap();
    assert_eq!(lease.session, Some(session));

    // Expiry asks the runner to stop the T3 Code thread, naming the bound session.
    clock.advance(Duration::from_secs(TTL_SECS));
    let swept = store.sweep_expired().unwrap();
    let stop = swept
        .effects
        .iter()
        .find(|effect| effect.kind == EffectKind::RunnerStop)
        .unwrap();
    assert_eq!(stop.payload["session"]["kind"], "t3");
    assert_eq!(stop.payload["runner"], "t3");
}

#[test]
fn identical_claim_retry_matches_its_receipt_after_head_moves() {
    let (_clock, mut store) = setup();
    let first = store
        .claim_thread(
            &ctx_req("claude-1", "claim-1"),
            &ClaimThread {
                resolved_base_commit: Some("1111111".into()),
                ..claim_input(1, RunnerKind::Tmux)
            },
        )
        .unwrap();
    let provision = own(&first, EffectKind::WorktreeProvision);
    assert_eq!(provision.payload["resolved_base_commit"], "1111111");
    assert!(provision.payload["base_commit"].is_null());

    // The repository HEAD advanced before the retry, so the daemon resolves a new commit.
    let retry = store
        .claim_thread(
            &ctx_req("claude-1", "claim-1"),
            &ClaimThread {
                resolved_base_commit: Some("2222222".into()),
                ..claim_input(1, RunnerKind::Tmux)
            },
        )
        .unwrap();
    assert_eq!(retry, first, "the retry returns the saved claim and proof");

    // A different requested commit is still a different request.
    let conflict = store
        .claim_thread(
            &ctx_req("claude-1", "claim-1"),
            &ClaimThread {
                base_commit: Some("3333333".into()),
                ..claim_input(1, RunnerKind::Tmux)
            },
        )
        .unwrap_err();
    assert_eq!(conflict.code(), ErrorCode::RequestConflict);
}

#[test]
fn runner_start_waits_for_its_provisioned_worktree() {
    let (_clock, mut store) = setup();
    let daemon = ctx("slateyard");

    // Success path: the start waits for provisioning, then needs the attached worktree.
    let a = claim(&mut store, "claude-1", 1);
    let provision = own(&a, EffectKind::WorktreeProvision);
    let start = own(&a, EffectKind::RunnerStart);
    assert!(matches!(
        store.admit_effect(&daemon, &start.id).unwrap(),
        Admission::Waiting(_)
    ));
    assert!(matches!(
        store.admit_effect(&daemon, &provision.id).unwrap(),
        Admission::Admitted(_)
    ));
    assert!(matches!(
        store.admit_effect(&daemon, &start.id).unwrap(),
        Admission::Waiting(_)
    ));
    assert_eq!(
        store
            .record_effect_status(&daemon, &start.id, EffectStatus::Admitted, None)
            .unwrap_err()
            .code(),
        ErrorCode::InvalidInput,
        "a start cannot be admitted around the gate either"
    );
    store
        .attach_worktree(
            &daemon,
            &a.proof.attempt_id,
            &WorktreeBinding {
                path: "/wt/1".into(),
                branch: "slateyard/1-x".into(),
                base_commit: "abc".into(),
                git_common_dir: "/repo/.git".into(),
            },
        )
        .unwrap();
    store
        .record_effect_status(&daemon, &provision.id, EffectStatus::Succeeded, None)
        .unwrap();
    assert!(matches!(
        store.admit_effect(&daemon, &start.id).unwrap(),
        Admission::Admitted(_)
    ));
    assert!(matches!(
        store.admit_effect(&daemon, &start.id).unwrap(),
        Admission::Unchanged(_)
    ));
}

#[test]
fn failed_closed_or_expired_claims_never_admit_their_runner() {
    let (clock, mut store) = setup();
    let daemon = ctx("slateyard");

    // Failed provisioning fails the pending start in the same transaction.
    let b = claim(&mut store, "claude-2", 2);
    let provision = own(&b, EffectKind::WorktreeProvision);
    let start = own(&b, EffectKind::RunnerStart);
    store.admit_effect(&daemon, &provision.id).unwrap();
    store
        .record_effect_status(
            &daemon,
            &provision.id,
            EffectStatus::Failed,
            Some(&json!({ "error": "bad base" })),
        )
        .unwrap();
    assert_eq!(
        effect_status(&store, &b, EffectKind::RunnerStart),
        EffectStatus::Failed
    );
    let Admission::Unchanged(unchanged) = store.admit_effect(&daemon, &start.id).unwrap() else {
        panic!("a failed start must never be admitted");
    };
    assert_eq!(unchanged.status, EffectStatus::Failed);

    // Releasing a claim before its effects ran fails them and names the deterministic
    // session for the stop, although no session handle was ever attached.
    let released = store
        .release_lease(
            &ctx("claude-2"),
            &ReleaseLease {
                board: BOARD.into(),
                thread: n(2),
                proof: b.proof.clone(),
                done: false,
                keep_session: false,
            },
        )
        .unwrap();
    let stop = &released.effects[0];
    assert_eq!(stop.kind, EffectKind::RunnerStop);
    assert_eq!(stop.payload["board"], BOARD);
    assert_eq!(stop.payload["thread"], 2);
    assert_eq!(stop.payload["attempt_id"], b.proof.attempt_id.as_str());
    assert_eq!(stop.payload["runner"], "tmux");
    assert!(stop.payload["session"].is_null());

    let c = claim(&mut store, "claude-3", 3);
    store
        .release_lease(
            &ctx("claude-3"),
            &ReleaseLease {
                board: BOARD.into(),
                thread: n(3),
                proof: c.proof.clone(),
                done: false,
                keep_session: false,
            },
        )
        .unwrap();
    for kind in [EffectKind::WorktreeProvision, EffectKind::RunnerStart] {
        assert_eq!(effect_status(&store, &c, kind), EffectStatus::Failed);
    }

    // An expired lease admits nothing: the intent is failed in the admitting transaction.
    let d = claim(&mut store, "claude-4", 3);
    clock.advance(Duration::from_secs(TTL_SECS));
    let provision = own(&d, EffectKind::WorktreeProvision);
    assert_eq!(
        store
            .record_effect_status(&daemon, &provision.id, EffectStatus::Admitted, None)
            .unwrap_err()
            .code(),
        ErrorCode::InvalidInput
    );
    let Admission::Rejected(rejected) = store.admit_effect(&daemon, &provision.id).unwrap() else {
        panic!("an expired lease must not admit a worktree");
    };
    assert_eq!(rejected.status, EffectStatus::Failed);
    assert_eq!(
        effect_status(&store, &d, EffectKind::RunnerStart),
        EffectStatus::Failed
    );
}

#[test]
fn expiry_stop_names_the_deterministic_session_and_survives_a_reboot() {
    let (clock, mut store) = setup();
    let a = claim(&mut store, "claude-1", 1);
    clock.reboot(Duration::from_secs(5));
    let report = store.reconcile_on_startup().unwrap();
    let stop = report
        .effects
        .iter()
        .find(|e| e.kind == EffectKind::RunnerStop)
        .unwrap();
    assert_eq!(stop.payload["board"], BOARD);
    assert_eq!(stop.payload["thread"], 1);
    assert_eq!(stop.payload["attempt_id"], a.proof.attempt_id.as_str());
    let record = store.find_attempt(&a.proof.attempt_id).unwrap().unwrap();
    assert_eq!(record.board, BOARD);
    assert_eq!(record.attempt.disposition, AttemptDisposition::Invalidated);
}

#[test]
fn backups_are_private_scrubbed_and_rotate_on_first_startup() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir().unwrap();
    let clock = SimClock::new();
    let ids = SimIds::new();
    let mut store =
        BoardStore::open(dir.path().join("live.db"), clock.clone(), ids.clone()).unwrap();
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
    store
        .create_thread(
            &ctx("human"),
            &CreateThread {
                board: BOARD.into(),
                channel: "general".into(),
                title: "t".into(),
                labels: vec![],
                external_key: None,
            },
        )
        .unwrap();
    let claimed = store
        .claim_thread(
            &ctx_req("claude-1", "claim-1"),
            &claim_input(1, RunnerKind::None),
        )
        .unwrap();

    let backup = dir.path().join("backup.db");
    store.backup_to(&backup).unwrap();
    let mode = std::fs::metadata(&backup).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "backups must be private");
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut side = backup.as_os_str().to_owned();
        side.push(suffix);
        assert!(
            !std::path::Path::new(&side).exists(),
            "{suffix} left behind"
        );
    }
    let bytes = std::fs::read(&backup).unwrap();
    let token = claimed.proof.token.as_bytes();
    assert!(
        !bytes.windows(token.len()).any(|w| w == token),
        "the backup still contains a live proof token"
    );

    // Existing paths, including a dangling symlink, are never written through.
    let existing = dir.path().join("existing.db");
    std::fs::write(&existing, b"keep me").unwrap();
    assert_eq!(
        store.backup_to(&existing).unwrap_err().code(),
        ErrorCode::AlreadyExists
    );
    assert_eq!(std::fs::read(&existing).unwrap(), b"keep me");
    let link = dir.path().join("link.db");
    let aimed = dir.path().join("aimed.db");
    std::os::unix::fs::symlink(&aimed, &link).unwrap();
    assert_eq!(
        store.backup_to(&link).unwrap_err().code(),
        ErrorCode::AlreadyExists
    );
    assert!(!aimed.exists(), "the backup followed a symlink");
    drop(store);

    // Starting on the copy rotates without any manual call.
    let mut restored = BoardStore::open(&backup, clock, ids).unwrap();
    let report = restored.reconcile_on_startup().unwrap();
    let rotation = report.restored.expect("restored copies rotate on startup");
    assert_eq!(rotation.previous_instance_id, claimed.proof.instance_id);
    assert_eq!(rotation.invalidated.len(), 1);
    assert_eq!(report.invalidated.len(), 1);
    assert_ne!(restored.instance_id().unwrap(), claimed.proof.instance_id);
    assert_eq!(
        renew(&mut restored, &claimed.proof).unwrap_err().code(),
        ErrorCode::LeaseStale
    );
    assert!(
        restored.reconcile_on_startup().unwrap().restored.is_none(),
        "rotation happens once"
    );
    // The saved claim receipt is gone, so the old request id cannot replay the old proof.
    let again = restored
        .claim_thread(
            &ctx_req("claude-1", "claim-1"),
            &claim_input(1, RunnerKind::None),
        )
        .unwrap();
    assert_ne!(again.proof, claimed.proof);
    assert_eq!(again.proof.instance_id, restored.instance_id().unwrap());
}

fn keyed(title: &str, key: &str) -> CreateThread {
    CreateThread {
        board: BOARD.into(),
        channel: "general".into(),
        title: title.into(),
        labels: Vec::new(),
        external_key: Some(key.into()),
    }
}

fn by_key(store: &BoardStore, key: &str) -> Vec<slateyard_model::Thread> {
    store
        .list_threads(
            BOARD,
            &ThreadFilter {
                external_key: Some(key.into()),
                ..ThreadFilter::default()
            },
        )
        .unwrap()
        .threads
}

#[test]
fn keyed_create_returns_the_open_thread_without_a_new_event_or_labels() {
    let (_clock, mut store) = setup();
    let first = store
        .create_thread(&ctx("human"), &keyed("Weekly maintenance", "maint/w49"))
        .unwrap();
    assert!(first.created);
    assert_eq!(first.thread.number, n(4));
    assert_eq!(first.thread.external_key.as_deref(), Some("maint/w49"));
    let opened = events(&store, "thread.opened");
    assert_eq!(opened.len(), 4);
    assert_eq!(opened[3].payload["external_key"], "maint/w49");
    assert!(opened[0].payload.get("external_key").is_none());

    let mut again = keyed("A different title", "maint/w49");
    again.channel = "general".into();
    again.labels = vec!["ignored".into()];
    let second = store.create_thread(&ctx("codex-1"), &again).unwrap();
    assert!(!second.created);
    assert_eq!(
        second.thread, first.thread,
        "the existing thread is returned unchanged"
    );
    assert_eq!(
        events(&store, "thread.opened").len(),
        4,
        "no second thread.opened"
    );

    // Keys are board-scoped per key: another key opens its own thread.
    let other = store
        .create_thread(&ctx("human"), &keyed("Daily triage", "triage/d1"))
        .unwrap();
    assert!(other.created);
    assert_eq!(other.thread.number, n(5));
    assert_eq!(by_key(&store, "maint/w49").len(), 1);
    // A thread without a key is unaffected by key lookups.
    assert_eq!(
        store.get_thread(BOARD, n(1)).unwrap().thread.external_key,
        None
    );
}

#[test]
fn keyed_create_retries_replay_the_saved_result() {
    let (_clock, mut store) = setup();
    let input = keyed("Weekly maintenance", "maint/w49");
    let created = store
        .create_thread(&ctx_req("human", "open-weekly"), &input)
        .unwrap();
    assert!(created.created);
    // A different request for the same key sees the open thread.
    let got = store
        .create_thread(&ctx_req("human", "open-weekly-2"), &input)
        .unwrap();
    assert!(!got.created);
    // Retrying the first request returns its saved receipt, `created` included.
    let replay = store
        .create_thread(&ctx_req("human", "open-weekly"), &input)
        .unwrap();
    assert_eq!(replay, created);
    let conflict = store
        .create_thread(
            &ctx_req("human", "open-weekly"),
            &keyed("Weekly maintenance", "maint/w50"),
        )
        .unwrap_err();
    assert_eq!(conflict.code(), ErrorCode::RequestConflict);
    assert_eq!(events(&store, "thread.opened").len(), 4);

    // Receipts saved before external keys hold a bare thread, which always meant "created".
    let legacy: slateyard_core::CreateThreadResult =
        serde_json::from_value(serde_json::to_value(&created.thread).unwrap()).unwrap();
    assert_eq!(legacy, created);
}

#[test]
fn invalid_external_keys_are_rejected_as_invalid_input() {
    let (_clock, mut store) = setup();
    let too_long = "k".repeat(257);
    for key in ["", "  padded", "padded ", "tab\tinside", too_long.as_str()] {
        let error = store
            .create_thread(&ctx("human"), &keyed("Weekly", key))
            .unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidInput, "{key:?}: {error}");
    }
    let longest = "k".repeat(256);
    assert!(
        store
            .create_thread(&ctx("human"), &keyed("Weekly", &longest))
            .unwrap()
            .created
    );
    assert_eq!(events(&store, "thread.opened").len(), 4);
}

#[test]
fn a_done_or_cancelled_thread_frees_its_key_for_the_next_cycle() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("board.db");
    let clock = SimClock::new();
    let ids = SimIds::new();
    let mut store = BoardStore::open(&path, clock, ids).unwrap();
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
    let week = keyed("Weekly maintenance", "maint/weekly");
    let first = store.create_thread(&ctx("human"), &week).unwrap().thread;

    // Cycle 1 finishes: the thread is released as done.
    let claimed = store
        .claim_thread(
            &ctx("codex-1"),
            &ClaimThread {
                worktree: false,
                runner: RunnerKind::None,
                ..claim_input(first.number.get(), RunnerKind::None)
            },
        )
        .unwrap();
    store
        .release_lease(
            &ctx("codex-1"),
            &ReleaseLease {
                board: BOARD.into(),
                thread: first.number,
                proof: claimed.proof,
                done: true,
                keep_session: false,
            },
        )
        .unwrap();
    let second = store.create_thread(&ctx("human"), &week).unwrap();
    assert!(second.created, "a done thread no longer holds the key");
    assert_ne!(second.thread.number, first.number);
    assert!(!store.create_thread(&ctx("human"), &week).unwrap().created);

    // Cycle 2 is cancelled.
    cancel(&mut store, second.thread.number.get(), None).unwrap();
    let third = store.create_thread(&ctx("human"), &week).unwrap();
    assert!(third.created, "a cancelled thread no longer holds the key");

    let states: Vec<_> = by_key(&store, "maint/weekly")
        .iter()
        .map(|t| t.state)
        .collect();
    assert_eq!(
        states,
        [ThreadState::Done, ThreadState::Cancelled, ThreadState::Open]
    );
    let open = store
        .list_threads(
            BOARD,
            &ThreadFilter {
                state: Some(ThreadState::Open),
                external_key: Some("maint/weekly".into()),
                ..ThreadFilter::default()
            },
        )
        .unwrap()
        .threads;
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].number, third.thread.number);

    // The partial unique index backs the transaction check: a second open thread with the
    // same key cannot be written even by hand.
    let raw = rusqlite::Connection::open(&path).unwrap();
    let duplicate = raw.execute(
        "UPDATE threads SET state = 'open' WHERE number = ?1",
        [i64::try_from(second.thread.number.get()).unwrap()],
    );
    assert!(duplicate.is_err(), "two open threads shared a key");
}

#[test]
fn concurrent_keyed_creates_open_exactly_one_thread() {
    const RACERS: usize = 8;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("board.db");
    let clock = Arc::new(SystemClock::new());
    let open = || BoardStore::open(&path, clock.clone(), Arc::new(SystemIdSource)).unwrap();
    open()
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
    // Each racer waits at the barrier, so every connection is open before any write starts.
    let barrier = Arc::new(std::sync::Barrier::new(RACERS));
    #[expect(
        clippy::needless_collect,
        reason = "every racer must be spawned before any is joined, or the barrier deadlocks"
    )]
    let handles: Vec<_> = (0..RACERS)
        .map(|_| open())
        .enumerate()
        .map(|(index, mut store)| {
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                store.create_thread(
                    &ctx(&format!("agent-{index}")),
                    &keyed(&format!("Weekly from agent {index}"), "maint/weekly"),
                )
            })
        })
        .collect();
    let results: Vec<_> = handles
        .into_iter()
        .map(|handle| handle.join().unwrap().unwrap())
        .collect();

    assert_eq!(results.iter().filter(|r| r.created).count(), 1);
    let id = &results[0].thread.id;
    assert!(
        results.iter().all(|r| &r.thread.id == id),
        "every racer got the same thread"
    );
    let store = open();
    assert_eq!(by_key(&store, "maint/weekly").len(), 1);
    assert_eq!(events(&store, "thread.opened").len(), 1);
}

fn release(
    store: &mut BoardStore,
    proof: &LeaseProof,
    done: bool,
    keep_session: bool,
) -> Vec<EffectKind> {
    store
        .release_lease(
            &ctx(&proof.actor),
            &ReleaseLease {
                board: BOARD.into(),
                thread: proof.thread_number,
                proof: proof.clone(),
                done,
                keep_session,
            },
        )
        .unwrap()
        .effects
        .into_iter()
        .map(|effect| effect.kind)
        .collect()
}

fn runner_stops(store: &BoardStore) -> usize {
    store
        .list_events_since(&EventQuery {
            kinds: vec!["effect.enqueued".into()],
            limit: 1_000,
            ..EventQuery::default()
        })
        .unwrap()
        .iter()
        .filter(|event| event.payload["kind"] == "runner_stop")
        .count()
}

#[test]
fn voluntary_t3_releases_never_wake_the_agent() {
    let (clock, mut store) = setup();
    // `release --done` on a T3 Code attempt enqueues no stop: the agent already finished.
    let done = store
        .claim_thread(&ctx("claude-1"), &claim_input(1, RunnerKind::T3))
        .unwrap();
    assert!(release(&mut store, &done.proof, true, false).is_empty());
    assert_eq!(runner_stops(&store), 0);

    // Neither does an unfinished voluntary release: the holder itself let go.
    let paused = store
        .claim_thread(&ctx("claude-2"), &claim_input(2, RunnerKind::T3))
        .unwrap();
    assert!(release(&mut store, &paused.proof, false, false).is_empty());
    assert_eq!(runner_stops(&store), 0);

    // Expiry still tells the T3 Code thread to stop.
    store
        .claim_thread(&ctx("claude-3"), &claim_input(3, RunnerKind::T3))
        .unwrap();
    clock.advance(Duration::from_secs(TTL_SECS));
    let swept = store.sweep_expired().unwrap();
    assert_eq!(swept.effects.len(), 1);
    assert_eq!(swept.effects[0].kind, EffectKind::RunnerStop);
    assert_eq!(swept.effects[0].payload["runner"], "t3");
    assert_eq!(runner_stops(&store), 1);
}

#[test]
fn completing_a_tmux_attempt_still_stops_its_session_unless_kept() {
    let (_clock, mut store) = setup();
    let first = claim(&mut store, "claude-1", 1);
    assert_eq!(
        release(&mut store, &first.proof, true, false),
        [EffectKind::RunnerStop]
    );
    let second = claim(&mut store, "claude-2", 2);
    assert!(release(&mut store, &second.proof, true, true).is_empty());
    // An unfinished tmux release stops the session too, unless kept.
    let third = claim(&mut store, "claude-3", 3);
    assert_eq!(
        release(&mut store, &third.proof, false, false),
        [EffectKind::RunnerStop]
    );
    let fourth = claim(&mut store, "claude-4", 3);
    assert!(release(&mut store, &fourth.proof, false, true).is_empty());
    // A T3 Code attempt released unfinished with `--keep-session` is left alone too.
    let fifth = store
        .claim_thread(&ctx("claude-5"), &claim_input(3, RunnerKind::T3))
        .unwrap();
    assert!(release(&mut store, &fifth.proof, false, true).is_empty());
}

// ---------------------------------------------------------------------------
// Fleet reads
// ---------------------------------------------------------------------------

fn second_board(store: &mut BoardStore) {
    store
        .init_board(
            &ctx("human"),
            &InitBoard {
                name: "alpha".into(),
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
                board: "alpha".into(),
                channel: "general".into(),
                title: "alpha one".into(),
                labels: Vec::new(),
                external_key: None,
            },
        )
        .unwrap();
}

#[test]
fn fleet_threads_span_boards_newest_update_first() {
    let (clock, mut store) = setup();
    clock.advance(Duration::from_secs(1));
    second_board(&mut store);
    clock.advance(Duration::from_secs(1));
    let a = claim(&mut store, "claude-1", 3);
    release(&mut store, &a.proof, true, true);

    let all = store.list_fleet_threads(None, &[], None).unwrap();
    let order: Vec<(String, u64)> = all
        .threads
        .iter()
        .map(|t| (t.board.clone(), t.thread.number.get()))
        .collect();
    // Thread 3 was updated last (released), then the alpha thread; the untouched demo
    // threads tie on time and sort by board name, newest number first.
    assert_eq!(order[0], (BOARD.to_owned(), 3));
    assert_eq!(order[1], ("alpha".to_owned(), 1));
    assert_eq!(order[2..], [(BOARD.to_owned(), 2), (BOARD.to_owned(), 1)]);
    assert_eq!(all.cursor, store.cursor().unwrap());

    let open = store
        .list_fleet_threads(Some(ThreadState::Open), &[], None)
        .unwrap();
    assert!(
        open.threads
            .iter()
            .all(|t| t.thread.state == ThreadState::Open)
    );
    assert_eq!(open.threads.len(), 3);
    let done = store
        .list_fleet_threads(Some(ThreadState::Done), &[], None)
        .unwrap();
    assert_eq!(done.threads.len(), 1);
    assert_eq!((open.total, done.total, all.total), (3, 1, 4));
    // Board filters apply before the limit, and the total counts every match.
    let alpha = store
        .list_fleet_threads(Some(ThreadState::Open), &["alpha".to_owned()], Some(1))
        .unwrap();
    assert_eq!(alpha.threads.len(), 1);
    assert_eq!(alpha.threads[0].board, "alpha");
    assert_eq!(alpha.total, 1);
    let demo = store
        .list_fleet_threads(None, &[BOARD.to_owned()], Some(1))
        .unwrap();
    assert_eq!((demo.threads.len(), demo.total), (1, 3));
    assert_eq!(
        store
            .list_fleet_threads(None, &[], Some(2))
            .unwrap()
            .threads
            .len(),
        2
    );
    assert_eq!(
        store
            .list_fleet_threads(None, &[], Some(0))
            .unwrap()
            .threads
            .len(),
        1
    );
}

#[test]
fn fleet_events_page_newest_first_then_poll_oldest_first() {
    let (_clock, mut store) = setup();
    second_board(&mut store);
    let latest = store
        .list_fleet_events(&EventQuery {
            limit: 2,
            ..EventQuery::default()
        })
        .unwrap();
    assert_eq!(latest.events.len(), 2);
    assert!(latest.events[0].event.seq > latest.events[1].event.seq);
    assert_eq!(latest.events[0].event.kind, "thread.opened");
    assert_eq!(latest.events[0].board.as_deref(), Some("alpha"));
    assert_eq!(latest.events[0].event.seq, latest.cursor);

    // Polling after a cursor returns only newer events, oldest first.
    let cursor = latest.cursor;
    post(&mut store, "human", 1, "note", None).unwrap();
    post(&mut store, "human", 2, "note", None).unwrap();
    let newer = store
        .list_fleet_events(&EventQuery {
            since: Some(cursor),
            limit: 80,
            ..EventQuery::default()
        })
        .unwrap();
    assert_eq!(newer.events.len(), 2);
    assert!(newer.events[0].event.seq < newer.events[1].event.seq);
    assert!(
        newer
            .events
            .iter()
            .all(|e| e.board.as_deref() == Some(BOARD))
    );

    // Board and kind filters apply to both modes.
    let alpha = store
        .list_fleet_events(&EventQuery {
            board: Some("alpha".into()),
            kinds: vec!["board.created".into()],
            limit: 80,
            ..EventQuery::default()
        })
        .unwrap();
    assert_eq!(alpha.events.len(), 1);
    // Excluded kinds are left out of both modes.
    let quiet = store
        .list_fleet_events(&EventQuery {
            since: Some(cursor),
            exclude_kinds: vec!["card.posted".into()],
            limit: 80,
            ..EventQuery::default()
        })
        .unwrap();
    assert!(quiet.events.iter().all(|e| e.event.kind != "card.posted"));
    let recent = store
        .list_fleet_events(&EventQuery {
            exclude_kinds: vec!["card.posted".into()],
            limit: 80,
            ..EventQuery::default()
        })
        .unwrap();
    assert!(!recent.events.is_empty());
    assert!(recent.events.iter().all(|e| e.event.kind != "card.posted"));
    assert_eq!(
        store
            .list_fleet_events(&EventQuery {
                board: Some("nope".into()),
                ..EventQuery::default()
            })
            .unwrap_err()
            .code(),
        ErrorCode::NotFound
    );
}

// ---------------------------------------------------------------------------
// Schedules
// ---------------------------------------------------------------------------

fn every(board: Option<&str>, name: &str, seconds: u64) -> AddSchedule {
    AddSchedule {
        board: board.map(str::to_owned),
        name: name.into(),
        every_secs: Some(seconds),
        ..AddSchedule::default()
    }
}

fn publish_runnable(store: &mut BoardStore, name: &str) {
    let source = "return function(input)\n\treturn { ok = true }\nend\n".to_owned();
    let digest = {
        use sha2::Digest as _;
        use std::fmt::Write as _;
        sha2::Sha256::digest(source.as_bytes())
            .iter()
            .fold(String::new(), |mut hex, byte| {
                write!(hex, "{byte:02x}").unwrap();
                hex
            })
    };
    store
        .publish_script_revision(
            &ctx("human"),
            &PublishScript {
                board: None,
                name: name.into(),
                kind: ScriptKind::Runnable,
                source,
                digest,
                dependencies: Vec::new(),
            },
        )
        .unwrap();
}

fn store_err(store: &mut BoardStore, input: &AddSchedule) -> ErrorCode {
    store.add_schedule(&ctx("human"), input).unwrap_err().code()
}

#[test]
#[allow(clippy::too_many_lines)]
fn schedule_crud_validates_scope_names_and_specs() {
    let (_clock, mut store) = setup();
    let now = store.now().utc_ms;
    let added = store
        .add_schedule(&ctx("human"), &every(Some(BOARD), "nightly", 60))
        .unwrap();
    assert_eq!(added.board.as_deref(), Some(BOARD));
    assert_eq!(added.spec, ScheduleSpec::Every { seconds: 60 });
    assert_eq!(added.next_run_at_ms, now + 60_000);
    assert!(added.enabled);
    assert_eq!(added.approved_by, "human");
    // The same name may live once per board and once fleet-wide.
    let fleet = store
        .add_schedule(&ctx("human"), &every(None, "nightly", 60))
        .unwrap();
    assert_eq!(fleet.board, None);
    assert_eq!(
        store
            .add_schedule(&ctx("human"), &every(Some(BOARD), "nightly", 30))
            .unwrap_err()
            .code(),
        ErrorCode::AlreadyExists
    );

    for input in [
        every(Some(BOARD), "zero", 0),
        every(Some(BOARD), "too-long", 31_622_401),
        every(Some(BOARD), "bad name", 60),
        AddSchedule {
            cron: Some("* * * *".into()),
            ..every(Some(BOARD), "both", 60)
        },
        AddSchedule {
            name: "neither".into(),
            board: Some(BOARD.into()),
            ..AddSchedule::default()
        },
        AddSchedule {
            board: Some(BOARD.into()),
            name: "bad-cron".into(),
            cron: Some("61 * * * *".into()),
            ..AddSchedule::default()
        },
        AddSchedule {
            board: Some(BOARD.into()),
            name: "bad-tz".into(),
            cron: Some("0 9 * * *".into()),
            timezone: Some("Nowhere/Land".into()),
            ..AddSchedule::default()
        },
        AddSchedule {
            timezone: Some("UTC".into()),
            ..every(Some(BOARD), "tz-on-every", 60)
        },
        AddSchedule {
            mode: Some(ScheduleMode::ProjectFanout),
            ..every(None, "fanout-without-script", 60)
        },
        AddSchedule {
            script_name: Some("tidy".into()),
            mode: Some(ScheduleMode::WorkspaceDigest),
            ..every(Some(BOARD), "digest-on-a-project", 60)
        },
    ] {
        assert_eq!(
            store_err(&mut store, &input),
            ErrorCode::InvalidInput,
            "{input:?}"
        );
    }
    assert_eq!(
        store_err(&mut store, &every(Some("nope"), "x", 60)),
        ErrorCode::NotFound
    );
    assert_eq!(
        store_err(
            &mut store,
            &AddSchedule {
                script_name: Some("missing".into()),
                ..every(Some(BOARD), "x", 60)
            }
        ),
        ErrorCode::NotFound
    );

    let board_list = store.list_schedules(Some(BOARD), false).unwrap();
    assert_eq!(board_list.schedules.len(), 1);
    let fleet_list = store.list_schedules(None, false).unwrap();
    assert_eq!(fleet_list.schedules.len(), 1);
    assert_eq!(fleet_list.schedules[0].id, fleet.id);
    assert_eq!(store.list_schedules(None, true).unwrap().schedules.len(), 2);

    let removed = store
        .remove_schedule(&ctx("human"), Some(BOARD), "nightly")
        .unwrap();
    assert!(!removed.enabled);
    assert_eq!(store.list_schedules(None, true).unwrap().schedules.len(), 1);
    assert_eq!(
        store
            .remove_schedule(&ctx("human"), Some(BOARD), "nightly")
            .unwrap_err()
            .code(),
        ErrorCode::NotFound
    );
    // A removed name can be reused.
    store
        .add_schedule(&ctx("human"), &every(Some(BOARD), "nightly", 60))
        .unwrap();
    let kinds: Vec<String> = store
        .list_events_since(&EventQuery {
            kinds: vec!["schedule.added".into(), "schedule.removed".into()],
            limit: 100,
            ..EventQuery::default()
        })
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert_eq!(
        kinds,
        [
            "schedule.added",
            "schedule.added",
            "schedule.removed",
            "schedule.added"
        ]
    );
}

#[test]
fn scripts_are_pinned_and_must_be_runnable() {
    let (_clock, mut store) = setup();
    publish_runnable(&mut store, "tidy");
    publish_runnable(&mut store, "tidy");
    let latest = store
        .add_schedule(
            &ctx("human"),
            &AddSchedule {
                script_name: Some("tidy".into()),
                ..every(Some(BOARD), "latest", 60)
            },
        )
        .unwrap();
    assert_eq!(latest.script_name.as_deref(), Some("tidy"));
    assert_eq!(latest.script_revision, Some(2));
    assert!(latest.script_digest.is_some());
    let pinned = store
        .add_schedule(
            &ctx("human"),
            &AddSchedule {
                script_name: Some("tidy".into()),
                script_revision: Some(1),
                ..every(Some(BOARD), "pinned", 60)
            },
        )
        .unwrap();
    assert_eq!(pinned.script_revision, Some(1));
}

#[test]
fn ticks_fire_once_per_slot_and_coalesce_missed_slots() {
    let (clock, mut store) = setup();
    let added = store
        .add_schedule(&ctx("human"), &every(Some(BOARD), "pulse", 60))
        .unwrap();
    assert!(
        store.tick_due_schedules().unwrap().is_empty(),
        "not due yet"
    );

    clock.advance(Duration::from_mins(1));
    let ticks = store.tick_due_schedules().unwrap();
    assert_eq!(ticks.len(), 1);
    let tick = &ticks[0];
    assert_eq!(tick.run.tick_slot_ms, added.next_run_at_ms);
    assert_eq!(tick.run.status, "emitted");
    assert_eq!(tick.event.kind, "schedule.tick");
    assert_eq!(tick.event.board_id.as_ref(), added.board_id.as_ref());
    assert_eq!(tick.event.entity_id, added.id.as_str());
    assert_eq!(tick.event.actor, "schedule:pulse");
    assert_eq!(tick.event.payload["name"], "pulse");
    assert_eq!(tick.event.payload["tick_slot_ms"], tick.run.tick_slot_ms);
    assert_eq!(tick.schedule.next_run_at_ms, added.next_run_at_ms + 60_000);
    assert_eq!(tick.schedule.last_run_status.as_deref(), Some("emitted"));
    assert!(store.tick_due_schedules().unwrap().is_empty(), "fired once");

    // Ten minutes of downtime fire one tick for the latest slot, not ten.
    clock.advance(Duration::from_secs(10 * 60 + 30));
    let ticks = store.tick_due_schedules().unwrap();
    assert_eq!(ticks.len(), 1);
    let slot = ticks[0].run.tick_slot_ms;
    let now = store.now().utc_ms;
    assert!(slot <= now && now - slot < 60_000);
    assert_eq!(
        (slot - added.next_run_at_ms) % 60_000,
        0,
        "stays on the grid"
    );
    assert!(ticks[0].schedule.next_run_at_ms > now);
    assert_eq!(events(&store, "schedule.tick").len(), 2);
    let runs = store
        .list_schedules(Some(BOARD), false)
        .unwrap()
        .recent_runs;
    assert_eq!(runs.len(), 2);
    assert!(runs[0].tick_slot_ms > runs[1].tick_slot_ms, "newest first");
}

#[test]
fn a_slot_that_already_fired_only_advances_the_schedule() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("board.db");
    let clock = SimClock::new();
    let ids = SimIds::new();
    let mut store = BoardStore::open(&path, clock.clone(), ids).unwrap();
    store
        .add_schedule(&ctx("human"), &every(None, "pulse", 60))
        .unwrap();
    clock.advance(Duration::from_mins(1));
    let fired = store.tick_due_schedules().unwrap();
    assert_eq!(fired.len(), 1);
    // Simulate a crash that lost the schedule's advance but kept the run: the slot is due
    // again, yet it must not emit a second tick.
    let raw = rusqlite::Connection::open(&path).unwrap();
    raw.execute(
        "UPDATE schedules SET next_run_at_ms = ?1",
        [fired[0].run.tick_slot_ms],
    )
    .unwrap();
    drop(raw);
    assert!(store.tick_due_schedules().unwrap().is_empty());
    assert_eq!(events(&store, "schedule.tick").len(), 1);
    let schedule = &store.list_schedules(None, false).unwrap().schedules[0];
    assert_eq!(schedule.next_run_at_ms, fired[0].run.tick_slot_ms + 60_000);
}

#[test]
fn resuming_skips_slots_missed_while_paused() {
    let (clock, mut store) = setup();
    store
        .add_schedule(&ctx("human"), &every(Some(BOARD), "pulse", 60))
        .unwrap();
    let paused = store
        .set_schedule_enabled(&ctx("human"), Some(BOARD), "pulse", false, true)
        .unwrap();
    assert!(!paused.enabled);
    clock.advance(Duration::from_hours(1));
    assert!(store.tick_due_schedules().unwrap().is_empty(), "paused");
    let resumed = store
        .set_schedule_enabled(&ctx("human"), Some(BOARD), "pulse", true, true)
        .unwrap();
    assert_eq!(resumed.next_run_at_ms, store.now().utc_ms + 60_000);
    assert!(
        store.tick_due_schedules().unwrap().is_empty(),
        "no stale tick right after resuming"
    );
    // Resuming again changes nothing.
    let again = store
        .set_schedule_enabled(&ctx("human"), Some(BOARD), "pulse", true, true)
        .unwrap();
    assert_eq!(again, resumed);
    assert_eq!(events(&store, "schedule.paused").len(), 1);
    assert_eq!(events(&store, "schedule.resumed").len(), 1);
    assert_eq!(
        store
            .set_schedule_enabled(&ctx("human"), None, "pulse", false, true)
            .unwrap_err()
            .code(),
        ErrorCode::NotFound,
        "the board schedule is not in the fleet scope"
    );
}

#[test]
fn cron_schedules_fire_on_their_civil_slots() {
    let (clock, mut store) = setup();
    // The simulated clock starts at 2026-09-21T10:13:20Z.
    let added = store
        .add_schedule(
            &ctx("human"),
            &AddSchedule {
                board: Some(BOARD.into()),
                name: "quarter".into(),
                cron: Some("*/15  *  * * *".into()),
                ..AddSchedule::default()
            },
        )
        .unwrap();
    assert_eq!(
        added.spec,
        ScheduleSpec::Cron {
            expr: "*/15 * * * *".into(),
            timezone: "UTC".into(),
        }
    );
    // 10:15:00Z.
    let quarter_past = 1_790_000_100_000;
    assert_eq!(added.next_run_at_ms, quarter_past);
    // An hour later, the 11:00 slot is the latest due one.
    clock.advance(Duration::from_hours(1));
    let ticks = store.tick_due_schedules().unwrap();
    assert_eq!(ticks.len(), 1);
    assert_eq!(ticks[0].run.tick_slot_ms, quarter_past + 45 * 60_000);
    assert_eq!(ticks[0].schedule.next_run_at_ms, quarter_past + 60 * 60_000);
}

#[test]
fn fleet_ticks_have_no_board_and_reach_unfiltered_queries() {
    let (clock, mut store) = setup();
    store
        .add_schedule(&ctx("human"), &every(None, "fleet", 60))
        .unwrap();
    clock.advance(Duration::from_mins(1));
    let ticks = store.tick_due_schedules().unwrap();
    assert_eq!(ticks[0].event.board_id, None);
    // Unfiltered event queries (and so `wait --event schedule.tick`) see the tick.
    let unfiltered = events(&store, "schedule.tick");
    assert_eq!(unfiltered.len(), 1);
    let json = serde_json::to_value(&unfiltered[0]).unwrap();
    assert!(json.get("board_id").is_none(), "fleet events omit board_id");
    // A board filter does not.
    assert!(
        store
            .list_events_since(&EventQuery {
                board: Some(BOARD.into()),
                kinds: vec!["schedule.tick".into()],
                ..EventQuery::default()
            })
            .unwrap()
            .is_empty()
    );
    let fleet = store
        .list_fleet_events(&EventQuery {
            kinds: vec!["schedule.tick".into()],
            limit: 10,
            ..EventQuery::default()
        })
        .unwrap();
    assert_eq!(fleet.events[0].board, None);
    // The hook dispatcher reads past fleet events without failing.
    let hook_events = store.hook_events_since(EventSeq::new(0), 1_000).unwrap();
    assert!(hook_events.iter().any(|e| e.event.board_id.is_none()));
}

#[test]
fn failed_schedule_runs_need_attention_until_a_run_succeeds() {
    let (clock, mut store) = setup();
    publish_runnable(&mut store, "tidy");
    store
        .add_schedule(
            &ctx("human"),
            &AddSchedule {
                script_name: Some("tidy".into()),
                ..every(Some(BOARD), "tidy", 60)
            },
        )
        .unwrap();
    let failing = |store: &mut BoardStore| {
        clock.advance(Duration::from_mins(1));
        let tick = store.tick_due_schedules().unwrap().remove(0);
        assert_ne!(
            tick.schedule.last_run_status.as_deref(),
            Some("emitted"),
            "scripted ticks wait for the run"
        );
        assert_eq!(store.pending_schedule_runs().unwrap().len(), 1);
        tick.run
    };
    let first = failing(&mut store);
    store
        .finish_schedule_run(&first.id, "failed", Some("boom"), 0, None)
        .unwrap();
    assert!(store.pending_schedule_runs().unwrap().is_empty());
    assert_eq!(
        store
            .finish_schedule_run(&first.id, "succeeded", None, 0, None)
            .unwrap_err()
            .code(),
        ErrorCode::AlreadyExists,
        "a run finishes once"
    );
    let second = failing(&mut store);
    store
        .finish_schedule_run(&second.id, "failed", Some("boom again"), 0, None)
        .unwrap();
    let attention: Vec<_> = store
        .status_snapshot(None)
        .unwrap()
        .attention
        .into_iter()
        .filter(|item| item.kind == AttentionKind::ScheduleFailed)
        .collect();
    assert_eq!(attention.len(), 1, "one item per schedule: {attention:?}");
    assert_eq!(attention[0].board.as_deref(), Some(BOARD));
    assert!(attention[0].summary.contains("boom again"));
    assert!(attention[0].summary.contains("2 failures"));
    assert_eq!(
        store
            .status_snapshot(Some(BOARD))
            .unwrap()
            .attention
            .iter()
            .filter(|item| item.kind == AttentionKind::ScheduleFailed)
            .count(),
        1
    );
    let schedule = &store.list_schedules(Some(BOARD), false).unwrap().schedules[0];
    assert_eq!(schedule.last_run_status.as_deref(), Some("failed"));
    assert_eq!(schedule.last_error.as_deref(), Some("boom again"));

    let third = failing(&mut store);
    store
        .finish_schedule_run(&third.id, "succeeded", None, 2, None)
        .unwrap();
    assert!(
        store
            .status_snapshot(None)
            .unwrap()
            .attention
            .iter()
            .all(|item| item.kind != AttentionKind::ScheduleFailed)
    );
    assert_eq!(events(&store, "schedule.ran").len(), 3);
}

#[test]
fn fleet_schedule_failures_are_labelled_and_removed_schedules_are_quiet() {
    let (clock, mut store) = setup();
    store
        .add_schedule(&ctx("human"), &every(None, "fleet", 60))
        .unwrap();
    clock.advance(Duration::from_mins(1));
    let tick = store.tick_due_schedules().unwrap().remove(0);
    store
        .finish_schedule_run(&tick.run.id, "failed", Some("broken"), 0, None)
        .unwrap();
    let attention = store.status_snapshot(None).unwrap().attention;
    let item = attention
        .iter()
        .find(|item| item.kind == AttentionKind::ScheduleFailed)
        .unwrap();
    assert_eq!(item.board, None);
    assert!(
        store
            .status_snapshot(Some(BOARD))
            .unwrap()
            .attention
            .iter()
            .all(|item| item.kind != AttentionKind::ScheduleFailed),
        "a board filter leaves fleet schedules out"
    );
    store.remove_schedule(&ctx("human"), None, "fleet").unwrap();
    assert!(
        store
            .status_snapshot(None)
            .unwrap()
            .attention
            .iter()
            .all(|item| item.kind != AttentionKind::ScheduleFailed)
    );
}

fn cancel(
    store: &mut BoardStore,
    thread: u64,
    reason: Option<&str>,
) -> Result<Cancelled, slateyard_core::CoreError> {
    store.cancel_thread(
        &ctx("human"),
        &CancelThread {
            board: BOARD.into(),
            thread: n(thread),
            reason: reason.map(str::to_owned),
        },
    )
}

fn reopen(
    store: &mut BoardStore,
    thread: u64,
) -> Result<slateyard_model::Thread, slateyard_core::CoreError> {
    store.reopen_thread(
        &ctx("human"),
        &ReopenThread {
            board: BOARD.into(),
            thread: n(thread),
        },
    )
}

#[test]
fn cancel_and_reopen_move_a_thread_out_of_and_back_into_the_queue() {
    let (clock, mut store) = setup();
    post(&mut store, "claude-1", 1, "question", None).unwrap();
    clock.advance(Duration::from_secs(1));

    let cancelled = cancel(&mut store, 1, Some("  superseded by #2 ")).unwrap();
    assert_eq!(cancelled.thread.state, ThreadState::Cancelled);
    assert_eq!(cancelled.thread.updated_at_ms, store.now().utc_ms);
    assert!(cancelled.expired.is_none());
    assert!(cancelled.effects.is_empty());
    let logged = events(&store, "thread.cancelled");
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].actor, "human");
    assert_eq!(logged[0].thread_number, Some(n(1)));
    assert_eq!(logged[0].payload, json!({ "reason": "superseded by #2" }));

    // The thread leaves the queue, the attention list, and the open count.
    let refused = store
        .claim_thread(&ctx("claude-1"), &claim_input(1, RunnerKind::None))
        .unwrap_err();
    assert_eq!(refused.code(), ErrorCode::InvalidInput);
    assert!(refused.to_string().contains("cancelled"), "{refused}");
    let next = ClaimThread {
        thread: None,
        ..claim_input(1, RunnerKind::None)
    };
    let claimed = store.claim_thread(&ctx("claude-1"), &next).unwrap();
    assert_eq!(
        claimed.thread,
        n(2),
        "claim --next skips a cancelled thread"
    );
    assert!(store.status_snapshot(None).unwrap().attention.is_empty());
    let totals = store.workspace_stats(&[], 1).unwrap().totals;
    assert_eq!((totals.threads_open, totals.threads_cancelled), (2, 1));

    // Like a done thread, it still takes notes and labels.
    post(&mut store, "claude-1", 1, "note", None).unwrap();

    // Cancelling again changes nothing, not even the update time.
    let before = store.cursor().unwrap();
    let updated = store.get_thread(BOARD, n(1)).unwrap().thread.updated_at_ms;
    clock.advance(Duration::from_secs(1));
    let again = cancel(&mut store, 1, Some("other reason")).unwrap();
    assert_eq!(again.thread.state, ThreadState::Cancelled);
    assert_eq!(again.thread.updated_at_ms, updated);
    assert_eq!(store.cursor().unwrap(), before);

    let reopened = reopen(&mut store, 1).unwrap();
    assert_eq!(reopened.state, ThreadState::Open);
    assert_eq!(reopened.updated_at_ms, store.now().utc_ms);
    let logged = events(&store, "thread.reopened");
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].payload, json!({ "previous_state": "cancelled" }));
    assert_eq!(
        store.status_snapshot(None).unwrap().attention.len(),
        1,
        "an unanswered question asks for attention again"
    );

    let before = store.cursor().unwrap();
    assert_eq!(reopen(&mut store, 1).unwrap(), reopened);
    assert_eq!(store.cursor().unwrap(), before);
    let claimed = store.claim_thread(&ctx("codex-2"), &next).unwrap();
    assert_eq!(claimed.thread, n(1), "a reopened thread is claimable again");
}

#[test]
fn cancel_refuses_a_live_lease_and_expires_a_dead_one_first() {
    let (clock, mut store) = setup();
    let held = claim(&mut store, "claude-1", 1);
    let before = store.cursor().unwrap();
    let error = cancel(&mut store, 1, None).unwrap_err();
    assert_eq!(error.code(), ErrorCode::LeaseHeld);
    assert_eq!(error.details().unwrap()["holder"], "claude-1");
    assert_eq!(store.cursor().unwrap(), before);
    renew(&mut store, &held.proof).unwrap();

    clock.advance(Duration::from_secs(TTL_SECS));
    let cancelled = cancel(&mut store, 1, None).unwrap();
    assert_eq!(cancelled.thread.state, ThreadState::Cancelled);
    assert!(cancelled.thread.active_lease.is_none());
    let expired = cancelled.expired.unwrap();
    assert_eq!(expired.attempt_id, held.proof.attempt_id);
    assert_eq!(expired.disposition, AttemptDisposition::Expired);
    assert!(expired.grant_revoked_at_ms.is_some());
    let kinds: Vec<_> = cancelled.effects.iter().map(|e| e.kind).collect();
    assert_eq!(kinds, [EffectKind::RunnerStop]);

    let log = store
        .list_events_since(&EventQuery {
            kinds: vec!["lease.expired".into(), "thread.cancelled".into()],
            limit: 10,
            ..EventQuery::default()
        })
        .unwrap();
    let kinds: Vec<_> = log.iter().map(|event| event.kind.as_str()).collect();
    assert_eq!(kinds, ["lease.expired", "thread.cancelled"]);
    assert_eq!(log[0].payload["cause"], "cancel");
    assert_eq!(log[1].payload, json!({}), "no reason was given");
    assert!(store.sweep_expired().unwrap().expired.is_empty());

    // Reopening does not revive the old lease, but its holder can resume the work.
    reopen(&mut store, 1).unwrap();
    assert_eq!(
        renew(&mut store, &held.proof).unwrap_err().code(),
        ErrorCode::LeaseExpired
    );
    let resumed = store
        .claim_thread(
            &ctx("claude-1"),
            &ClaimThread {
                resume: true,
                ..claim_input(1, RunnerKind::None)
            },
        )
        .unwrap();
    assert_eq!(
        resumed.prior_attempt.unwrap().attempt_id,
        expired.attempt_id
    );
    assert!(resumed.proof.epoch > held.proof.epoch);
}

#[test]
fn a_done_thread_cannot_be_cancelled_but_can_be_reopened() {
    let (_clock, mut store) = setup();
    let held = claim(&mut store, "claude-1", 1);
    release(&mut store, &held.proof, true, false);
    let error = cancel(&mut store, 1, None).unwrap_err();
    assert_eq!(error.code(), ErrorCode::InvalidInput);
    assert!(error.to_string().contains("thread 1 is done"), "{error}");
    assert!(events(&store, "thread.cancelled").is_empty());

    assert_eq!(reopen(&mut store, 1).unwrap().state, ThreadState::Open);
    assert_eq!(
        events(&store, "thread.reopened")[0].payload,
        json!({ "previous_state": "done" })
    );
    assert!(post(&mut store, "claude-1", 1, "status", Some(&held.proof)).is_err());
    claim(&mut store, "codex-2", 1);
}

#[test]
fn cancel_reasons_are_bounded_and_unknown_threads_are_reported() {
    let (_clock, mut store) = setup();
    let too_long = "r".repeat(513);
    for reason in ["", "   ", "two\nlines", too_long.as_str()] {
        let error = cancel(&mut store, 1, Some(reason)).unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidInput, "{reason:?}: {error}");
    }
    assert_eq!(
        store.get_thread(BOARD, n(1)).unwrap().thread.state,
        ThreadState::Open
    );
    cancel(&mut store, 1, Some(&"r".repeat(512))).unwrap();
    assert_eq!(
        cancel(&mut store, 99, None).unwrap_err().code(),
        ErrorCode::NotFound
    );
    assert_eq!(
        reopen(&mut store, 99).unwrap_err().code(),
        ErrorCode::NotFound
    );
}

#[test]
fn reopening_names_the_open_thread_that_took_over_the_external_key() {
    let (_clock, mut store) = setup();
    let week = keyed("Weekly", "maint/weekly");
    let first = store.create_thread(&ctx("human"), &week).unwrap().thread;
    cancel(&mut store, first.number.get(), None).unwrap();
    let second = store.create_thread(&ctx("human"), &week).unwrap().thread;

    let before = store.cursor().unwrap();
    let error = reopen(&mut store, first.number.get()).unwrap_err();
    assert_eq!(error.code(), ErrorCode::AlreadyExists);
    assert!(
        error
            .to_string()
            .contains(&format!("thread {} is already open", second.number)),
        "{error}"
    );
    assert_eq!(
        error.details().unwrap(),
        json!({
            "thread": first.number,
            "holder": second.number,
            "external_key": "maint/weekly",
        })
    );
    assert_eq!(store.cursor().unwrap(), before);

    // Once the newer thread is closed, the key is free and the older one can come back.
    cancel(&mut store, second.number.get(), None).unwrap();
    reopen(&mut store, first.number.get()).unwrap();
    let existing = store.create_thread(&ctx("human"), &week).unwrap();
    assert!(!existing.created);
    assert_eq!(existing.thread.number, first.number);
}

#[test]
fn cancel_and_reopen_retries_replay_the_saved_result() {
    let (_clock, mut store) = setup();
    let input = CancelThread {
        board: BOARD.into(),
        thread: n(1),
        reason: Some("stale".into()),
    };
    let cancelled = store
        .cancel_thread(&ctx_req("human", "cancel-1"), &input)
        .unwrap();
    let target = ReopenThread {
        board: BOARD.into(),
        thread: n(1),
    };
    let reopened = store
        .reopen_thread(&ctx_req("human", "reopen-1"), &target)
        .unwrap();
    let before = store.cursor().unwrap();

    // The late retry reports its own result and does not cancel the reopened thread.
    let replay = store
        .cancel_thread(&ctx_req("human", "cancel-1"), &input)
        .unwrap();
    assert_eq!(replay, cancelled);
    assert_eq!(
        store.get_thread(BOARD, n(1)).unwrap().thread.state,
        ThreadState::Open
    );
    cancel(&mut store, 1, None).unwrap();
    let replay = store
        .reopen_thread(&ctx_req("human", "reopen-1"), &target)
        .unwrap();
    assert_eq!(replay, reopened);
    assert_eq!(
        store.get_thread(BOARD, n(1)).unwrap().thread.state,
        ThreadState::Cancelled
    );
    assert_eq!(
        store.cursor().unwrap().get(),
        before.get().checked_add(1).unwrap(),
        "only the plain cancel wrote an event"
    );

    let changed = CancelThread {
        reason: None,
        ..input
    };
    let conflict = store.cancel_thread(&ctx_req("human", "cancel-1"), &changed);
    assert_eq!(conflict.unwrap_err().code(), ErrorCode::RequestConflict);
    let conflict = store.reopen_thread(&ctx_req("human", "cancel-1"), &target);
    assert_eq!(conflict.unwrap_err().code(), ErrorCode::RequestConflict);
}
