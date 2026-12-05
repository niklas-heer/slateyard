//! Latchrun end to end: a real daemon on a real socket, with the Latchrun service replaced by
//! [`MockLatchrunClient`] so no credentials or Latchrun install are needed.

#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "test fixtures should fail loudly"
)]

mod support;

use std::sync::Arc;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use slateyard_api::AttentionItem;
use slateyard_client::{
    AddLatchrunAliasParams, ExecLatchrunParams, InitBoardParams, SlateyardClient,
};
use slateyard_daemon::{Daemon, DaemonConfig, LatchrunClient, MockLatchrunClient, default_actor};
use slateyard_latchrun::{LatchrunSessionSummary, MockSubmit, OperationStatus};
use slateyard_model::{ErrorCode, LatchrunExecResult, LeaseProof, RequestId, RunnerKind};
use support::{Harness, api_code, claim, thread_number};

const BOARD: &str = "app";
const AGENT: &str = "claude-1";
const SECRET_ARG: &str = "--token=hunter2";

/// A daemon served on its own thread and runtime, stopped by `shutdown` on drop.
struct InProcessDaemon {
    harness: Harness,
    mock: Arc<MockLatchrunClient>,
    server: Option<JoinHandle<()>>,
}

impl InProcessDaemon {
    fn start() -> Self {
        let harness = Harness::new();
        let config = DaemonConfig {
            socket_path: harness.socket.clone(),
            db_path: harness.db.clone(),
            worktrees_root: harness.worktrees.clone(),
            proofs_dir: harness.root().join("data").join("proofs"),
            tmux_socket: harness.tmux_socket.clone(),
            tmux_config: Some("/dev/null".into()),
            t3_program: harness.root().join("no-t3"),
            t3_base_dir: None,
            sweep_interval: Duration::from_millis(100),
            default_actor: default_actor(None),
            lua_worker: harness.lua_worker.clone(),
            latchrun_runtime_dir: harness.root().join("no-latchrun"),
        };
        let mock = Arc::new(MockLatchrunClient::new());
        let client: Arc<dyn LatchrunClient + Send + Sync> = Arc::<MockLatchrunClient>::clone(&mock);
        let (ready, started) = mpsc::channel();
        let server = thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("runtime");
            runtime.block_on(async move {
                let daemon = Daemon::start_with_latchrun(config, client)
                    .await
                    .expect("start daemon");
                ready.send(()).expect("signal ready");
                daemon.serve(std::future::pending()).await.expect("serve");
            });
        });
        started
            .recv_timeout(support::READY_TIMEOUT)
            .expect("daemon started");
        Self {
            harness,
            mock,
            server: Some(server),
        }
    }

    fn client(&self, actor: &str) -> SlateyardClient {
        self.harness.client().with_actor(Some(actor.to_owned()))
    }
}

impl Drop for InProcessDaemon {
    fn drop(&mut self) {
        let _ = self.harness.client().shutdown();
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
    }
}

/// A board with one open thread claimed by [`AGENT`], plus an approved alias.
fn claimed_board(daemon: &InProcessDaemon) -> LeaseProof {
    let human = daemon.client("human");
    human
        .init_board(InitBoardParams {
            name: BOARD.to_owned(),
            repo_root: None,
            git_common_dir: None,
            default_channel: None,
        })
        .expect("init board");
    let alias = human
        .add_latchrun_alias(AddLatchrunAliasParams {
            board: BOARD.to_owned(),
            name: "deploy".to_owned(),
            session: "work".to_owned(),
            argv: vec![
                "/usr/bin/make".to_owned(),
                "deploy".to_owned(),
                SECRET_ARG.to_owned(),
            ],
            worktree_root_prefix: None,
        })
        .expect("add alias");
    assert_eq!(alias.approved_by, "human");

    let agent = daemon.client(AGENT);
    agent
        .create_thread(BOARD, "general", "ship it", Vec::new())
        .expect("create thread");
    agent
        .claim_thread(claim(BOARD, 1, AGENT, RunnerKind::None, false))
        .expect("claim")
        .proof
}

fn exec(daemon: &InProcessDaemon, proof: &LeaseProof) -> LatchrunExecResult {
    daemon
        .client(AGENT)
        .exec_latchrun(ExecLatchrunParams {
            board: BOARD.to_owned(),
            thread: thread_number(1),
            alias: "deploy".to_owned(),
            proof: proof.clone(),
        })
        .expect("exec")
        .outcome
}

fn attention(daemon: &InProcessDaemon, kind: &str) -> Vec<AttentionItem> {
    daemon
        .client("human")
        .status(Some(BOARD))
        .expect("status")
        .attention
        .into_iter()
        .filter(|item| item.kind == kind)
        .collect()
}

#[test]
fn aliases_are_listed_and_a_lease_holder_runs_one_exactly() {
    let daemon = InProcessDaemon::start();
    daemon
        .mock
        .add_session(LatchrunSessionSummary::active("work"));
    let proof = claimed_board(&daemon);

    let aliases = daemon
        .client("human")
        .list_latchrun_aliases(BOARD)
        .expect("list aliases");
    assert_eq!(aliases.len(), 1);
    assert_eq!(
        aliases.first().map(|alias| alias.name.as_str()),
        Some("deploy")
    );

    daemon
        .mock
        .push_submit(MockSubmit::Complete { exit_code: 7 });
    assert_eq!(
        exec(&daemon, &proof),
        LatchrunExecResult::Completed { exit_code: 7 }
    );
    let submissions = daemon.mock.submissions();
    let submitted = submissions.first().expect("one submission");
    assert_eq!(submissions.len(), 1);
    assert_eq!(submitted.session, "work");
    assert_eq!(
        submitted.argv,
        ["/usr/bin/make", "deploy", SECRET_ARG].map(str::to_owned)
    );
    assert!(submitted.operation_id.starts_with("sy-"));

    // Someone without the lease cannot run it.
    let error = daemon
        .client("intruder")
        .exec_latchrun(ExecLatchrunParams {
            board: BOARD.to_owned(),
            thread: thread_number(1),
            alias: "deploy".to_owned(),
            proof,
        })
        .expect_err("a borrowed proof is refused");
    assert_ne!(api_code(&error), ErrorCode::Internal);
    assert_eq!(daemon.mock.submissions().len(), 1);

    // Nothing the board stores or reports carries the command line.
    let human = daemon.client("human");
    let detail = human
        .get_thread(BOARD, thread_number(1))
        .expect("thread detail");
    let status = human.status(Some(BOARD)).expect("status");
    for text in [format!("{detail:?}"), format!("{status:?}")] {
        assert!(!text.contains("hunter2"), "secret leaked: {text}");
    }
}

#[test]
fn a_policy_refusal_posts_a_card_that_waits_for_a_human() {
    let daemon = InProcessDaemon::start();
    daemon
        .mock
        .add_session(LatchrunSessionSummary::active("work"));
    let proof = claimed_board(&daemon);

    daemon.mock.push_submit(MockSubmit::PolicyDenied {
        reason: "outside the session scope".to_owned(),
    });
    let result = daemon
        .client(AGENT)
        .exec_latchrun(ExecLatchrunParams {
            board: BOARD.to_owned(),
            thread: thread_number(1),
            alias: "deploy".to_owned(),
            proof,
        })
        .expect("exec");
    assert!(matches!(
        result.outcome,
        LatchrunExecResult::PolicyDenied { .. }
    ));
    let card = result.policy_denied_card.expect("policy_denied card");
    assert_eq!(card.card_type, "policy_denied");
    assert_eq!(card.actor, AGENT);
    assert_eq!(card.data["alias"], "deploy");
    assert_eq!(card.data["operation_id"], result.operation_id.as_str());

    let items = attention(&daemon, "policy_denied");
    let item = items.first().expect("policy_denied attention item");
    assert_eq!(item.thread, Some(thread_number(1)));
    assert!(item.summary.contains("deploy"), "{item:?}");
    assert!(!item.summary.contains("hunter2"), "{item:?}");
}

#[test]
fn a_lost_reply_leaves_an_unresolved_effect_and_is_never_resubmitted() {
    let daemon = InProcessDaemon::start();
    daemon
        .mock
        .add_session(LatchrunSessionSummary::active("work"));
    let proof = claimed_board(&daemon);

    daemon.mock.push_submit(MockSubmit::LostReply {
        status: OperationStatus::InFlight,
    });
    let agent = daemon
        .client(AGENT)
        .with_request_id(Some(RequestId::new("deploy-1").expect("request id")));
    let params = ExecLatchrunParams {
        board: BOARD.to_owned(),
        thread: thread_number(1),
        alias: "deploy".to_owned(),
        proof,
    };
    let first = agent.exec_latchrun(params.clone()).expect("exec");
    assert!(matches!(
        first.outcome,
        LatchrunExecResult::UnknownOutcome { .. }
    ));

    // A retry with the same request ID replays the recorded outcome instead of running again.
    let retry = agent.exec_latchrun(params).expect("retry");
    assert_eq!(retry.operation_id, first.operation_id);
    assert!(matches!(
        retry.outcome,
        LatchrunExecResult::UnknownOutcome { .. }
    ));
    assert_eq!(daemon.mock.submissions().len(), 1);

    let items = attention(&daemon, "unresolved_effect");
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(
        items.first().and_then(|item| item.thread),
        Some(thread_number(1))
    );
}

#[test]
fn status_and_doctor_report_latchrun_sessions() {
    let daemon = InProcessDaemon::start();
    let human = daemon.client("human");

    // No aliases yet: an unreachable Latchrun is fine.
    daemon.mock.set_available(false);
    let check = latchrun_check(&human);
    assert!(check.ok, "{check:?}");

    daemon.mock.set_available(true);
    let mut session = LatchrunSessionSummary::active("work");
    session.unattended = true;
    daemon.mock.add_session(session);
    claimed_board(&daemon);

    let status = human.status(Some(BOARD)).expect("status");
    let names: Vec<_> = status
        .latchrun_sessions
        .iter()
        .map(|session| (session.name.as_str(), session.unattended))
        .collect();
    assert_eq!(names, [("work", true)]);
    assert_eq!(human.list_latchrun_sessions().expect("sessions").len(), 1);
    assert!(latchrun_check(&human).ok);

    // Once aliases exist, a missing Latchrun is a real problem, but status keeps working.
    daemon.mock.set_available(false);
    assert!(!latchrun_check(&human).ok);
    let status = human.status(Some(BOARD)).expect("status without Latchrun");
    assert!(status.latchrun_sessions.is_empty());
    assert_eq!(
        api_code(&human.list_latchrun_sessions().expect_err("service down")),
        ErrorCode::Unavailable
    );

    human
        .remove_latchrun_alias(BOARD, "deploy")
        .expect("remove alias");
    assert!(human.list_latchrun_aliases(BOARD).expect("list").is_empty());
    assert!(latchrun_check(&human).ok);
}

fn latchrun_check(client: &SlateyardClient) -> slateyard_api::DoctorCheck {
    client
        .doctor()
        .expect("doctor")
        .into_iter()
        .find(|check| check.name == "latchrun")
        .expect("latchrun doctor check")
}
