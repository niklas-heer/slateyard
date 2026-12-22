//! Request handling.
//!
//! Database work runs on the store actor in short transactions. Git and tmux work runs on
//! Tokio's blocking pool between those transactions, guided by the durable effect intents the
//! store persisted first: an intent is admitted, the external action runs, and the outcome is
//! recorded as `succeeded` or `failed`.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use slateyard_api::{
    ActiveThreadStatus, ApiError, AttentionItem, DoctorCheck, PROTOCOL_VERSION, Request,
    RequestEnvelope, Response,
};
use slateyard_core::{
    AddHook, AddLatchrunAlias, AddSchedule, AddSchema, Admission, BoardStore, CancelThread,
    ClaimThread, Claimed, CreateChannel, CreateThread, EventQuery, InitBoard, LabelThread,
    PostCard, ReleaseLease, RenewLease, ReopenThread, SYSTEM_ACTOR, SystemClock, ThreadFilter,
    WriteContext,
};
use slateyard_model::{
    AttemptDisposition, AttemptId, Board, EffectIntent, EffectKind, EffectStatus, ErrorCode,
    EventSeq, LeaseProof, RequestId, RunnerKind, RunnerOptions, SessionHandle, SessionState,
    ThreadNumber, ThreadState, WorktreeBinding,
};
use slateyard_workbench::{
    NoneBackend, SessionBackend, SessionStartSpec, T3Backend, TmuxBackend, WorkbenchError,
    WorktreeManager, WorktreeProvisionSpec, tmux_session_name,
};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::error::{core_error, internal, invalid, unavailable, workbench_error};
use crate::store::StoreHandle;

mod latchrun;
mod schedules;
mod scripts;

use latchrun::ExecRequest;
pub use latchrun::LatchrunHandle;
use schedules::fleet_event_query;
use scripts::{PublishRequest, RunRequest};

/// Everything a request handler needs. Shared by all connections.
#[derive(Debug)]
pub struct Service {
    store: StoreHandle,
    cursor: watch::Receiver<EventSeq>,
    shutdown: watch::Receiver<bool>,
    worktrees: WorktreeManager,
    runners: Runners,
    proofs_dir: PathBuf,
    socket_path: PathBuf,
    default_actor: String,
    db_path: PathBuf,
    clock: Arc<SystemClock>,
    lua_worker: PathBuf,
    latchrun: LatchrunHandle,
}

/// Construction parameters for [`Service`].
#[derive(Debug)]
pub struct ServiceParts {
    /// Store actor handle.
    pub store: StoreHandle,
    /// Event cursor feed from the store actor.
    pub cursor: watch::Receiver<EventSeq>,
    /// Becomes `true` when the daemon is shutting down.
    pub shutdown: watch::Receiver<bool>,
    /// Managed worktree root.
    pub worktrees: WorktreeManager,
    /// Dedicated tmux backend.
    pub tmux: TmuxBackend,
    /// T3 Code thread backend.
    pub t3: T3Backend,
    /// Directory for proofs of runner sessions without a worktree.
    pub proofs_dir: PathBuf,
    /// Daemon Unix socket path exported to managed runner sessions.
    pub socket_path: PathBuf,
    /// Actor for requests that do not name one.
    pub default_actor: String,
    /// Board database, opened read-only for script snapshots.
    pub db_path: PathBuf,
    /// Clock shared with the store, so snapshots judge leases by the same time.
    pub clock: Arc<SystemClock>,
    /// Confined Lua worker executable.
    pub lua_worker: PathBuf,
    /// Client for the local Latchrun service.
    pub latchrun: LatchrunHandle,
}

/// Every runner backend, so each session is handled by the backend that started it.
#[derive(Debug, Clone)]
struct Runners {
    tmux: TmuxBackend,
    t3: T3Backend,
}

impl Runners {
    fn get(&self, kind: RunnerKind) -> &dyn SessionBackend {
        match kind {
            RunnerKind::None => &NoneBackend,
            RunnerKind::Tmux => &self.tmux,
            RunnerKind::T3 => &self.t3,
        }
    }
}

/// Terminal lines shown in a runner session's status preview.
const SESSION_PREVIEW_LINES: u16 = 8;

/// How long a claim retry waits for worktree or runner effects that an earlier request for
/// the same attempt is still running.
const CLAIM_SETTLE_TIMEOUT: Duration = Duration::from_mins(1);

/// Parameters of a `runner_stop` intent.
#[derive(Debug, Deserialize)]
struct StopParams {
    #[serde(default)]
    session: Option<SessionHandle>,
    #[serde(default)]
    board: Option<String>,
    #[serde(default)]
    thread: Option<ThreadNumber>,
    #[serde(default)]
    attempt_id: Option<AttemptId>,
    #[serde(default)]
    runner: Option<RunnerKind>,
}

impl StopParams {
    /// The session to stop: the attached handle, or else the deterministic tmux session
    /// name, so a session whose handle was never recorded (a crash or an expiry before
    /// `attach_session` committed) is still stopped.
    fn handle(self) -> Result<Option<SessionHandle>, WorkbenchError> {
        if let Some(handle) = self.session {
            return Ok(Some(handle));
        }
        match (self.runner, self.board, self.thread, self.attempt_id) {
            (Some(RunnerKind::Tmux), Some(board), Some(thread), Some(attempt_id)) => {
                deterministic_session(&board, thread, attempt_id).map(Some)
            }
            _ => Ok(None),
        }
    }
}

/// Parameters of a `worktree_provision` intent.
#[derive(Debug, Deserialize)]
struct ProvisionParams {
    board: String,
    repo_root: String,
    git_common_dir: String,
    #[serde(default)]
    base_commit: Option<String>,
    #[serde(default)]
    resolved_base_commit: Option<String>,
}

/// Parameters of a `runner_start` intent.
#[derive(Debug, Deserialize)]
struct StartParams {
    runner: RunnerKind,
    #[serde(default)]
    command: Vec<String>,
    #[serde(default)]
    runner_options: RunnerOptions,
    #[serde(default)]
    title: Option<String>,
}

impl Service {
    /// Assemble a service.
    #[must_use]
    pub fn new(parts: ServiceParts) -> Self {
        Self {
            store: parts.store,
            cursor: parts.cursor,
            shutdown: parts.shutdown,
            worktrees: parts.worktrees,
            runners: Runners {
                tmux: parts.tmux,
                t3: parts.t3,
            },
            proofs_dir: parts.proofs_dir,
            socket_path: parts.socket_path,
            default_actor: parts.default_actor,
            db_path: parts.db_path,
            clock: parts.clock,
            lua_worker: parts.lua_worker,
            latchrun: parts.latchrun,
        }
    }

    /// Answer one request.
    ///
    /// # Errors
    /// Returns the structured wire error for a rejected or failed request.
    #[expect(
        clippy::too_many_lines,
        reason = "one arm per protocol request keeps the dispatch table in one place"
    )]
    pub async fn handle(&self, envelope: RequestEnvelope) -> Result<Response, ApiError> {
        let RequestEnvelope {
            actor,
            request_id,
            request,
            ..
        } = envelope;
        match request {
            Request::Ping => {
                let (instance_id, cursor) = self
                    .store
                    .run(|store| Ok((store.instance_id()?, store.cursor()?)))
                    .await?;
                Ok(Response::Pong {
                    instance_id,
                    cursor,
                })
            }
            Request::InitBoard {
                name,
                repo_root,
                git_common_dir,
                default_channel,
            } => {
                let ctx = self.context(actor, request_id, None)?;
                let input = InitBoard {
                    name,
                    repo_root,
                    git_common_dir,
                    default_channel,
                };
                let init = self
                    .store
                    .run(move |store| store.init_board(&ctx, &input))
                    .await?;
                Ok(Response::Board {
                    board: init.board,
                    default_channel: init.default_channel,
                })
            }
            Request::ListBoards => {
                let boards = self.store.run(|store| store.list_boards()).await?;
                Ok(Response::Boards { boards })
            }
            Request::CreateChannel {
                board,
                name,
                default_schema_id,
            } => {
                let ctx = self.context(actor, request_id, None)?;
                let input = CreateChannel {
                    board,
                    name,
                    default_schema_id,
                };
                let channel = self
                    .store
                    .run(move |store| store.create_channel(&ctx, &input))
                    .await?;
                Ok(Response::Channel { channel })
            }
            Request::ListChannels { board } => {
                let channels = self
                    .store
                    .run(move |store| store.list_channels(&board))
                    .await?;
                Ok(Response::Channels { channels })
            }
            Request::AddSchema {
                board,
                card_type,
                schema,
            } => {
                let ctx = self.context(actor, request_id, None)?;
                let input = AddSchema {
                    board,
                    card_type,
                    schema,
                };
                let schema = self
                    .store
                    .run(move |store| store.add_schema(&ctx, &input))
                    .await?;
                Ok(Response::Schema { schema })
            }
            Request::ListSchemas { board } => {
                let schemas = self
                    .store
                    .run(move |store| store.list_schemas(&board))
                    .await?;
                Ok(Response::Schemas { schemas })
            }
            Request::CreateThread {
                board,
                channel,
                title,
                labels,
                external_key,
            } => {
                let ctx = self.context(actor, request_id, None)?;
                let input = CreateThread {
                    board,
                    channel,
                    title,
                    labels,
                    external_key,
                };
                let result = self
                    .store
                    .run(move |store| store.create_thread(&ctx, &input))
                    .await?;
                Ok(Response::Thread {
                    thread: result.thread,
                    created: Some(result.created),
                })
            }
            Request::ListThreads {
                board,
                channel,
                state,
                label,
                external_key,
            } => {
                let filter = ThreadFilter {
                    channel,
                    state,
                    label,
                    external_key,
                };
                let list = self
                    .store
                    .run(move |store| store.list_threads(&board, &filter))
                    .await?;
                Ok(Response::Threads {
                    threads: list.threads,
                    cursor: list.cursor,
                })
            }
            Request::GetThread { board, thread } => {
                let detail = self
                    .store
                    .run(move |store| store.get_thread(&board, thread))
                    .await?;
                Ok(Response::ThreadDetail {
                    thread: detail.thread,
                    cards: detail.cards,
                    attempts: detail.attempts,
                    cursor: detail.cursor,
                })
            }
            Request::PostCard {
                board,
                thread,
                card_type,
                data,
                proof,
            } => {
                let ctx = self.context(actor, request_id, proof.as_ref())?;
                let input = PostCard {
                    board,
                    thread,
                    card_type,
                    data,
                    proof,
                };
                let posted = self
                    .store
                    .run(move |store| store.post_card(&ctx, &input))
                    .await?;
                Ok(Response::CardPosted {
                    card: posted.card,
                    renewed: posted.renewed,
                    remaining_ms: posted.remaining_ms,
                })
            }
            Request::LabelThread {
                board,
                thread,
                label,
                add,
            } => {
                let ctx = self.context(actor, request_id, None)?;
                let input = LabelThread {
                    board,
                    thread,
                    label,
                    add,
                };
                let thread = self
                    .store
                    .run(move |store| store.label_thread(&ctx, &input))
                    .await?;
                Ok(Response::Thread {
                    thread,
                    created: None,
                })
            }
            Request::CancelThread {
                board,
                thread,
                reason,
            } => {
                let ctx = self.context(actor, request_id, None)?;
                let input = CancelThread {
                    board,
                    thread,
                    reason,
                };
                let cancelled = self
                    .store
                    .run(move |store| store.cancel_thread(&ctx, &input))
                    .await?;
                if let Some(expired) = &cancelled.expired {
                    self.forget_proof(&expired.attempt_id);
                }
                self.run_stops(&cancelled.effects).await;
                Ok(Response::Thread {
                    thread: cancelled.thread,
                    created: None,
                })
            }
            Request::ReopenThread { board, thread } => {
                let ctx = self.context(actor, request_id, None)?;
                let input = ReopenThread { board, thread };
                let thread = self
                    .store
                    .run(move |store| store.reopen_thread(&ctx, &input))
                    .await?;
                Ok(Response::Thread {
                    thread,
                    created: None,
                })
            }
            Request::ClaimThread {
                board,
                thread,
                channel,
                label,
                actor,
                ttl_secs,
                worktree,
                runner,
                command,
                runner_options,
                base_commit,
                from_attempt,
                resume,
            } => {
                let ctx = self.context(Some(actor), request_id, None)?;
                let input = ClaimThread {
                    board,
                    thread,
                    channel,
                    label,
                    ttl_secs,
                    worktree,
                    runner,
                    command,
                    runner_options,
                    base_commit,
                    resolved_base_commit: None,
                    from_attempt,
                    resume,
                };
                self.claim(ctx, input).await
            }
            Request::RenewLease {
                board,
                thread,
                proof,
                ttl_secs,
            } => {
                let ctx = self.context(actor, request_id, Some(&proof))?;
                let input = RenewLease {
                    board,
                    thread,
                    proof,
                    ttl_secs,
                };
                let renewed = self
                    .store
                    .run(move |store| store.renew_lease(&ctx, &input))
                    .await?;
                Ok(Response::Renewed {
                    thread: renewed.thread,
                    remaining_ms: renewed.remaining_ms,
                    expires_at_ms: renewed.expires_at_ms,
                })
            }
            Request::ReleaseLease {
                board,
                thread,
                proof,
                done,
                keep_session,
            } => {
                let ctx = self.context(actor, request_id, Some(&proof))?;
                let input = ReleaseLease {
                    board,
                    thread,
                    proof,
                    done,
                    keep_session,
                };
                let (thread, state) = self.release(ctx, input).await?;
                Ok(Response::Released { thread, state })
            }
            Request::Status { board } => self.status(board).await,
            Request::AttachInfo { board, thread } => self.attach_info(board, thread).await,
            Request::SendSessionMessage {
                board,
                thread,
                message,
            } => self.send_session_message(board, thread, message).await,
            Request::WaitEvent {
                board,
                channel,
                kinds,
                since,
                timeout_ms,
            } => {
                let query = EventQuery {
                    board,
                    channel,
                    kinds,
                    exclude_kinds: Vec::new(),
                    since,
                    limit: 1,
                };
                self.wait_event(query, timeout_ms).await
            }
            Request::Doctor => Ok(Response::Doctor {
                checks: self.doctor().await,
            }),
            Request::Backup { destination } => {
                let path = PathBuf::from(&destination);
                if !path.is_absolute() {
                    return Err(invalid("the backup destination must be an absolute path"));
                }
                self.store.run(move |store| store.backup_to(&path)).await?;
                Ok(Response::BackupComplete { destination })
            }
            Request::Shutdown => Ok(Response::ShuttingDown),
            Request::CheckScript {
                name,
                source,
                format,
            } => self.check_script(name, source, format).await,
            Request::PublishScript {
                board,
                name,
                kind,
                source,
                format,
            } => {
                let ctx = self.context(actor, request_id, None)?;
                let request = PublishRequest {
                    board,
                    name,
                    kind,
                    source,
                    format,
                };
                self.publish_script(ctx, request).await
            }
            Request::ListScripts { board } => {
                let scripts = self
                    .store
                    .run(move |store| store.list_scripts(board.as_deref()))
                    .await?;
                Ok(Response::Scripts { scripts })
            }
            Request::GetScript {
                board,
                name,
                revision,
            } => {
                let detail = self
                    .store
                    .run(move |store| store.get_script_revision(board.as_deref(), &name, revision))
                    .await?;
                Ok(Response::ScriptDetail {
                    package: detail.package,
                    revision: detail.revision,
                })
            }
            Request::RunScript {
                board,
                name,
                revision,
                args,
                proof,
                dry_run,
            } => {
                let ctx = self.context(actor, request_id, proof.as_ref())?;
                let request = RunRequest {
                    board,
                    name,
                    revision,
                    args,
                    proof,
                    dry_run,
                };
                self.run_script(ctx, request).await
            }
            Request::AddHook {
                board,
                name,
                script_name,
                script_revision,
                event_kind,
                channel_filter,
                board_filter,
                card_type_filter,
                label_filter,
            } => {
                let ctx = self.context(actor, request_id, None)?;
                let input = AddHook {
                    board,
                    name,
                    script_name,
                    script_revision,
                    event_kind,
                    channel_filter,
                    board_filter,
                    card_type_filter,
                    label_filter,
                    pending_approval: !self.is_operator(ctx.actor()),
                };
                self.add_hook(ctx, input).await
            }
            Request::ListHooks { board } => {
                let list = self
                    .store
                    .run(move |store| store.list_hooks(board.as_deref()))
                    .await?;
                Ok(Response::Hooks {
                    hooks: list.hooks,
                    recent_runs: list.recent_runs,
                })
            }
            Request::RemoveHook { board, name } => {
                let ctx = self.context(actor, request_id, None)?;
                let hook = self
                    .store
                    .run(move |store| store.remove_hook(&ctx, board.as_deref(), &name))
                    .await?;
                Ok(Response::HookRemoved { name: hook.name })
            }
            Request::SetHookEnabled {
                board,
                name,
                enabled,
            } => {
                let ctx = self.context(actor, request_id, None)?;
                let allow_approval = self.is_operator(ctx.actor());
                let hook = self
                    .store
                    .run(move |store| {
                        store.set_hook_enabled(
                            &ctx,
                            board.as_deref(),
                            &name,
                            enabled,
                            allow_approval,
                        )
                    })
                    .await?;
                Ok(Response::Hook { hook })
            }
            Request::AddLatchrunAlias {
                board,
                name,
                session,
                argv,
                worktree_root_prefix,
            } => {
                let ctx = self.context(actor, request_id, None)?;
                let input = AddLatchrunAlias {
                    board,
                    name,
                    session,
                    argv,
                    worktree_root_prefix,
                };
                self.add_latchrun_alias(ctx, input).await
            }
            Request::ListLatchrunAliases { board } => self.list_latchrun_aliases(board).await,
            Request::RemoveLatchrunAlias { board, name } => {
                let ctx = self.context(actor, request_id, None)?;
                self.remove_latchrun_alias(ctx, board, name).await
            }
            Request::ListLatchrunSessions => self.list_latchrun_sessions().await,
            Request::ExecLatchrun {
                board,
                thread,
                alias,
                proof,
            } => {
                let ctx = self.context(actor, request_id, Some(&proof))?;
                let request = ExecRequest {
                    board,
                    thread,
                    alias,
                    proof,
                };
                self.exec_latchrun(ctx, request).await
            }
            Request::AddSchedule {
                board,
                name,
                every_secs,
                cron,
                timezone,
                script_name,
                script_revision,
                mode,
            } => {
                let ctx = self.context(actor, request_id, None)?;
                let input = AddSchedule {
                    board,
                    name,
                    every_secs,
                    cron,
                    timezone,
                    script_name,
                    script_revision,
                    mode,
                    pending_approval: !self.is_operator(ctx.actor()),
                };
                self.add_schedule(ctx, input).await
            }
            Request::ListSchedules { board, all } => self.list_schedules(board, all).await,
            Request::SetScheduleEnabled {
                board,
                name,
                enabled,
            } => {
                let ctx = self.context(actor, request_id, None)?;
                self.set_schedule_enabled(ctx, board, name, enabled).await
            }
            Request::RemoveSchedule { board, name } => {
                let ctx = self.context(actor, request_id, None)?;
                self.remove_schedule(ctx, board, name).await
            }
            Request::ListFleetThreads {
                state,
                boards,
                limit,
            } => self.list_fleet_threads(state, boards, limit).await,
            Request::WorkspaceStats { boards, days } => self.workspace_stats(boards, days).await,
            Request::ListEvents {
                board,
                channel,
                kinds,
                exclude_kinds,
                since,
                limit,
            } => {
                self.list_events(fleet_event_query(
                    board,
                    channel,
                    kinds,
                    exclude_kinds,
                    since,
                    limit,
                ))
                .await
            }
        }
    }

    /// Writer identity: the request's actor, else the proof's actor, else the default actor.
    fn context(
        &self,
        actor: Option<String>,
        request_id: Option<RequestId>,
        proof: Option<&LeaseProof>,
    ) -> Result<WriteContext, ApiError> {
        let actor = actor.or_else(|| proof.map(|proof| proof.actor.clone()));
        if let Some(actor) = &actor
            && is_reserved_actor(actor)
        {
            return Err(invalid(format!(
                "actor {actor:?} is reserved for the daemon's own writes"
            )));
        }
        let actor = actor.unwrap_or_else(|| self.default_actor.clone());
        let ctx = WriteContext::new(actor).map_err(|error| core_error(&error))?;
        Ok(match request_id {
            Some(id) => ctx.with_request_id(id),
            None => ctx,
        })
    }

    /// Whether `actor` may approve hooks and schedules: only the daemon's own operator (the
    /// default actor, which requests without an explicit agent identity act as). Agents
    /// propose; operators approve.
    pub(super) fn is_operator(&self, actor: &str) -> bool {
        actor == self.default_actor
    }

    /// Startup recovery: invalidate attempts from an earlier boot, finish runner stops, and
    /// flag effects whose outcome was lost in a crash.
    ///
    /// # Errors
    /// Returns an error if the store cannot be reconciled.
    pub async fn recover(&self) -> Result<(), ApiError> {
        let report = self.store.run(BoardStore::reconcile_on_startup).await?;
        if !report.invalidated.is_empty() {
            tracing::info!(
                count = report.invalidated.len(),
                "invalidated leases from an earlier boot"
            );
        }
        for attempt in &report.invalidated {
            self.forget_proof(&attempt.attempt_id);
        }
        if let Some(restored) = &report.restored {
            tracing::warn!(
                previous = %restored.previous_instance_id,
                instance = %restored.instance_id,
                "database was restored from a backup; rotated its instance identity"
            );
        }
        // Starts whose outcome this recovery (or a restore rotation) just lost. Starts left
        // unresolved by an earlier run are not stopped again, so a session kept on purpose
        // survives later restarts.
        let restored: Vec<&slateyard_model::EffectId> = report
            .restored
            .iter()
            .flat_map(|restored| restored.unresolved.iter().map(|effect| &effect.id))
            .collect();
        for effect in &report.open_effects {
            let lost_now = matches!(
                effect.status,
                EffectStatus::Pending | EffectStatus::Admitted
            ) || restored.contains(&&effect.id);
            match effect.kind {
                EffectKind::RunnerStop => {
                    if let Err(error) = self.run_stop(effect, true).await {
                        tracing::warn!(effect = %effect.id, error = %error.message, "runner stop failed");
                    }
                }
                // A Latchrun command whose outcome was lost is flagged, never replayed.
                EffectKind::WorktreeProvision
                | EffectKind::RunnerStart
                | EffectKind::WorktreeCleanup
                | EffectKind::LatchrunExec => {
                    let status = match self.flag_unresolved(effect).await {
                        Ok(status) => status,
                        Err(error) => {
                            tracing::warn!(effect = %effect.id, error = %error.message, "cannot flag effect");
                            continue;
                        }
                    };
                    if effect.kind == EffectKind::RunnerStart
                        && lost_now
                        && status == EffectStatus::Unresolved
                        && let Err(error) = self.stop_orphaned_start(effect).await
                    {
                        tracing::warn!(effect = %effect.id, error = %error.message, "cannot stop an orphaned runner session");
                    }
                }
            }
        }
        Ok(())
    }

    /// Flag a still-open intent whose outcome the crash lost as `unresolved`, and return its
    /// status afterwards. The status is read again first: flagging a worktree provision can
    /// already have failed the runner start that depends on it.
    async fn flag_unresolved(&self, effect: &EffectIntent) -> Result<EffectStatus, ApiError> {
        let id = effect.id.clone();
        let attempt_id = effect.attempt_id.clone();
        self.store
            .run(move |store| {
                let current = store
                    .list_attempt_effects(&attempt_id)?
                    .into_iter()
                    .find(|candidate| candidate.id == id)
                    .map_or(EffectStatus::Failed, |current| current.status);
                if !matches!(current, EffectStatus::Pending | EffectStatus::Admitted) {
                    return Ok(current);
                }
                let outcome = json!({
                    "reason": "the daemon stopped before this effect finished",
                });
                store
                    .record_effect_status(
                        &WriteContext::new(SYSTEM_ACTOR)?,
                        &id,
                        EffectStatus::Unresolved,
                        Some(&outcome),
                    )
                    .map(|intent| intent.status)
            })
            .await
    }

    /// A runner start whose outcome was lost may have left a session behind. Once its
    /// attempt no longer holds the lease, stop that session: the recorded handle, or for tmux
    /// the deterministic session name. A T3 Code thread is only known by its recorded id.
    async fn stop_orphaned_start(&self, effect: &EffectIntent) -> Result<(), ApiError> {
        let Ok(params) = serde_json::from_value::<StartParams>(effect.payload.clone()) else {
            return Ok(());
        };
        if params.runner == RunnerKind::None {
            return Ok(());
        }
        let attempt_id = effect.attempt_id.clone();
        let Some(record) = self
            .store
            .run(move |store| store.find_attempt(&attempt_id))
            .await?
        else {
            return Ok(());
        };
        if !stops_closed_session(params.runner, record.attempt.disposition) {
            return Ok(());
        }
        let handle = match record.attempt.session {
            Some(handle) => handle,
            None if params.runner == RunnerKind::Tmux => deterministic_session(
                &record.board,
                record.attempt.thread_number,
                record.attempt.attempt_id,
            )
            .map_err(|error| workbench_error(&error))?,
            None => return Ok(()),
        };
        tracing::info!(session = %handle.session_id, "stopping the session of an orphaned runner start");
        let runners = self.runners.clone();
        blocking(move || runners.get(handle.kind).request_stop(&handle))
            .await?
            .map_err(|error| workbench_error(&error))
    }

    /// Expire dead leases and stop their runner sessions.
    ///
    /// # Errors
    /// Returns an error if the sweep transaction fails.
    pub async fn sweep(&self) -> Result<(), ApiError> {
        let report = self.store.run(BoardStore::sweep_expired).await?;
        for attempt in &report.expired {
            tracing::info!(
                attempt = %attempt.attempt_id,
                thread = %attempt.thread_number,
                actor = %attempt.actor,
                "lease expired"
            );
            self.forget_proof(&attempt.attempt_id);
        }
        self.run_stops(&report.effects).await;
        Ok(())
    }

    async fn claim(&self, ctx: WriteContext, mut input: ClaimThread) -> Result<Response, ApiError> {
        let board_name = input.board.clone();
        let board = self
            .store
            .run(move |store| store.get_board_by_name(&board_name))
            .await?;
        // The resolved commit is kept out of the idempotency fingerprint: a retry after the
        // repository `HEAD` moved is still the same request.
        input.resolved_base_commit = self.resolve_base_commit(&board, &input).await?;

        let claimant = ctx.actor().to_owned();
        let claimed = self
            .store
            .run(move |store| store.claim_thread(&ctx, &input))
            .await?;
        let attempt_id = claimed.attempt.attempt_id.clone();

        // A takeover of a dead lease enqueues a stop for the previous holder's session.
        let takeover: Vec<EffectIntent> = claimed
            .effects
            .iter()
            .filter(|effect| effect.attempt_id != attempt_id)
            .cloned()
            .collect();
        self.run_stops(&takeover).await;

        // The store admits each intent once, so a retry of the same claim never repeats an
        // effect that an earlier request already started.
        let provision = own_effect(&claimed, EffectKind::WorktreeProvision);
        if let Some(effect) = provision
            && matches!(self.admit(effect).await?, Admission::Admitted(_))
            && let Err(error) = self.provision(&claimed, effect).await
        {
            self.abandon(&claimant, &board.name, &claimed).await;
            return Err(error);
        }
        if let Some(effect) = own_effect(&claimed, EffectKind::RunnerStart)
            && matches!(self.admit(effect).await?, Admission::Admitted(_))
            && let Err(error) = self
                .start_admitted_runner(&board, &claimed, effect, provision.is_some())
                .await
        {
            self.abandon(&claimant, &board.name, &claimed).await;
            return Err(error);
        }

        // Re-read the attempt so an idempotent retry reports the same bindings.
        let effects = self.settled_effects(&claimed).await?;
        if let Some(failed) = effects.iter().find(|effect| {
            effect.status == EffectStatus::Failed
                && matches!(
                    effect.kind,
                    EffectKind::WorktreeProvision | EffectKind::RunnerStart
                )
        }) {
            return Err(ApiError::new(
                ErrorCode::Internal,
                format!(
                    "claim of thread {} failed: {} did not succeed",
                    claimed.thread,
                    failed.kind.as_str()
                ),
            )
            .with_details(json!({ "effect": failed })));
        }
        let attempt = self.attempt(&board.name, &claimed).await?;
        Ok(Response::Claimed {
            thread: claimed.thread,
            actor: claimed.actor,
            proof: claimed.proof,
            remaining_ms: claimed.remaining_ms,
            expires_at_ms: claimed.expires_at_ms,
            worktree: attempt.as_ref().and_then(|a| a.worktree.clone()),
            session: attempt.and_then(|a| a.session),
        })
    }

    /// Start an admitted runner. When the claim requested a worktree, the runner starts only
    /// inside that worktree, never in the board's original checkout.
    async fn start_admitted_runner(
        &self,
        board: &Board,
        claimed: &Claimed,
        effect: &EffectIntent,
        worktree_requested: bool,
    ) -> Result<(), ApiError> {
        let worktree = if worktree_requested {
            if let Some(binding) = self.attempt_worktree(&board.name, claimed).await? {
                Some(binding)
            } else {
                let message = "the requested worktree is not attached to the attempt; \
                               the runner was not started";
                self.record(effect, EffectStatus::Failed, json!({ "error": message }))
                    .await?;
                return Err(internal(message));
            }
        } else {
            None
        };
        self.start_runner(board, claimed, effect, worktree.as_ref())
            .await
    }

    /// Wait until no worktree or runner intent of the claimed attempt is still pending or
    /// admitted, then return the attempt's intents. A retry that raced the original claim
    /// thus reports the finished bindings instead of starting anything itself.
    async fn settled_effects(&self, claimed: &Claimed) -> Result<Vec<EffectIntent>, ApiError> {
        let deadline = Instant::now().checked_add(CLAIM_SETTLE_TIMEOUT);
        let mut cursor = self.cursor.clone();
        loop {
            cursor.borrow_and_update();
            let attempt_id = claimed.attempt.attempt_id.clone();
            let effects = self
                .store
                .run(move |store| store.list_attempt_effects(&attempt_id))
                .await?;
            let in_flight = effects.iter().any(|effect| {
                matches!(
                    effect.kind,
                    EffectKind::WorktreeProvision | EffectKind::RunnerStart
                ) && matches!(
                    effect.status,
                    EffectStatus::Pending | EffectStatus::Admitted
                )
            });
            if !in_flight {
                return Ok(effects);
            }
            tokio::select! {
                changed = cursor.changed() => {
                    if changed.is_err() {
                        return Err(unavailable("the board store"));
                    }
                }
                () = sleep_until(deadline) => {
                    return Err(ApiError::new(
                        ErrorCode::Unavailable,
                        format!(
                            "the claim of thread {} is still being set up by an earlier \
                             request; retry with the same request id",
                            claimed.thread
                        ),
                    ));
                }
            }
        }
    }

    /// Resolve the base commit outside `SQLite`: an explicit commit, the prior attempt's
    /// worktree `HEAD` for `--resume` / `--from-attempt`, or the repository `HEAD`.
    async fn resolve_base_commit(
        &self,
        board: &Board,
        input: &ClaimThread,
    ) -> Result<Option<String>, ApiError> {
        if input.base_commit.is_some() || !input.worktree {
            return Ok(input.base_commit.clone());
        }
        let (Some(repo_root), Some(_)) = (board.repo_root.clone(), &board.git_common_dir) else {
            return Ok(None);
        };
        let prior = if input.resume || input.from_attempt.is_some() {
            self.prior_worktree(input).await?
        } else {
            None
        };
        let commit = blocking(move || {
            if let Some(binding) = prior {
                return match WorktreeManager::inspect_worktree(Path::new(&binding.path)) {
                    Ok(inspection) if inspection.exists => Ok(inspection
                        .head_commit
                        .unwrap_or_else(|| binding.branch.clone())),
                    // The worktree is gone; its branch keeps the carried-forward commits.
                    Ok(_) | Err(_) => Ok(binding.branch),
                };
            }
            WorktreeManager::resolve_head_commit(Path::new(&repo_root))
        })
        .await?
        .map_err(|error| workbench_error(&error))?;
        Ok(Some(commit))
    }

    async fn prior_worktree(
        &self,
        input: &ClaimThread,
    ) -> Result<Option<WorktreeBinding>, ApiError> {
        let Some(number) = input.thread else {
            return Ok(None);
        };
        let board = input.board.clone();
        let detail = self
            .store
            .run(move |store| store.get_thread(&board, number))
            .await?;
        let prior = match &input.from_attempt {
            Some(from) => detail
                .attempts
                .iter()
                .find(|attempt| &attempt.attempt_id == from),
            None => detail.attempts.last(),
        };
        Ok(prior.and_then(|attempt| attempt.worktree.clone()))
    }

    async fn provision(
        &self,
        claimed: &Claimed,
        effect: &EffectIntent,
    ) -> Result<WorktreeBinding, ApiError> {
        let params: ProvisionParams = match serde_json::from_value(effect.payload.clone()) {
            Ok(params) => params,
            Err(error) => {
                let message = format!("unreadable worktree intent: {error}");
                self.record(effect, EffectStatus::Failed, json!({ "error": message }))
                    .await?;
                return Err(internal(message));
            }
        };
        let manager = self.worktrees.clone();
        let spec_proof = claimed.proof.clone();
        let thread_number = claimed.thread;
        let attempt_id = claimed.attempt.attempt_id.clone();
        let result = blocking(move || {
            let repo_root = PathBuf::from(&params.repo_root);
            let base_commit = match params.resolved_base_commit.or(params.base_commit) {
                Some(commit) => commit,
                None => WorktreeManager::resolve_head_commit(&repo_root)?,
            };
            manager.provision(&WorktreeProvisionSpec {
                repo_root,
                git_common_dir: PathBuf::from(params.git_common_dir),
                board_name: params.board,
                thread_number,
                attempt_id,
                base_commit,
                proof: spec_proof,
            })
        })
        .await?;
        match result {
            Ok(binding) => {
                self.attach_worktree(&claimed.attempt.attempt_id, &binding)
                    .await?;
                self.record(
                    effect,
                    EffectStatus::Succeeded,
                    json!({ "worktree": binding }),
                )
                .await?;
                Ok(binding)
            }
            Err(error) => {
                if let WorkbenchError::SetupFailed { binding, .. } = &error
                    && let Err(attach) = self
                        .attach_worktree(&claimed.attempt.attempt_id, binding)
                        .await
                {
                    tracing::warn!(error = %attach.message, "cannot record the preserved worktree");
                }
                self.record(
                    effect,
                    EffectStatus::Failed,
                    json!({ "error": error.to_string() }),
                )
                .await?;
                Err(workbench_error(&error))
            }
        }
    }

    async fn attach_worktree(
        &self,
        attempt_id: &AttemptId,
        binding: &WorktreeBinding,
    ) -> Result<(), ApiError> {
        let attempt_id = attempt_id.clone();
        let binding = binding.clone();
        self.store
            .run(move |store| {
                store.attach_worktree(&WriteContext::new(SYSTEM_ACTOR)?, &attempt_id, &binding)
            })
            .await
            .map(|_| ())
    }

    async fn start_runner(
        &self,
        board: &Board,
        claimed: &Claimed,
        effect: &EffectIntent,
        worktree: Option<&WorktreeBinding>,
    ) -> Result<(), ApiError> {
        let params: StartParams = match serde_json::from_value(effect.payload.clone()) {
            Ok(params) => params,
            Err(error) => {
                let message = format!("unreadable runner intent: {error}");
                self.record(effect, EffectStatus::Failed, json!({ "error": message }))
                    .await?;
                return Err(internal(message));
            }
        };
        if params.runner == RunnerKind::None {
            self.record(
                effect,
                EffectStatus::Succeeded,
                json!({ "session": null, "runner": params.runner }),
            )
            .await?;
            return Ok(());
        }
        let proofs_dir = self.proofs_dir.clone();
        let fallback_dir = board.repo_root.clone().map(PathBuf::from);
        let worktree_path = worktree.map(|binding| PathBuf::from(&binding.path));
        let runners = self.runners.clone();
        let proof = claimed.proof.clone();
        let spec_board = board.name.clone();
        let thread_number = claimed.thread;
        let attempt_id = claimed.attempt.attempt_id.clone();
        let actor = claimed.actor.clone();
        let socket_path = self.socket_path.clone();
        let result = blocking(move || {
            let (working_dir, proof_path) = if let Some(path) = worktree_path {
                let proof_path = WorktreeManager::proof_path_for_worktree(&path)?;
                (path, proof_path)
            } else {
                let proof_path = write_proof_file(&proofs_dir, &proof)?;
                let working_dir = fallback_dir
                    .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
                    .unwrap_or_else(|| PathBuf::from("/"));
                (working_dir, proof_path)
            };
            runners.get(params.runner).start(&SessionStartSpec {
                board_name: spec_board,
                thread_number,
                attempt_id,
                actor,
                working_dir,
                proof_path,
                socket_path: Some(socket_path),
                command: params.command,
                runner_options: params.runner_options,
                thread_title: params.title,
            })
        })
        .await?;
        match result {
            Ok(session) => {
                if let Some(handle) = &session {
                    let attempt_id = claimed.attempt.attempt_id.clone();
                    let handle = handle.clone();
                    self.store
                        .run(move |store| {
                            store.attach_session(
                                &WriteContext::new(SYSTEM_ACTOR)?,
                                &attempt_id,
                                &handle,
                            )
                        })
                        .await?;
                }
                self.record(
                    effect,
                    EffectStatus::Succeeded,
                    json!({ "session": session }),
                )
                .await?;
                if let Some(handle) = session {
                    self.stop_if_lease_ended(handle).await;
                }
                Ok(())
            }
            Err(error) => {
                self.record(
                    effect,
                    EffectStatus::Failed,
                    json!({ "error": error.to_string() }),
                )
                .await?;
                Err(workbench_error(&error))
            }
        }
    }

    /// If the lease ended while the runner was starting, its runner stop may have run before
    /// the session existed. Stop the new session so it cannot outlive the lease. A T3 Code
    /// attempt its holder released or completed is left alone, as a voluntary release is.
    async fn stop_if_lease_ended(&self, handle: SessionHandle) {
        let attempt_id = handle.attempt_id.clone();
        let active = self
            .store
            .run(move |store| store.find_attempt(&attempt_id))
            .await
            .map(|record| {
                record.is_none_or(|record| {
                    !stops_closed_session(handle.kind, record.attempt.disposition)
                })
            });
        match active {
            Ok(true) => {}
            Ok(false) => {
                let runners = self.runners.clone();
                let session = handle.session_id.clone();
                match blocking(move || runners.get(handle.kind).request_stop(&handle)).await {
                    Ok(Ok(())) => {
                        tracing::info!(%session, "stopped a session whose lease ended during start");
                    }
                    Ok(Err(error)) => tracing::warn!(%session, %error, "cannot stop the session"),
                    Err(error) => {
                        tracing::warn!(%session, error = %error.message, "cannot stop the session");
                    }
                }
            }
            Err(error) => {
                tracing::warn!(error = %error.message, "cannot check the lease after starting a session");
            }
        }
    }

    /// A claim whose worktree or runner could not be set up gives its lease back, so the
    /// thread does not stay locked behind a proof nobody received.
    async fn abandon(&self, claimant: &str, board: &str, claimed: &Claimed) {
        let ctx = match WriteContext::new(claimant) {
            Ok(ctx) => ctx,
            Err(error) => {
                tracing::warn!(%error, "cannot release the failed claim");
                return;
            }
        };
        let input = ReleaseLease {
            board: board.to_owned(),
            thread: claimed.thread,
            proof: claimed.proof.clone(),
            done: false,
            keep_session: false,
        };
        if let Err(error) = self.release(ctx, input).await {
            tracing::warn!(error = %error.message, "cannot release the failed claim");
        }
    }

    async fn release(
        &self,
        ctx: WriteContext,
        input: ReleaseLease,
    ) -> Result<(ThreadNumber, ThreadState), ApiError> {
        let released = self
            .store
            .run(move |store| store.release_lease(&ctx, &input))
            .await?;
        self.forget_proof(&released.attempt.attempt_id);
        self.run_stops(&released.effects).await;
        Ok((released.thread, released.state))
    }

    async fn attempt(
        &self,
        board: &str,
        claimed: &Claimed,
    ) -> Result<Option<slateyard_model::LeaseAttempt>, ApiError> {
        let board = board.to_owned();
        let number = claimed.thread;
        let attempt_id = claimed.attempt.attempt_id.clone();
        let detail = self
            .store
            .run(move |store| store.get_thread(&board, number))
            .await?;
        Ok(detail
            .attempts
            .into_iter()
            .find(|attempt| attempt.attempt_id == attempt_id))
    }

    async fn attempt_worktree(
        &self,
        board: &str,
        claimed: &Claimed,
    ) -> Result<Option<WorktreeBinding>, ApiError> {
        Ok(self
            .attempt(board, claimed)
            .await?
            .and_then(|attempt| attempt.worktree))
    }

    async fn run_stops(&self, effects: &[EffectIntent]) {
        for effect in effects {
            if effect.kind != EffectKind::RunnerStop {
                continue;
            }
            if let Err(error) = self.run_stop(effect, false).await {
                tracing::warn!(effect = %effect.id, error = %error.message, "runner stop failed");
            }
        }
    }

    async fn run_stop(&self, effect: &EffectIntent, recovering: bool) -> Result<(), ApiError> {
        // During recovery, admitted and unresolved stops are dispatched again as well.
        let dispatch = match self.admit(effect).await? {
            Admission::Admitted(_) => true,
            Admission::Unchanged(current) => {
                recovering
                    && matches!(
                        current.status,
                        EffectStatus::Admitted | EffectStatus::Unresolved
                    )
            }
            Admission::Waiting(_) | Admission::Rejected(_) => false,
        };
        if !dispatch {
            return Ok(());
        }
        let handle = match serde_json::from_value::<StopParams>(effect.payload.clone())
            .map_err(|error| format!("unreadable stop intent: {error}"))
            .and_then(|params| params.handle().map_err(|error| error.to_string()))
        {
            Ok(handle) => handle,
            Err(message) => {
                let outcome = json!({ "error": message });
                return self.record(effect, EffectStatus::Failed, outcome).await;
            }
        };
        let outcome = match handle {
            Some(handle) if handle.kind != RunnerKind::None => {
                let runners = self.runners.clone();
                let session = handle.session_id.clone();
                blocking(move || runners.get(handle.kind).request_stop(&handle))
                    .await?
                    .map(|()| json!({ "stopped": true, "session_id": session }))
            }
            Some(_) | None => Ok(json!({
                "stopped": false,
                "reason": "no managed runner session was bound",
            })),
        };
        match outcome {
            Ok(outcome) => self.record(effect, EffectStatus::Succeeded, outcome).await,
            Err(error) => {
                let message = error.to_string();
                self.record(effect, EffectStatus::Failed, json!({ "error": message }))
                    .await?;
                Err(workbench_error(&error))
            }
        }
    }

    /// Move a pending intent to `admitted` in one store transaction, so only one caller
    /// dispatches it. The store refuses worktree and runner intents whose lease is gone and
    /// runner starts whose requested worktree is not ready.
    async fn admit(&self, effect: &EffectIntent) -> Result<Admission, ApiError> {
        let id = effect.id.clone();
        self.store
            .run(move |store| store.admit_effect(&WriteContext::new(SYSTEM_ACTOR)?, &id))
            .await
    }

    async fn record(
        &self,
        effect: &EffectIntent,
        status: EffectStatus,
        outcome: Value,
    ) -> Result<(), ApiError> {
        let id = effect.id.clone();
        self.store
            .run(move |store| {
                store.record_effect_status(
                    &WriteContext::new(SYSTEM_ACTOR)?,
                    &id,
                    status,
                    Some(&outcome),
                )
            })
            .await
            .map(|_| ())
    }

    /// Remove the proof file written for a runner session without a worktree, if any.
    fn forget_proof(&self, attempt_id: &AttemptId) {
        let path = self.proofs_dir.join(proof_file_name(attempt_id));
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "cannot remove lease proof");
            }
        }
    }

    async fn status(&self, board: Option<String>) -> Result<Response, ApiError> {
        let snapshot = self
            .store
            .run(move |store| store.status_snapshot(board.as_deref()))
            .await?;
        let handles: Vec<Option<SessionHandle>> = snapshot
            .active
            .iter()
            .map(|active| {
                active
                    .thread
                    .active_lease
                    .as_ref()
                    .and_then(|lease| lease.session.clone())
            })
            .collect();
        let runners = self.runners.clone();
        let observed = blocking(move || observe_all(&runners, &handles)).await?;
        let active = snapshot
            .active
            .into_iter()
            .zip(observed)
            .map(
                |(active, (session_state, session_preview))| ActiveThreadStatus {
                    board: active.board,
                    thread: active.thread,
                    session_state,
                    session_preview,
                },
            )
            .collect();
        let attention = snapshot
            .attention
            .into_iter()
            .map(|item| AttentionItem {
                board: item.board,
                thread: item.thread,
                kind: item.kind.as_str().to_owned(),
                summary: item.summary,
                created_at_ms: item.created_at_ms,
                actor: item.actor,
                choices: item.choices,
                target_name: item.target_name,
                target_kind: item.target_kind,
            })
            .collect();
        Ok(Response::Status {
            cursor: snapshot.cursor,
            active,
            attention,
            latchrun_sessions: self.latchrun_sessions().await,
        })
    }

    async fn attach_info(&self, board: String, thread: ThreadNumber) -> Result<Response, ApiError> {
        let detail = self
            .store
            .run(move |store| store.get_thread(&board, thread))
            .await?;
        let handle = detail
            .thread
            .active_lease
            .and_then(|lease| lease.session)
            .ok_or_else(|| {
                ApiError::new(
                    ErrorCode::NotFound,
                    format!("thread {thread} has no active runner session"),
                )
            })?;
        if handle.kind == RunnerKind::None {
            return Err(ApiError::new(
                ErrorCode::NotFound,
                format!("thread {thread} has no attachable runner session"),
            ));
        }
        let runners = self.runners.clone();
        let attach = blocking(move || runners.get(handle.kind).attach_command(&handle))
            .await?
            .map_err(|error| workbench_error(&error))?;
        Ok(Response::Attach { thread, attach })
    }

    /// Queue a message on the runner session of a thread's active lease. Only runners that
    /// can steer their agent (T3 Code) accept it; the others answer `invalid_input`.
    async fn send_session_message(
        &self,
        board: String,
        thread: ThreadNumber,
        message: String,
    ) -> Result<Response, ApiError> {
        if message.trim().is_empty() {
            return Err(invalid("the message must not be empty"));
        }
        let detail = self
            .store
            .run(move |store| store.get_thread(&board, thread))
            .await?;
        let handle = detail
            .thread
            .active_lease
            .and_then(|lease| lease.session)
            .ok_or_else(|| {
                ApiError::new(
                    ErrorCode::NotFound,
                    format!("thread {thread} has no active runner session"),
                )
            })?;
        let session_id = handle.session_id.clone();
        let runners = self.runners.clone();
        blocking(move || runners.get(handle.kind).send_message(&handle, &message))
            .await?
            .map_err(|error| workbench_error(&error))?;
        Ok(Response::SessionMessageSent { thread, session_id })
    }

    /// Return the first matching event after the cursor, waiting on cursor notifications
    /// from the store actor rather than polling.
    async fn wait_event(
        &self,
        mut query: EventQuery,
        timeout_ms: u64,
    ) -> Result<Response, ApiError> {
        let deadline = Instant::now().checked_add(Duration::from_millis(timeout_ms));
        let mut cursor = self.cursor.clone();
        let mut shutdown = self.shutdown.clone();
        let current = self.store.run(|store| store.cursor()).await?;
        let mut since = match query.since {
            // A cursor from before a restore would otherwise wait for events that the
            // restored log may never reach, or silently skip the ones it does.
            Some(since) if since > current => {
                return Err(invalid(
                    "event cursor is ahead of current board log (database may have been \
                     restored); reload the board and wait from its current cursor",
                )
                .with_details(json!({ "since": since, "cursor": current })));
            }
            Some(since) => since,
            None => current,
        };
        loop {
            if *shutdown.borrow_and_update() {
                return Err(unavailable("the daemon is shutting down; wait"));
            }
            let observed = *cursor.borrow_and_update();
            query.since = Some(since);
            let page = query.clone();
            let events = self
                .store
                .run(move |store| store.list_events_since(&page))
                .await?;
            if let Some(event) = events.into_iter().next() {
                return Ok(Response::Event { event });
            }
            // Everything up to the cursor seen before the read was covered by it.
            since = since.max(observed);
            tokio::select! {
                changed = cursor.changed() => {
                    if changed.is_err() {
                        return Err(unavailable("the board store"));
                    }
                }
                () = sleep_until(deadline) => {
                    return Err(ApiError::new(
                        ErrorCode::Timeout,
                        format!("no matching event arrived within {timeout_ms} ms"),
                    ));
                }
                _ = shutdown.changed() => {
                    return Err(unavailable("the daemon is shutting down; wait"));
                }
            }
        }
    }

    async fn doctor(&self) -> Vec<DoctorCheck> {
        let mut checks = vec![DoctorCheck {
            name: "daemon".to_owned(),
            ok: true,
            detail: format!(
                "pid {}, protocol {PROTOCOL_VERSION}, version {}",
                std::process::id(),
                env!("CARGO_PKG_VERSION")
            ),
        }];
        let sqlite = self
            .store
            .run(|store| Ok((store.instance_id()?, store.cursor()?)))
            .await;
        checks.push(match sqlite {
            Ok((instance_id, cursor)) => check(
                "sqlite",
                Ok(format!("instance {instance_id}, cursor {cursor}")),
            ),
            Err(error) => check("sqlite", Err(error.message)),
        });
        let git = tokio::process::Command::new("git")
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .output()
            .await;
        checks.push(check(
            "git",
            match git {
                Ok(output) if output.status.success() => {
                    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
                }
                Ok(output) => Err(format!(
                    "git --version failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                )),
                Err(error) => Err(format!("cannot run git: {error}")),
            },
        ));
        let tmux = self.runners.tmux.clone();
        let socket = format!("socket -L {}", tmux.socket_name());
        checks.push(runner_check(tmux, "tmux", &socket, "`claim --runner tmux` needs it").await);
        checks.push(self.t3_check().await);
        checks.push(self.lua_worker_check().await);
        checks.push(self.latchrun_check().await);
        checks
    }

    /// Feed of the latest event cursor, for background tasks that react to new events.
    #[must_use]
    pub fn cursor_feed(&self) -> watch::Receiver<EventSeq> {
        self.cursor.clone()
    }
}

impl Service {
    async fn t3_check(&self) -> DoctorCheck {
        let t3 = self.runners.t3.clone();
        let program = t3.program().display().to_string();
        let base_dir = t3
            .base_dir()
            .map(|dir| format!(", base dir {}", dir.display()))
            .unwrap_or_default();
        let details = format!("{program}{base_dir}");
        runner_check(t3, &program, &details, "`claim --runner t3` needs T3 Code").await
    }
}

/// Runners are optional: only claims that ask for one need it, so a missing executable
/// passes. A runner that is installed but broken fails.
async fn runner_check(
    backend: impl SessionBackend + 'static,
    program: &str,
    details: &str,
    needed_for: &str,
) -> DoctorCheck {
    let name = backend.kind().as_str();
    let result = match blocking(move || backend.check_available()).await {
        Ok(Ok(version)) => Ok(format!("{version} ({details})")),
        Ok(Err(WorkbenchError::Spawn { source, .. }))
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            Ok(format!("{program} not found (optional: only {needed_for})"))
        }
        Ok(Err(error)) => Err(error.to_string()),
        Err(error) => Err(error.message),
    };
    check(name, result)
}

/// Observe every bound session (and read its preview) concurrently: each runner call is an
/// external process, and a T3 Code call can take most of a second.
fn observe_all(
    runners: &Runners,
    handles: &[Option<SessionHandle>],
) -> Vec<(Option<SessionState>, Option<String>)> {
    std::thread::scope(|scope| {
        #[expect(
            clippy::needless_collect,
            reason = "every observer must start before the first join, or they run one by one"
        )]
        let pending: Vec<_> = handles
            .iter()
            .map(|handle| {
                handle.as_ref().map(|handle| {
                    scope.spawn(move || {
                        runners
                            .get(handle.kind)
                            .observe_with_preview(handle, SESSION_PREVIEW_LINES)
                    })
                })
            })
            .collect();
        pending
            .into_iter()
            .map(|task| match task.map(std::thread::ScopedJoinHandle::join) {
                None => (None, None),
                Some(Ok((state, preview))) => (Some(state), preview),
                Some(Err(_)) => (
                    Some(SessionState::Unknown {
                        reason: "observing the session failed".to_owned(),
                    }),
                    None,
                ),
            })
            .collect()
    })
}

/// The tmux session a runner start for this attempt creates, derived from its identity.
fn deterministic_session(
    board: &str,
    thread: ThreadNumber,
    attempt_id: AttemptId,
) -> Result<SessionHandle, WorkbenchError> {
    Ok(SessionHandle {
        kind: RunnerKind::Tmux,
        session_id: tmux_session_name(board, thread, &attempt_id)?,
        attempt_id,
        pane_id: None,
        link: None,
    })
}

fn own_effect(claimed: &Claimed, kind: EffectKind) -> Option<&EffectIntent> {
    claimed
        .effects
        .iter()
        .find(|effect| effect.kind == kind && effect.attempt_id == claimed.attempt.attempt_id)
}

fn check(name: &str, result: Result<String, String>) -> DoctorCheck {
    let (ok, detail) = match result {
        Ok(detail) => (true, detail),
        Err(detail) => (false, detail),
    };
    DoctorCheck {
        name: name.to_owned(),
        ok,
        detail,
    }
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Run blocking Git, tmux, or file work on Tokio's blocking pool.
async fn blocking<T, F>(work: F) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| internal(format!("background task failed: {error}")))
}

fn proof_file_name(attempt_id: &AttemptId) -> String {
    format!("{attempt_id}.json")
}

/// Write the proof for a runner session that has no worktree, readable only by this user.
fn write_proof_file(dir: &Path, proof: &LeaseProof) -> Result<PathBuf, WorkbenchError> {
    let attempt = slateyard_model::AttemptId::new(proof.attempt_id.as_str())
        .map_err(|error| WorkbenchError::InvalidInput(error.to_string()))?;
    if !attempt
        .as_str()
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(WorkbenchError::InvalidInput(
            "attempt id is not safe to use as a file name".to_owned(),
        ));
    }
    let io_error = |action: &'static str, path: &Path, source: std::io::Error| WorkbenchError::Io {
        action,
        path: path.to_path_buf(),
        source,
    };
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|source| io_error("create directory", dir, source))?;
    let path = dir.join(proof_file_name(&attempt));
    let staging = dir.join(format!(".{}.tmp", proof_file_name(&attempt)));
    let body = serde_json::to_vec(proof).map_err(|source| WorkbenchError::Proof {
        path: path.clone(),
        source,
    })?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&staging)
        .map_err(|source| io_error("create", &staging, source))?;
    file.write_all(&body)
        .and_then(|()| file.sync_all())
        .map_err(|source| io_error("write", &staging, source))?;
    fs::rename(&staging, &path).map_err(|source| io_error("rename", &staging, source))?;
    Ok(path)
}

/// Whether `actor` names one of the daemon's own internal writers: the daemon itself, a
/// hook run, or a schedule run. Socket callers may not act under these names.
fn is_reserved_actor(actor: &str) -> bool {
    actor == SYSTEM_ACTOR || actor.starts_with("hook:") || actor.starts_with("schedule:")
}

/// Whether a session left behind by an attempt in `disposition` should be stopped. A still
/// active attempt keeps its session. A T3 Code attempt its holder released or completed is
/// never woken, matching a voluntary release; only expiry and invalidation notify it.
fn stops_closed_session(runner: RunnerKind, disposition: AttemptDisposition) -> bool {
    match disposition {
        AttemptDisposition::Active => false,
        AttemptDisposition::Completed | AttemptDisposition::Released => runner != RunnerKind::T3,
        AttemptDisposition::Expired | AttemptDisposition::Invalidated => true,
    }
}
