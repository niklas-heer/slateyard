//! Operator-approved Latchrun aliases and the durable intents of the commands they run.
//!
//! An agent never chooses a command: it names an alias, and the store admits the alias's
//! exact argv only for the holder of a live lease, persisting an `admitted` `latchrun_exec`
//! intent with a fresh operation ID before the daemon touches the Latchrun socket. Cards,
//! events, and intent payloads name the alias and operation, never the argv or any output.

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::json;
use slateyard_model::{
    BoardId, EffectId, EffectIntent, EffectKind, EffectStatus, LatchrunAliasId,
    LatchrunAliasRecord, ThreadState,
};

use super::BoardStore;
use super::boards::validate_name;
use super::effects::{effect_by_id, set_status_in_tx};
use super::leases::verify_live_proof;
use super::rows::{
    NewEvent, board_by_name, insert_effect, insert_event, resolve_schema, thread_row_by_id,
};
use super::threads::post_in_tx;
use crate::error::{CoreError, CoreResult};
use crate::types::{
    AddLatchrunAlias, AdmitLatchrunExec, CompleteLatchrunExec, LatchrunAdmission,
    LatchrunCompleted, LatchrunCompletion, PostCard, WriteContext,
};

/// Most argv elements an alias may hold.
pub const MAX_ALIAS_ARGS: usize = 256;

/// Largest single argv element in bytes.
pub const MAX_ALIAS_ARG_BYTES: usize = 4096;

/// Longest Latchrun session name or ID.
const MAX_SESSION_BYTES: usize = 64;

/// Card type posted when Latchrun refuses a command.
pub const POLICY_DENIED_CARD: &str = "policy_denied";

const ALIAS_COLUMNS: &str = "id, board_id, name, session, argv_json, repo_common_dir, \
     worktree_root_prefix, approved_by, created_at_ms";

type AliasRaw = (
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    i64,
);

fn alias_from_row(row: &Row<'_>) -> rusqlite::Result<AliasRaw> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
    ))
}

fn alias_from_raw(raw: AliasRaw) -> CoreResult<LatchrunAliasRecord> {
    let (id, board_id, name, session, argv, repo, prefix, approved_by, created_at_ms) = raw;
    Ok(LatchrunAliasRecord {
        id: LatchrunAliasId::new(id)?,
        board_id: BoardId::new(board_id)?,
        name,
        session,
        argv: serde_json::from_str(&argv)?,
        repo_common_dir: repo,
        worktree_root_prefix: prefix,
        approved_by,
        created_at_ms,
    })
}

fn find_alias(
    conn: &Connection,
    board_id: &BoardId,
    name: &str,
) -> CoreResult<Option<LatchrunAliasRecord>> {
    conn.query_row(
        &format!("SELECT {ALIAS_COLUMNS} FROM latchrun_aliases WHERE board_id = ?1 AND name = ?2"),
        params![board_id.as_str(), name],
        alias_from_row,
    )
    .optional()?
    .map(alias_from_raw)
    .transpose()
}

fn alias_by_name(
    conn: &Connection,
    board_id: &BoardId,
    name: &str,
) -> CoreResult<LatchrunAliasRecord> {
    find_alias(conn, board_id, name)?.ok_or_else(|| CoreError::not_found("latchrun alias", name))
}

/// A Latchrun ID: 1–64 ASCII letters, digits, `_`, or `-`.
fn is_latchrun_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_SESSION_BYTES
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

fn check_alias(input: &AddLatchrunAlias) -> CoreResult<()> {
    validate_name("latchrun alias", &input.name)?;
    if !is_latchrun_id(&input.session) {
        return Err(CoreError::invalid(format!(
            "Latchrun session `{}` must be 1-{MAX_SESSION_BYTES} ASCII letters, digits, `_`, or `-`",
            input.session
        )));
    }
    let Some(program) = input.argv.first() else {
        return Err(CoreError::invalid("an alias needs a command to run"));
    };
    if !program.starts_with('/') {
        return Err(CoreError::invalid(
            "the alias command must start with an absolute executable path",
        ));
    }
    if input.argv.len() > MAX_ALIAS_ARGS {
        return Err(CoreError::invalid(format!(
            "an alias may hold at most {MAX_ALIAS_ARGS} arguments"
        )));
    }
    if input
        .argv
        .iter()
        .any(|arg| arg.len() > MAX_ALIAS_ARG_BYTES || arg.contains('\0'))
    {
        return Err(CoreError::invalid(format!(
            "alias arguments must be at most {MAX_ALIAS_ARG_BYTES} bytes without NUL bytes"
        )));
    }
    if let Some(prefix) = &input.worktree_root_prefix
        && !prefix.starts_with('/')
    {
        return Err(CoreError::invalid(
            "the worktree root prefix must be an absolute path",
        ));
    }
    Ok(())
}

/// Outcome stored on a finished intent, and the status it moves to.
fn completion_outcome(completion: &LatchrunCompletion) -> (EffectStatus, serde_json::Value) {
    match completion {
        LatchrunCompletion::Completed { exit_code } => (
            EffectStatus::Succeeded,
            json!({ "result": "completed", "exit_code": exit_code }),
        ),
        LatchrunCompletion::PolicyDenied { reason } => (
            EffectStatus::Failed,
            json!({ "result": "policy_denied", "reason": reason }),
        ),
        LatchrunCompletion::Unknown { reason } => (
            EffectStatus::Unresolved,
            json!({ "result": "unknown_outcome", "reason": reason }),
        ),
        LatchrunCompletion::Failed { reason } => (
            EffectStatus::Failed,
            json!({ "result": "not_run", "error": reason }),
        ),
    }
}

impl BoardStore {
    /// Approve an alias for one exact command in one Latchrun session. The board's Git
    /// common directory becomes the alias's repository binding. Emits
    /// `latchrun.alias_added` (without the argv).
    ///
    /// # Errors
    /// Returns [`CoreError::InvalidInput`] for a bad name, session, argv, or prefix,
    /// [`CoreError::NotFound`] for an unknown board, and [`CoreError::AlreadyExists`] when
    /// the board already has an alias with this name.
    pub fn add_latchrun_alias(
        &mut self,
        ctx: &WriteContext,
        input: &AddLatchrunAlias,
    ) -> CoreResult<LatchrunAliasRecord> {
        check_alias(input)?;
        self.write(ctx, "add_latchrun_alias", input, |tx, env| {
            let board = board_by_name(tx, &input.board)?;
            if find_alias(tx, &board.id, &input.name)?.is_some() {
                return Err(CoreError::AlreadyExists {
                    entity: "latchrun alias",
                    key: input.name.clone(),
                });
            }
            let alias = LatchrunAliasRecord {
                id: LatchrunAliasId::new(env.ids.next_ulid())?,
                board_id: board.id.clone(),
                name: input.name.clone(),
                session: input.session.clone(),
                argv: input.argv.clone(),
                repo_common_dir: board.git_common_dir.clone(),
                worktree_root_prefix: input.worktree_root_prefix.clone(),
                approved_by: env.actor.to_owned(),
                created_at_ms: env.now.utc_ms,
            };
            tx.execute(
                "INSERT INTO latchrun_aliases (id, board_id, name, session, argv_json,
                     repo_common_dir, worktree_root_prefix, approved_by, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    alias.id.as_str(),
                    board.id.as_str(),
                    alias.name,
                    alias.session,
                    serde_json::to_string(&alias.argv)?,
                    alias.repo_common_dir,
                    alias.worktree_root_prefix,
                    alias.approved_by,
                    alias.created_at_ms,
                ],
            )?;
            insert_event(
                tx,
                &env.now,
                &NewEvent {
                    kind: "latchrun.alias_added",
                    board_id: Some(&board.id),
                    channel_name: None,
                    thread_number: None,
                    actor: env.actor,
                    entity_id: alias.id.as_str(),
                    causal_id: None,
                    payload: json!({
                        "alias_id": alias.id,
                        "name": alias.name,
                        "session": alias.session,
                        "approved_by": alias.approved_by,
                    }),
                },
            )?;
            Ok(alias)
        })
    }

    /// Aliases on a board, ordered by name.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board.
    pub fn list_latchrun_aliases(&self, board: &str) -> CoreResult<Vec<LatchrunAliasRecord>> {
        self.read(|conn, _| {
            let board = board_by_name(conn, board)?;
            let mut stmt = conn.prepare(&format!(
                "SELECT {ALIAS_COLUMNS} FROM latchrun_aliases WHERE board_id = ?1 ORDER BY name"
            ))?;
            let raws = stmt
                .query_map([board.id.as_str()], alias_from_row)?
                .collect::<Result<Vec<_>, _>>()?;
            raws.into_iter().map(alias_from_raw).collect()
        })
    }

    /// One alias by name.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board or alias.
    pub fn get_latchrun_alias(&self, board: &str, name: &str) -> CoreResult<LatchrunAliasRecord> {
        self.read(|conn, _| {
            let board = board_by_name(conn, board)?;
            alias_by_name(conn, &board.id, name)
        })
    }

    /// Whether any board has a Latchrun alias, so the doctor knows Latchrun is in use.
    ///
    /// # Errors
    /// Returns a storage error.
    pub fn latchrun_aliases_configured(&self) -> CoreResult<bool> {
        self.read(|conn, _| {
            let found: Option<i64> = conn
                .query_row("SELECT 1 FROM latchrun_aliases LIMIT 1", [], |row| {
                    row.get(0)
                })
                .optional()?;
            Ok(found.is_some())
        })
    }

    /// Remove an alias so it can no longer run. Emits `latchrun.alias_removed`.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board or alias.
    pub fn remove_latchrun_alias(
        &mut self,
        ctx: &WriteContext,
        board: &str,
        name: &str,
    ) -> CoreResult<LatchrunAliasRecord> {
        let input = json!({ "board": board, "name": name });
        self.write(ctx, "remove_latchrun_alias", &input, |tx, env| {
            let board = board_by_name(tx, board)?;
            let alias = alias_by_name(tx, &board.id, name)?;
            tx.execute(
                "DELETE FROM latchrun_aliases WHERE id = ?1",
                [alias.id.as_str()],
            )?;
            insert_event(
                tx,
                &env.now,
                &NewEvent {
                    kind: "latchrun.alias_removed",
                    board_id: Some(&board.id),
                    channel_name: None,
                    thread_number: None,
                    actor: env.actor,
                    entity_id: alias.id.as_str(),
                    causal_id: None,
                    payload: json!({ "alias_id": alias.id, "name": alias.name }),
                },
            )?;
            Ok(alias)
        })
    }

    /// Admit one alias run for the holder of a live lease.
    ///
    /// Inside one write transaction the store checks that `input.proof` is the caller's live
    /// proof for the thread, then persists an `admitted` `latchrun_exec` intent carrying a
    /// fresh operation ID (and the alias and session, never the argv). The daemon submits
    /// the command only after this commits, so a crash can never lose track of a command
    /// that might have run.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board, thread, or alias, the lease
    /// errors of an invalid proof, and [`CoreError::InvalidInput`] for a closed thread.
    pub fn admit_latchrun_exec(
        &mut self,
        ctx: &WriteContext,
        input: &AdmitLatchrunExec,
    ) -> CoreResult<LatchrunAdmission> {
        self.write(ctx, "admit_latchrun_exec", input, |tx, env| {
            let board = board_by_name(tx, &input.board)?;
            let alias = alias_by_name(tx, &board.id, &input.alias)?;
            let row = super::rows::thread_row(tx, &board.id, input.thread)?;
            if row.state != ThreadState::Open {
                return Err(CoreError::invalid(format!(
                    "thread {} is {}; only open threads can run commands",
                    row.number,
                    row.state.as_str()
                )));
            }
            if input.proof.actor != env.actor {
                return Err(CoreError::stale(
                    row.number,
                    "proof actor does not match the requesting actor",
                ));
            }
            let attempt = verify_live_proof(tx, &row, &input.proof, &env.now)?;
            let operation_id = format!("sy-{}", env.ids.next_ulid());
            let mut effect = insert_effect(
                tx,
                env,
                &row,
                &attempt.model.attempt_id,
                EffectKind::LatchrunExec,
                json!({
                    "alias": alias.name,
                    "alias_id": alias.id,
                    "session": alias.session,
                    "operation_id": operation_id,
                }),
            )?;
            set_status_in_tx(tx, env, &mut effect, EffectStatus::Admitted, None)?;
            Ok(LatchrunAdmission {
                alias,
                effect,
                operation_id,
            })
        })
    }

    /// The admission an earlier `admit_latchrun_exec` with `ctx`'s request ID created.
    ///
    /// The daemon checks this before submitting, so a retried request reports the first
    /// run's recorded status instead of running the command twice.
    ///
    /// # Errors
    /// Returns [`CoreError::RequestConflict`] if the request ID was used for a different
    /// request, or a storage error.
    pub fn latchrun_exec_receipt(
        &self,
        ctx: &WriteContext,
        input: &AdmitLatchrunExec,
    ) -> CoreResult<Option<LatchrunAdmission>> {
        self.lookup_receipt(ctx, "admit_latchrun_exec", input)
    }

    /// One effect intent by ID.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown intent.
    pub fn get_effect(&self, effect_id: &EffectId) -> CoreResult<EffectIntent> {
        self.read(|conn, _| effect_by_id(conn, effect_id))
    }

    /// Record how an admitted Latchrun command ended.
    ///
    /// `Completed` succeeds the intent, `Failed` fails it, and `Unknown` flags it
    /// `unresolved` for manual reconciliation (it is never replayed). `PolicyDenied` fails
    /// the intent and, in the same transaction, posts a secret-free `policy_denied` card
    /// (alias, operation ID, and reason) to the thread as the requesting actor.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown intent and [`CoreError::InvalidInput`]
    /// for an intent that is not an admitted Latchrun command.
    pub fn complete_latchrun_exec(
        &mut self,
        ctx: &WriteContext,
        input: &CompleteLatchrunExec,
    ) -> CoreResult<LatchrunCompleted> {
        self.write(ctx, "complete_latchrun_exec", input, |tx, env| {
            let mut effect = effect_by_id(tx, &input.effect_id)?;
            if effect.kind != EffectKind::LatchrunExec {
                return Err(CoreError::invalid(format!(
                    "effect {} is a {} intent, not a Latchrun command",
                    effect.id,
                    effect.kind.as_str()
                )));
            }
            if effect.status != EffectStatus::Admitted {
                return Err(CoreError::invalid(format!(
                    "effect {} is already {}",
                    effect.id,
                    effect.status.as_str()
                )));
            }
            let (status, outcome) = completion_outcome(&input.completion);
            set_status_in_tx(tx, env, &mut effect, status, Some(&outcome))?;
            let policy_denied_card = match &input.completion {
                LatchrunCompletion::PolicyDenied { reason } => {
                    let thread = thread_row_by_id(tx, effect.thread_id.as_str())?;
                    let board_name = super::rows::board_name_by_id(tx, &thread.board_id)?;
                    let field = |name: &str| {
                        effect
                            .payload
                            .get(name)
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default()
                            .to_owned()
                    };
                    let schema = resolve_schema(tx, &thread.board_id, POLICY_DENIED_CARD)?;
                    let post = PostCard {
                        board: board_name,
                        thread: thread.number,
                        card_type: POLICY_DENIED_CARD.to_owned(),
                        data: json!({
                            "alias": field("alias"),
                            "operation_id": field("operation_id"),
                            "reason": reason,
                        }),
                        proof: None,
                    };
                    crate::schemas::validate_payload(
                        POLICY_DENIED_CARD,
                        &schema.schema,
                        &post.data,
                    )?;
                    Some(post_in_tx(tx, env, &post, &schema.id)?.card)
                }
                LatchrunCompletion::Completed { .. }
                | LatchrunCompletion::Unknown { .. }
                | LatchrunCompletion::Failed { .. } => None,
            };
            Ok(LatchrunCompleted {
                effect,
                policy_denied_card,
            })
        })
    }
}
