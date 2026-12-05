//! Worktree and session bindings and durable effect intent status.

use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use serde_json::{Value, json};
use slateyard_model::{
    AttemptId, EffectId, EffectIntent, EffectStatus, LeaseAttempt, SessionHandle, WorktreeBinding,
};

use super::BoardStore;
use super::rows::{
    EFFECT_COLUMNS, NewEvent, attempt_by_id, board_by_name, effect_from_raw, effect_from_row,
    insert_event, query_effects, thread_row_by_id,
};
use crate::error::{CoreError, CoreResult};
use crate::types::WriteContext;

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Binding<'a> {
    Worktree(&'a WorktreeBinding),
    Session(&'a SessionHandle),
}

impl Binding<'_> {
    const fn op(&self) -> &'static str {
        match self {
            Self::Worktree(_) => "attach_worktree",
            Self::Session(_) => "attach_session",
        }
    }

    const fn column(&self) -> &'static str {
        match self {
            Self::Worktree(_) => "worktree_json",
            Self::Session(_) => "session_json",
        }
    }

    const fn event_kind(&self) -> &'static str {
        match self {
            Self::Worktree(_) => "worktree.attached",
            Self::Session(_) => "session.attached",
        }
    }

    fn to_value(&self) -> CoreResult<Value> {
        Ok(match self {
            Self::Worktree(binding) => serde_json::to_value(binding)?,
            Self::Session(binding) => serde_json::to_value(binding)?,
        })
    }
}

#[derive(Serialize)]
struct BindInput<'a> {
    attempt_id: &'a AttemptId,
    binding: &'a Binding<'a>,
}

#[derive(Serialize)]
struct EffectStatusInput<'a> {
    effect_id: &'a EffectId,
    status: EffectStatus,
    outcome: Option<&'a Value>,
}

const fn transition_allowed(from: EffectStatus, to: EffectStatus) -> bool {
    use EffectStatus::{Admitted, Failed, Pending, Succeeded, Unresolved};
    matches!(
        (from, to),
        (Pending, Admitted | Succeeded | Failed | Unresolved)
            | (Admitted, Succeeded | Failed | Unresolved)
            | (Unresolved, Succeeded | Failed)
    )
}

impl BoardStore {
    /// Record the worktree provisioned for an attempt.
    ///
    /// Bindings are accepted for closed attempts too, so an effect that finishes after
    /// expiry is recorded against the attempt that admitted it.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown attempt.
    pub fn attach_worktree(
        &mut self,
        ctx: &WriteContext,
        attempt_id: &AttemptId,
        worktree: &WorktreeBinding,
    ) -> CoreResult<LeaseAttempt> {
        self.bind(ctx, attempt_id, &Binding::Worktree(worktree))
    }

    /// Record the runner session started for an attempt.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown attempt and
    /// [`CoreError::InvalidInput`] if the handle names a different attempt.
    pub fn attach_session(
        &mut self,
        ctx: &WriteContext,
        attempt_id: &AttemptId,
        session: &SessionHandle,
    ) -> CoreResult<LeaseAttempt> {
        if &session.attempt_id != attempt_id {
            return Err(CoreError::invalid(
                "session handle belongs to a different attempt",
            ));
        }
        self.bind(ctx, attempt_id, &Binding::Session(session))
    }

    fn bind(
        &mut self,
        ctx: &WriteContext,
        attempt_id: &AttemptId,
        binding: &Binding<'_>,
    ) -> CoreResult<LeaseAttempt> {
        let input = BindInput {
            attempt_id,
            binding,
        };
        self.write(ctx, binding.op(), &input, |tx, env| {
            let attempt = attempt_by_id(tx, attempt_id)?
                .ok_or_else(|| CoreError::not_found("attempt", attempt_id.as_str()))?;
            let binding_json = binding.to_value()?;
            tx.execute(
                &format!(
                    "UPDATE lease_attempts SET {} = ?2 WHERE attempt_id = ?1",
                    binding.column()
                ),
                params![attempt_id.as_str(), serde_json::to_string(&binding_json)?],
            )?;
            let thread = thread_row_by_id(tx, attempt.model.thread_id.as_str())?;
            insert_event(
                tx,
                &env.now,
                &NewEvent::thread(
                    binding.event_kind(),
                    &thread,
                    env.actor,
                    attempt_id.as_str(),
                    json!({ "attempt_id": attempt_id, "binding": binding_json }),
                ),
            )?;
            attempt_by_id(tx, attempt_id)?
                .map(|a| a.model)
                .ok_or_else(|| CoreError::internal("attempt vanished"))
        })
    }

    /// Move an effect intent to a new status, optionally recording an outcome object.
    ///
    /// Allowed transitions: `pending → admitted | succeeded | failed | unresolved`,
    /// `admitted → succeeded | failed | unresolved`, and `unresolved → succeeded | failed`.
    /// Setting the current status again is a no-op.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown intent and [`CoreError::InvalidInput`]
    /// for a disallowed transition.
    pub fn record_effect_status(
        &mut self,
        ctx: &WriteContext,
        effect_id: &EffectId,
        status: EffectStatus,
        outcome: Option<&Value>,
    ) -> CoreResult<EffectIntent> {
        let input = EffectStatusInput {
            effect_id,
            status,
            outcome,
        };
        self.write(ctx, "record_effect_status", &input, |tx, env| {
            let mut intent = tx
                .query_row(
                    &format!("SELECT {EFFECT_COLUMNS} FROM effect_intents WHERE id = ?1"),
                    [effect_id.as_str()],
                    effect_from_row,
                )
                .optional()?
                .map(effect_from_raw)
                .transpose()?
                .ok_or_else(|| CoreError::not_found("effect", effect_id.as_str()))?;
            if intent.status == status && outcome.is_none() {
                return Ok(intent);
            }
            if intent.status != status && !transition_allowed(intent.status, status) {
                return Err(CoreError::invalid(format!(
                    "effect {} cannot move from {} to {}",
                    effect_id,
                    intent.status.as_str(),
                    status.as_str()
                )));
            }
            let previous = intent.status;
            if let Some(outcome) = outcome {
                if let Value::Object(map) = &mut intent.payload {
                    map.insert("outcome".to_owned(), outcome.clone());
                } else {
                    intent.payload = json!({ "params": intent.payload, "outcome": outcome });
                }
            }
            intent.status = status;
            intent.updated_at_ms = env.now.utc_ms;
            tx.execute(
                "UPDATE effect_intents SET status = ?2, payload_json = ?3, updated_at_ms = ?4
                 WHERE id = ?1",
                params![
                    effect_id.as_str(),
                    status.as_str(),
                    serde_json::to_string(&intent.payload)?,
                    env.now.utc_ms,
                ],
            )?;
            let thread = thread_row_by_id(tx, intent.thread_id.as_str())?;
            insert_event(
                tx,
                &env.now,
                &NewEvent::thread(
                    "effect.updated",
                    &thread,
                    env.actor,
                    effect_id.as_str(),
                    json!({
                        "effect_id": effect_id,
                        "attempt_id": intent.attempt_id,
                        "kind": intent.kind,
                        "from": previous,
                        "to": status,
                    }),
                ),
            )?;
            Ok(intent)
        })
    }

    /// List pending, admitted, and unresolved intents, optionally for one board.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board.
    pub fn list_open_effects(&self, board: Option<&str>) -> CoreResult<Vec<EffectIntent>> {
        self.read(|conn, _| {
            let board_id = board
                .map(|name| board_by_name(conn, name).map(|b| b.id))
                .transpose()?;
            query_effects(
                conn,
                "status IN ('pending', 'admitted', 'unresolved') AND (?1 IS NULL OR board_id = ?1)",
                [board_id.as_ref().map(slateyard_model::BoardId::as_str)],
            )
        })
    }

    /// List every intent recorded for an attempt.
    ///
    /// # Errors
    /// Returns a storage error.
    pub fn list_attempt_effects(&self, attempt_id: &AttemptId) -> CoreResult<Vec<EffectIntent>> {
        self.read(|conn, _| query_effects(conn, "attempt_id = ?1", [attempt_id.as_str()]))
    }
}
