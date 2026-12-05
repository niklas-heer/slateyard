//! Latchrun aliases and status-only command runs through a local Latchrun session.
//!
//! An exec is admitted in `SQLite` (live lease proof checked under the write lock, intent
//! persisted with a fresh operation ID) before the daemon touches the Latchrun socket. The
//! submission runs on Tokio's blocking pool, and its status is recorded afterwards. Command
//! output never passes into Slateyard's records; refusals become secret-free
//! `policy_denied` cards and lost replies become `unresolved` intents that are never
//! replayed.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::Value;
use slateyard_api::{ApiError, DoctorCheck, Response};
use slateyard_core::{
    AddLatchrunAlias, AdmitLatchrunExec, CompleteLatchrunExec, LatchrunAdmission,
    LatchrunCompletion, WriteContext,
};
use slateyard_latchrun::{
    LatchrunAlias, LatchrunClient, LatchrunError, LatchrunExecOutcome, LatchrunSessionSummary,
    SubmitExactRequest, validate_worktree_binding,
};
use slateyard_model::{
    EffectIntent, EffectStatus, ErrorCode, LatchrunExecResult, LatchrunSessionInfo, LeaseProof,
    ThreadNumber,
};
use slateyard_workbench::WorktreeManager;

use super::{Service, blocking, check};
use crate::error::{core_error, internal, workbench_error};

/// The Latchrun client the daemon talks to: the real Unix-socket client in production, a
/// mock in tests.
#[derive(Clone)]
pub struct LatchrunHandle(Arc<dyn LatchrunClient + Send + Sync>);

impl LatchrunHandle {
    /// Wrap a client.
    #[must_use]
    pub fn new(client: Arc<dyn LatchrunClient + Send + Sync>) -> Self {
        Self(client)
    }
}

impl fmt::Debug for LatchrunHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LatchrunHandle")
    }
}

/// A `RunLatchrun` request after the writer identity was resolved.
#[derive(Debug)]
pub(super) struct ExecRequest {
    pub board: String,
    pub thread: ThreadNumber,
    pub alias: String,
    pub proof: LeaseProof,
}

fn latchrun_error(error: &LatchrunError) -> ApiError {
    ApiError::new(error.code(), error.to_string())
}

fn session_info(summary: LatchrunSessionSummary) -> LatchrunSessionInfo {
    LatchrunSessionInfo {
        name: summary.name,
        state: summary.state,
        unattended: summary.unattended,
        command_scope: summary.command_scope,
        cache_expires_at: summary.cache_expires_at,
        sandbox_state: summary.sandbox_state,
    }
}

/// What to record for one submission, and the error to return when nothing ran.
fn classify(
    submitted: Result<Result<LatchrunExecOutcome, LatchrunError>, ApiError>,
) -> (LatchrunCompletion, Option<ApiError>) {
    match submitted {
        Ok(Ok(LatchrunExecOutcome::Completed { exit_code, .. })) => {
            (LatchrunCompletion::Completed { exit_code }, None)
        }
        Ok(Ok(LatchrunExecOutcome::PolicyDenied { reason, .. })) => {
            (LatchrunCompletion::PolicyDenied { reason }, None)
        }
        Ok(Ok(LatchrunExecOutcome::UnknownOutcome { reason, .. })) => {
            (LatchrunCompletion::Unknown { reason }, None)
        }
        // The operation ID is fresh, so Latchrun knowing it means the command may have run.
        Ok(Ok(LatchrunExecOutcome::DuplicateOperation { .. })) => (
            LatchrunCompletion::Unknown {
                reason: "Latchrun already knew this operation ID; it may have run".to_owned(),
            },
            None,
        ),
        Ok(Ok(LatchrunExecOutcome::InactiveSession { session, reason })) => {
            let message = format!("Latchrun session `{session}` is not active: {reason}");
            (
                LatchrunCompletion::Failed {
                    reason: message.clone(),
                },
                Some(ApiError::new(ErrorCode::Unavailable, message)),
            )
        }
        Ok(Ok(LatchrunExecOutcome::ServiceUnavailable { reason })) => {
            let message = format!("Latchrun is unavailable: {reason}");
            (
                LatchrunCompletion::Failed {
                    reason: message.clone(),
                },
                Some(ApiError::new(ErrorCode::Unavailable, message)),
            )
        }
        // Client errors mean the command was not run.
        Ok(Err(error)) => (
            LatchrunCompletion::Failed {
                reason: error.to_string(),
            },
            Some(latchrun_error(&error)),
        ),
        // The submission task died; whether the command ran is unknown.
        Err(error) => (
            LatchrunCompletion::Unknown {
                reason: format!("the submission task failed: {}", error.message),
            },
            None,
        ),
    }
}

/// The response (or error) a recorded intent stands for.
fn recorded_result(effect: &EffectIntent) -> Result<LatchrunExecResult, ApiError> {
    let outcome = effect.payload.get("outcome");
    let text = |name: &str| {
        outcome
            .and_then(|outcome| outcome.get(name))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    match effect.status {
        EffectStatus::Succeeded => {
            let exit_code = outcome
                .and_then(|outcome| outcome.get("exit_code"))
                .and_then(Value::as_i64)
                .and_then(|code| i32::try_from(code).ok())
                .ok_or_else(|| internal("the recorded Latchrun outcome has no exit code"))?;
            Ok(LatchrunExecResult::Completed { exit_code })
        }
        EffectStatus::Failed if text("result") == "policy_denied" => {
            Ok(LatchrunExecResult::PolicyDenied {
                reason: text("reason"),
            })
        }
        EffectStatus::Failed => Err(ApiError::new(ErrorCode::Unavailable, text("error"))),
        EffectStatus::Unresolved => Ok(LatchrunExecResult::UnknownOutcome {
            reason: text("reason"),
        }),
        EffectStatus::Pending | EffectStatus::Admitted => Ok(LatchrunExecResult::UnknownOutcome {
            reason: "the command is still in flight or its outcome was lost".to_owned(),
        }),
    }
}

impl Service {
    /// Approve an alias for one exact command in one Latchrun session.
    pub(super) async fn add_latchrun_alias(
        &self,
        ctx: WriteContext,
        input: AddLatchrunAlias,
    ) -> Result<Response, ApiError> {
        let alias = self
            .store
            .run(move |store| store.add_latchrun_alias(&ctx, &input))
            .await?;
        Ok(Response::LatchrunAlias { alias })
    }

    /// A board's aliases.
    pub(super) async fn list_latchrun_aliases(&self, board: String) -> Result<Response, ApiError> {
        let aliases = self
            .store
            .run(move |store| store.list_latchrun_aliases(&board))
            .await?;
        Ok(Response::LatchrunAliases { aliases })
    }

    /// Remove an alias.
    pub(super) async fn remove_latchrun_alias(
        &self,
        ctx: WriteContext,
        board: String,
        name: String,
    ) -> Result<Response, ApiError> {
        let alias = self
            .store
            .run(move |store| store.remove_latchrun_alias(&ctx, &board, &name))
            .await?;
        Ok(Response::LatchrunAliasRemoved { name: alias.name })
    }

    /// Sessions of the local Latchrun service.
    pub(super) async fn list_latchrun_sessions(&self) -> Result<Response, ApiError> {
        let client = self.latchrun.0.clone();
        let sessions = blocking(move || client.list_sessions())
            .await?
            .map_err(|error| latchrun_error(&error))?;
        Ok(Response::LatchrunSessions {
            sessions: sessions.into_iter().map(session_info).collect(),
        })
    }

    /// Sessions for `status`: empty when Latchrun is not running.
    pub(super) async fn latchrun_sessions(&self) -> Vec<LatchrunSessionInfo> {
        let client = self.latchrun.0.clone();
        match blocking(move || client.list_sessions()).await {
            Ok(Ok(sessions)) => sessions.into_iter().map(session_info).collect(),
            Ok(Err(error)) => {
                tracing::debug!(%error, "no Latchrun sessions for status");
                Vec::new()
            }
            Err(error) => {
                tracing::debug!(error = %error.message, "no Latchrun sessions for status");
                Vec::new()
            }
        }
    }

    /// Run an alias for the holder of a live lease and record its status.
    pub(super) async fn exec_latchrun(
        &self,
        ctx: WriteContext,
        request: ExecRequest,
    ) -> Result<Response, ApiError> {
        let input = AdmitLatchrunExec {
            board: request.board,
            thread: request.thread,
            alias: request.alias,
            proof: request.proof,
        };
        // A retried request reports what the first one recorded; it never runs again.
        let (receipt_ctx, receipt_input) = (ctx.clone(), input.clone());
        if let Some(admission) = self
            .store
            .run(move |store| store.latchrun_exec_receipt(&receipt_ctx, &receipt_input))
            .await?
        {
            return self.replayed(admission).await;
        }
        self.check_worktree(&input).await?;
        let admit_ctx = ctx.clone();
        let admission = self
            .store
            .run(move |store| store.admit_latchrun_exec(&admit_ctx, &input))
            .await?;
        let submit = SubmitExactRequest {
            session: admission.alias.session.clone(),
            operation_id: admission.operation_id.clone(),
            argv: admission.alias.argv.clone(),
            // Latchrun cannot run a command in a requested directory yet; the session
            // profile's project directory is used instead.
            working_dir: None,
        };
        let client = self.latchrun.0.clone();
        let submitted = blocking(move || client.submit_exact(&submit)).await;
        let (completion, failure) = classify(submitted);
        let record = CompleteLatchrunExec {
            effect_id: admission.effect.id.clone(),
            completion,
        };
        // The caller's request ID already keys the admission. Completion is recorded at most
        // once per admitted intent, so it is written without one.
        let completion_ctx = WriteContext::new(ctx.actor()).map_err(|error| core_error(&error))?;
        let completed = self
            .store
            .run(move |store| store.complete_latchrun_exec(&completion_ctx, &record))
            .await?;
        if let Some(error) = failure {
            return Err(error);
        }
        let outcome = recorded_result(&completed.effect)?;
        if let LatchrunExecResult::UnknownOutcome { reason } = &outcome {
            tracing::warn!(
                alias = %admission.alias.name,
                operation = %admission.operation_id,
                %reason,
                "Latchrun outcome unknown; the intent needs manual reconciliation"
            );
        }
        Ok(Response::LatchrunExecuted {
            alias: admission.alias.name,
            operation_id: admission.operation_id,
            outcome,
            policy_denied_card: completed.policy_denied_card,
        })
    }

    /// Report the recorded status of an earlier, identical request.
    async fn replayed(&self, admission: LatchrunAdmission) -> Result<Response, ApiError> {
        let effect_id = admission.effect.id.clone();
        let effect = self
            .store
            .run(move |store| store.get_effect(&effect_id))
            .await?;
        Ok(Response::LatchrunExecuted {
            alias: admission.alias.name,
            operation_id: admission.operation_id,
            outcome: recorded_result(&effect)?,
            policy_denied_card: None,
        })
    }

    /// When the caller's attempt has a worktree, it must satisfy the alias's repository and
    /// worktree-root binding before anything is admitted.
    async fn check_worktree(&self, input: &AdmitLatchrunExec) -> Result<(), ApiError> {
        let (board, name, thread) = (input.board.clone(), input.alias.clone(), input.thread);
        let attempt_id = input.proof.attempt_id.clone();
        let (alias, worktree) = self
            .store
            .run(move |store| {
                let alias = store.get_latchrun_alias(&board, &name)?;
                let worktree = store
                    .get_thread(&board, thread)?
                    .attempts
                    .into_iter()
                    .find(|attempt| attempt.attempt_id == attempt_id)
                    .and_then(|attempt| attempt.worktree);
                Ok((alias, worktree))
            })
            .await?;
        let Some(worktree) = worktree else {
            return Ok(());
        };
        let binding = LatchrunAlias {
            name: alias.name,
            session: alias.session,
            argv: Vec::new(),
            repo_common_dir: alias.repo_common_dir,
            worktree_root_prefix: alias.worktree_root_prefix,
        };
        blocking(move || {
            let path = PathBuf::from(&worktree.path);
            let common_dir = WorktreeManager::resolve_git_common_dir(&path)
                .map_err(|error| workbench_error(&error))?;
            validate_worktree_binding(&binding, &path, Some(&common_dir))
                .map_err(|error| latchrun_error(&error))
        })
        .await?
    }

    /// Doctor probe. Latchrun is optional until a board configures an alias.
    pub(super) async fn latchrun_check(&self) -> DoctorCheck {
        let client = self.latchrun.0.clone();
        let pinged = blocking(move || {
            client
                .ping()
                .and_then(|version| client.list_sessions().map(|sessions| (version, sessions)))
        })
        .await;
        let in_use = self
            .store
            .run(|store| store.latchrun_aliases_configured())
            .await;
        let result = match (pinged, in_use) {
            (Ok(Ok((version, sessions))), _) => Ok(format!(
                "Latchrun {version} with {} session(s)",
                sessions.len()
            )),
            (Ok(Err(error)), Ok(false)) => Ok(format!(
                "not running (optional until 0.3 aliases are used): {error}"
            )),
            (Ok(Err(error)), Ok(true)) => Err(format!(
                "{error}; boards have Latchrun aliases configured, so start Latchrun"
            )),
            (Err(error), _) | (_, Err(error)) => Err(error.message),
        };
        check("latchrun", result)
    }
}
