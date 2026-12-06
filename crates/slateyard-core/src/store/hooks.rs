//! Operator-approved hooks, their runs, causal ancestry, and the hook dispatch cursor.

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Value, json};
use slateyard_model::{
    APPROVAL_APPROVED, APPROVAL_PENDING, BoardEvent, BoardId, EventSeq, Hook, HookId, HookRun,
    HookRunId, ScriptKind, ScriptRevisionId,
};

use super::BoardStore;
use super::boards::{validate_label, validate_name};
use super::rows::{
    NewEvent, TxEnv, board_by_name, board_name_by_id, find_channel, insert_event, thread_number,
    to_i64, to_u64,
};
use super::scripts::script_detail;
use crate::error::{CoreError, CoreResult};
use crate::types::{
    AddHook, CIRCUIT_BREAKER_THRESHOLD, CausalAncestry, HookEvent, HookList, WriteContext,
};

/// Most recent hook runs returned by [`BoardStore::list_hooks`].
pub const MAX_HOOK_RUN_PAGE: usize = 50;

/// Largest page of events returned by [`BoardStore::hook_events_since`].
const MAX_HOOK_EVENT_PAGE: usize = 256;

/// `meta` key holding the last event sequence the hook dispatcher finished.
const HOOK_CURSOR_KEY: &str = "hook_cursor";

/// Hook run outcomes accepted by [`BoardStore::record_hook_run`].
pub const HOOK_RUN_STATUSES: &[&str] = &["succeeded", "failed", "skipped"];

/// Why a run of a hook that was disabled or removed while it ran was skipped.
pub const HOOK_DISABLED_WHILE_RUNNING: &str = "hook disabled while it ran";

/// Most projects one workspace hook's board filter may name.
const MAX_BOARD_FILTER: usize = 64;

const HOOK_COLUMNS: &str = "h.id, h.board_id, b.name, h.name, h.board_filter_json, \
     h.script_name, h.script_revision, h.script_revision_id, h.script_digest, h.event_kind, \
     h.channel_filter, h.card_type_filter, h.label_filter, h.enabled, h.approval_status, \
     h.consecutive_failures, h.disabled_reason, h.approved_by, h.created_at_ms";

const HOOK_FROM: &str = "hooks h LEFT JOIN boards b ON b.id = h.board_id";

struct HookRaw {
    id: String,
    board_id: Option<String>,
    board: Option<String>,
    name: String,
    board_filter: Option<String>,
    script_name: String,
    script_revision: i64,
    script_revision_id: String,
    script_digest: String,
    event_kind: String,
    channel_filter: Option<String>,
    card_type_filter: Option<String>,
    label_filter: Option<String>,
    enabled: i64,
    approval_status: String,
    consecutive_failures: i64,
    disabled_reason: Option<String>,
    approved_by: String,
    created_at_ms: i64,
}

fn hook_from_row(row: &Row<'_>) -> rusqlite::Result<HookRaw> {
    Ok(HookRaw {
        id: row.get(0)?,
        board_id: row.get(1)?,
        board: row.get(2)?,
        name: row.get(3)?,
        board_filter: row.get(4)?,
        script_name: row.get(5)?,
        script_revision: row.get(6)?,
        script_revision_id: row.get(7)?,
        script_digest: row.get(8)?,
        event_kind: row.get(9)?,
        channel_filter: row.get(10)?,
        card_type_filter: row.get(11)?,
        label_filter: row.get(12)?,
        enabled: row.get(13)?,
        approval_status: row.get(14)?,
        consecutive_failures: row.get(15)?,
        disabled_reason: row.get(16)?,
        approved_by: row.get(17)?,
        created_at_ms: row.get(18)?,
    })
}

fn hook_from_raw(raw: HookRaw) -> CoreResult<Hook> {
    Ok(Hook {
        id: HookId::new(raw.id)?,
        board_id: raw.board_id.map(BoardId::new).transpose()?,
        board: raw.board,
        name: raw.name,
        board_filter: raw
            .board_filter
            .map(|text| serde_json::from_str(&text))
            .transpose()?
            .unwrap_or_default(),
        script_name: raw.script_name,
        script_revision: u32::try_from(raw.script_revision)
            .map_err(|_| CoreError::internal("hook script revision out of range"))?,
        script_revision_id: ScriptRevisionId::new(raw.script_revision_id)?,
        script_digest: raw.script_digest,
        event_kind: raw.event_kind,
        channel_filter: raw.channel_filter,
        card_type_filter: raw.card_type_filter,
        label_filter: raw.label_filter,
        enabled: raw.enabled != 0,
        approval_status: raw.approval_status,
        consecutive_failures: u32::try_from(raw.consecutive_failures)
            .map_err(|_| CoreError::internal("hook failure count out of range"))?,
        disabled_reason: raw.disabled_reason,
        approved_by: raw.approved_by,
        created_at_ms: raw.created_at_ms,
    })
}

fn query_hooks(
    conn: &Connection,
    where_clause: &str,
    params: impl rusqlite::Params,
) -> CoreResult<Vec<Hook>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {HOOK_COLUMNS} FROM {HOOK_FROM} WHERE {where_clause}"
    ))?;
    let raws = stmt
        .query_map(params, hook_from_row)?
        .collect::<Result<Vec<_>, _>>()?;
    raws.into_iter().map(hook_from_raw).collect()
}

/// The hook with this ID, unless it was removed.
pub fn live_hook(conn: &Connection, id: &HookId) -> CoreResult<Option<Hook>> {
    Ok(
        query_hooks(conn, "h.id = ?1 AND h.removed_at_ms IS NULL", [id.as_str()])?
            .into_iter()
            .next(),
    )
}

/// The live hook called `name` in one scope (`None` for the workspace).
fn named_hook(conn: &Connection, scope: Option<&BoardId>, name: &str) -> CoreResult<Hook> {
    query_hooks(
        conn,
        "h.board_id IS ?1 AND h.name = ?2 AND h.removed_at_ms IS NULL",
        params![scope.map(BoardId::as_str), name],
    )?
    .into_iter()
    .next()
    .ok_or_else(|| CoreError::not_found("hook", name))
}

/// Whether a hook's project filter and payload pre-filters let an event of `board` with
/// `payload` through. Checked in Rust before any Lua worker is spawned.
#[must_use]
pub fn hook_accepts(hook: &Hook, board: &str, payload: &Value) -> bool {
    let field = |name: &str| payload.get(name).and_then(Value::as_str);
    (hook.board_filter.is_empty() || hook.board_filter.iter().any(|name| name == board))
        && hook
            .card_type_filter
            .as_deref()
            .is_none_or(|wanted| field("card_type") == Some(wanted))
        && hook
            .label_filter
            .as_deref()
            .is_none_or(|wanted| field("label") == Some(wanted))
}

fn hook_event_payload(hook: &Hook) -> Value {
    json!({
        "hook_id": hook.id,
        "name": hook.name,
        "board": hook.board,
        "board_filter": hook.board_filter,
        "script": hook.script_name,
        "revision": hook.script_revision,
        "revision_id": hook.script_revision_id,
        "digest": hook.script_digest,
        "event_kind": hook.event_kind,
        "channel": hook.channel_filter,
        "card_type": hook.card_type_filter,
        "label": hook.label_filter,
        "enabled": hook.enabled,
        "approval_status": hook.approval_status,
        "consecutive_failures": hook.consecutive_failures,
        "disabled_reason": hook.disabled_reason,
        "approved_by": hook.approved_by,
    })
}

/// Insert a hook lifecycle event (`hook.added`, `hook.enabled`, and so on).
fn hook_event(conn: &Connection, env: &TxEnv<'_>, kind: &str, hook: &Hook) -> CoreResult<EventSeq> {
    insert_event(
        conn,
        &env.now,
        &NewEvent {
            kind,
            board_id: hook.board_id.as_ref(),
            channel_name: hook.channel_filter.as_deref(),
            thread_number: None,
            actor: env.actor,
            entity_id: hook.id.as_str(),
            causal_id: None,
            payload: hook_event_payload(hook),
        },
    )
}

fn reload_hook(conn: &Connection, id: &HookId) -> CoreResult<Hook> {
    query_hooks(conn, "h.id = ?1", [id.as_str()])?
        .into_iter()
        .next()
        .ok_or_else(|| CoreError::internal("hook vanished"))
}

/// Count a failed run and disable the hook once it failed [`CIRCUIT_BREAKER_THRESHOLD`]
/// times in a row, emitting `hook.disabled`. A successful run resets the count.
fn track_hook_outcome(
    conn: &Connection,
    env: &TxEnv<'_>,
    hook_id: &HookId,
    status: &str,
) -> CoreResult<()> {
    match status {
        "succeeded" => {
            conn.execute(
                "UPDATE hooks SET consecutive_failures = 0, disabled_reason = NULL WHERE id = ?1",
                [hook_id.as_str()],
            )?;
        }
        "failed" => {
            conn.execute(
                "UPDATE hooks SET consecutive_failures = consecutive_failures + 1 WHERE id = ?1",
                [hook_id.as_str()],
            )?;
            let hook = reload_hook(conn, hook_id)?;
            if hook.enabled && hook.consecutive_failures >= CIRCUIT_BREAKER_THRESHOLD {
                let reason = format!(
                    "circuit_breaker: disabled after {} consecutive failures",
                    hook.consecutive_failures
                );
                conn.execute(
                    "UPDATE hooks SET enabled = 0, disabled_reason = ?2 WHERE id = ?1",
                    params![hook_id.as_str(), reason],
                )?;
                hook_event(conn, env, "hook.disabled", &reload_hook(conn, hook_id)?)?;
            }
        }
        _ => {}
    }
    Ok(())
}

const RUN_COLUMNS: &str = "r.id, r.hook_id, r.event_seq, r.status, r.error, \
     r.mutations_applied, r.created_at_ms, eb.name";

type RunRaw = (
    String,
    String,
    i64,
    String,
    Option<String>,
    i64,
    i64,
    Option<String>,
);

fn run_from_row(row: &Row<'_>) -> rusqlite::Result<RunRaw> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
    ))
}

fn run_from_raw(raw: RunRaw) -> CoreResult<HookRun> {
    let (id, hook_id, seq, status, error, mutations, created_at_ms, board) = raw;
    Ok(HookRun {
        id: HookRunId::new(id)?,
        hook_id: HookId::new(hook_id)?,
        event_seq: EventSeq::new(to_u64(seq, "event seq")?),
        board,
        status,
        error,
        mutations_applied: u32::try_from(mutations)
            .map_err(|_| CoreError::internal("hook mutation count out of range"))?,
        created_at_ms,
    })
}

fn ancestry_from_raw(depth: i64, hooks: Option<String>) -> CoreResult<CausalAncestry> {
    Ok(CausalAncestry {
        depth: u32::try_from(depth)
            .map_err(|_| CoreError::internal("causal depth out of range"))?,
        hooks: hooks
            .map(|text| serde_json::from_str(&text))
            .transpose()?
            .unwrap_or_default(),
    })
}

/// The ancestry of events produced by `hook` running on an event with `parent` ancestry.
pub fn extend_ancestry(parent: &CausalAncestry, hook: &HookId) -> CoreResult<CausalAncestry> {
    let mut hooks = parent.hooks.clone();
    hooks.push(hook.clone());
    Ok(CausalAncestry {
        depth: parent
            .depth
            .checked_add(1)
            .ok_or_else(|| CoreError::internal("causal depth overflow"))?,
        hooks,
    })
}

/// Stamp every event written after `after` in this transaction with a causal ID and ancestry.
pub fn stamp_events(
    conn: &Connection,
    after: EventSeq,
    causal_id: &str,
    ancestry: &CausalAncestry,
) -> CoreResult<()> {
    let hooks = (!ancestry.hooks.is_empty())
        .then(|| serde_json::to_string(&ancestry.hooks))
        .transpose()?;
    conn.execute(
        "UPDATE events SET causal_id = ?2, causal_depth = ?3, causal_hooks = ?4 WHERE seq > ?1",
        params![
            to_i64(after.get(), "event seq")?,
            causal_id,
            i64::from(ancestry.depth),
            hooks,
        ],
    )?;
    Ok(())
}

/// Kind, board, channel, thread, causal depth, and causal hooks of a triggering event.
type TriggerRaw = (
    String,
    Option<String>,
    Option<String>,
    Option<i64>,
    i64,
    Option<String>,
);

/// A hook run to record.
#[derive(Debug, Clone, Copy)]
pub struct NewHookRun<'a> {
    pub id: &'a HookRunId,
    pub hook: &'a Hook,
    pub event_seq: EventSeq,
    pub status: &'a str,
    pub error: Option<&'a str>,
    pub mutations_applied: u32,
}

/// The name of the project with ID `id`, if any.
fn board_name(conn: &Connection, id: Option<&str>) -> CoreResult<Option<String>> {
    let Some(id) = id else { return Ok(None) };
    Ok(conn
        .query_row("SELECT name FROM boards WHERE id = ?1", [id], |row| {
            row.get(0)
        })
        .optional()?)
}

/// Insert a hook run and, unless it was skipped, a `hook.ran` event scoped like the
/// triggering event. The event is stamped with the run as its cause and the triggering
/// ancestry extended by this hook, so a hook listening to `hook.ran` never re-triggers itself.
/// Failed runs count towards the hook's circuit breaker; successful runs reset it.
///
/// Fails with [`CoreError::AlreadyExists`] when the hook already ran for this event.
pub fn insert_hook_run(
    conn: &Connection,
    env: &TxEnv<'_>,
    run: &NewHookRun<'_>,
) -> CoreResult<HookRun> {
    let NewHookRun {
        id: run_id,
        hook,
        event_seq,
        status,
        error,
        mutations_applied,
    } = *run;
    if !HOOK_RUN_STATUSES.contains(&status) {
        return Err(CoreError::invalid(format!(
            "hook run status must be one of {}",
            HOOK_RUN_STATUSES.join(", ")
        )));
    }
    let seq = to_i64(event_seq.get(), "event seq")?;
    let trigger: Option<TriggerRaw> = conn
        .query_row(
            "SELECT kind, board_id, channel_name, thread_number, causal_depth, causal_hooks
             FROM events WHERE seq = ?1",
            [seq],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional()?;
    let (kind, event_board, channel, number, depth, hooks) =
        trigger.ok_or_else(|| CoreError::not_found("event", event_seq.to_string()))?;
    let board = board_name(conn, event_board.as_deref())?;
    let inserted = conn.execute(
        "INSERT OR IGNORE INTO hook_runs (id, hook_id, event_seq, status, error,
                                          mutations_applied, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            run_id.as_str(),
            hook.id.as_str(),
            seq,
            status,
            error,
            i64::from(mutations_applied),
            env.now.utc_ms,
        ],
    )?;
    if inserted == 0 {
        return Err(CoreError::AlreadyExists {
            entity: "hook run",
            key: format!("{}@{event_seq}", hook.name),
        });
    }
    if status != "skipped" {
        let before = super::rows::current_cursor(conn)?;
        let event_board = event_board.map(BoardId::new).transpose()?;
        insert_event(
            conn,
            &env.now,
            &NewEvent {
                kind: "hook.ran",
                board_id: event_board.as_ref().or(hook.board_id.as_ref()),
                channel_name: channel.as_deref(),
                thread_number: number.map(thread_number).transpose()?,
                actor: env.actor,
                entity_id: run_id.as_str(),
                causal_id: None,
                payload: json!({
                    "run_id": run_id,
                    "hook_id": hook.id,
                    "hook": hook.name,
                    "script": hook.script_name,
                    "revision": hook.script_revision,
                    "trigger_seq": event_seq,
                    "trigger_kind": kind,
                    "status": status,
                    "error": error,
                    "mutations_applied": mutations_applied,
                }),
            },
        )?;
        track_hook_outcome(conn, env, &hook.id, status)?;
        let ancestry = extend_ancestry(&ancestry_from_raw(depth, hooks)?, &hook.id)?;
        stamp_events(conn, before, run_id.as_str(), &ancestry)?;
    }
    Ok(HookRun {
        id: run_id.clone(),
        hook_id: hook.id.clone(),
        event_seq,
        board,
        status: status.to_owned(),
        error: error.map(str::to_owned),
        mutations_applied,
        created_at_ms: env.now.utc_ms,
    })
}

/// Check the request fields of an `add_hook` call.
fn check_add_hook(input: &AddHook) -> CoreResult<()> {
    validate_name("hook", &input.name)?;
    validate_name("event kind", &input.event_kind)?;
    if input.script_name.trim().is_empty() {
        return Err(CoreError::invalid("a hook needs a script"));
    }
    if let Some(channel) = &input.channel_filter {
        validate_name("channel", channel)?;
    }
    if let Some(card_type) = &input.card_type_filter {
        validate_name("card type", card_type)?;
    }
    if let Some(label) = &input.label_filter {
        validate_label(label)?;
    }
    if !input.board_filter.is_empty() && input.board.is_some() {
        return Err(CoreError::invalid(
            "a board filter only applies to workspace hooks; a project hook already belongs \
             to one project",
        ));
    }
    if input.board_filter.len() > MAX_BOARD_FILTER {
        return Err(CoreError::invalid(format!(
            "a hook may be limited to at most {MAX_BOARD_FILTER} projects"
        )));
    }
    for board in &input.board_filter {
        validate_name("board", board)?;
    }
    Ok(())
}

impl BoardStore {
    /// Approve a hook: pin the exact runnable revision (latest when unspecified) and its
    /// digest, and record the approving actor. Emits `hook.added`.
    ///
    /// `input.board: None` adds a workspace hook that runs a workspace package on matching
    /// events of every project (or only of the projects in `board_filter`). With
    /// `pending_approval`, the hook is stored `pending` and disabled until an operator
    /// enables it with [`BoardStore::set_hook_enabled`].
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board, channel, script, or revision,
    /// [`CoreError::InvalidInput`] for bad names or filters or a library script, and
    /// [`CoreError::AlreadyExists`] when a live hook in the same scope already uses the name.
    pub fn add_hook(&mut self, ctx: &WriteContext, input: &AddHook) -> CoreResult<Hook> {
        check_add_hook(input)?;
        self.write(ctx, "add_hook", input, |tx, env| {
            let board = input
                .board
                .as_deref()
                .map(|name| board_by_name(tx, name))
                .transpose()?;
            let scope = board.as_ref().map(|board| &board.id);
            if let (Some(board), Some(channel)) = (&board, &input.channel_filter)
                && find_channel(tx, &board.id, channel)?.is_none()
            {
                return Err(CoreError::not_found("channel", channel.as_str()));
            }
            for name in &input.board_filter {
                board_by_name(tx, name)?;
            }
            let script = script_detail(tx, scope, &input.script_name, input.script_revision)?;
            if script.package.kind != ScriptKind::Runnable {
                return Err(CoreError::invalid(format!(
                    "`{}` is a library; hooks run runnable scripts",
                    input.script_name
                )));
            }
            let taken: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM hooks WHERE board_id IS ?1 AND name = ?2 AND removed_at_ms IS NULL",
                    params![scope.map(BoardId::as_str), input.name],
                    |row| row.get(0),
                )
                .optional()?;
            if taken.is_some() {
                return Err(CoreError::AlreadyExists {
                    entity: "hook",
                    key: input.name.clone(),
                });
            }
            let mut board_filter = input.board_filter.clone();
            board_filter.sort();
            board_filter.dedup();
            let hook = Hook {
                id: HookId::new(env.ids.next_ulid())?,
                board_id: scope.cloned(),
                board: board.as_ref().map(|board| board.name.clone()),
                name: input.name.clone(),
                board_filter,
                script_name: script.revision.name.clone(),
                script_revision: script.revision.revision,
                script_revision_id: script.revision.id.clone(),
                script_digest: script.revision.digest,
                event_kind: input.event_kind.clone(),
                channel_filter: input.channel_filter.clone(),
                card_type_filter: input.card_type_filter.clone(),
                label_filter: input.label_filter.clone(),
                enabled: !input.pending_approval,
                approval_status: if input.pending_approval {
                    APPROVAL_PENDING
                } else {
                    APPROVAL_APPROVED
                }
                .to_owned(),
                consecutive_failures: 0,
                disabled_reason: None,
                approved_by: env.actor.to_owned(),
                created_at_ms: env.now.utc_ms,
            };
            let board_filter_json = (!hook.board_filter.is_empty())
                .then(|| serde_json::to_string(&hook.board_filter))
                .transpose()?;
            tx.execute(
                "INSERT INTO hooks (id, board_id, name, board_filter_json, script_name,
                                    script_revision, script_revision_id, script_digest,
                                    event_kind, channel_filter, card_type_filter, label_filter,
                                    enabled, approval_status, approved_by, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
                params![
                    hook.id.as_str(),
                    scope.map(BoardId::as_str),
                    hook.name,
                    board_filter_json,
                    hook.script_name,
                    i64::from(hook.script_revision),
                    hook.script_revision_id.as_str(),
                    hook.script_digest,
                    hook.event_kind,
                    hook.channel_filter,
                    hook.card_type_filter,
                    hook.label_filter,
                    i64::from(hook.enabled),
                    hook.approval_status,
                    hook.approved_by,
                    hook.created_at_ms,
                ],
            )?;
            let added = hook_event(tx, env, "hook.added", &hook)?;
            // Only events after the approval trigger the hook, so a dispatcher backlog never
            // runs a newly approved hook on history.
            tx.execute(
                "UPDATE hooks SET activated_at_seq = ?2 WHERE id = ?1",
                params![hook.id.as_str(), to_i64(added.get(), "event seq")?],
            )?;
            Ok(hook)
        })
    }

    /// Live hooks and their most recent runs.
    ///
    /// With a project, its own hooks plus the workspace hooks that apply to it, and the runs
    /// triggered by its events. Without one, every hook (workspace and all projects) and the
    /// most recent runs overall.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board.
    pub fn list_hooks(&self, board: Option<&str>) -> CoreResult<HookList> {
        self.read(|conn, _| {
            let board = board.map(|name| board_by_name(conn, name)).transpose()?;
            let scope = board.as_ref().map(|board| board.id.as_str());
            let hooks = query_hooks(
                conn,
                "h.removed_at_ms IS NULL AND (?1 IS NULL OR h.board_id IS NULL OR h.board_id = ?1)
                 ORDER BY h.board_id IS NOT NULL, ifnull(b.name, ''), h.name",
                [scope],
            )?
            .into_iter()
            .filter(|hook| match &board {
                Some(board) if hook.board_id.is_none() => {
                    hook.board_filter.is_empty()
                        || hook.board_filter.iter().any(|name| name == &board.name)
                }
                _ => true,
            })
            .collect();
            let mut stmt = conn.prepare(&format!(
                "SELECT {RUN_COLUMNS} FROM hook_runs r
                 JOIN hooks h ON h.id = r.hook_id
                 JOIN events e ON e.seq = r.event_seq
                 LEFT JOIN boards eb ON eb.id = e.board_id
                 WHERE ?1 IS NULL OR h.board_id = ?1 OR (h.board_id IS NULL AND e.board_id = ?1)
                 ORDER BY r.rowid DESC LIMIT ?2"
            ))?;
            let raws = stmt
                .query_map(
                    params![scope, i64::try_from(MAX_HOOK_RUN_PAGE).unwrap_or(i64::MAX)],
                    run_from_row,
                )?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(HookList {
                hooks,
                recent_runs: raws
                    .into_iter()
                    .map(run_from_raw)
                    .collect::<CoreResult<_>>()?,
            })
        })
    }

    /// Enable or disable a hook. Emits `hook.enabled` or `hook.disabled`; a hook already in
    /// the requested state is returned unchanged.
    ///
    /// Enabling a `pending` hook approves it (`approved_by` becomes the caller) and needs
    /// `allow_approval` (the daemon grants it to operators only). Enabling always resets the
    /// failure count and the circuit breaker reason, and only events after it trigger the
    /// hook.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board or hook and
    /// [`CoreError::PermissionDenied`] when approval is needed but not allowed.
    pub fn set_hook_enabled(
        &mut self,
        ctx: &WriteContext,
        board: Option<&str>,
        name: &str,
        enabled: bool,
        allow_approval: bool,
    ) -> CoreResult<Hook> {
        let input = json!({ "board": board, "name": name, "enabled": enabled });
        self.write(ctx, "set_hook_enabled", &input, |tx, env| {
            let scope = board
                .map(|name| board_by_name(tx, name))
                .transpose()?
                .map(|board| board.id);
            let hook = named_hook(tx, scope.as_ref(), name)?;
            let pending = hook.approval_status == APPROVAL_PENDING;
            if hook.enabled == enabled && !pending {
                return Ok(hook);
            }
            if !enabled {
                if !hook.enabled {
                    return Ok(hook);
                }
                tx.execute(
                    "UPDATE hooks SET enabled = 0, disabled_reason = NULL WHERE id = ?1",
                    [hook.id.as_str()],
                )?;
                let hook = reload_hook(tx, &hook.id)?;
                hook_event(tx, env, "hook.disabled", &hook)?;
                return Ok(hook);
            }
            if pending && !allow_approval {
                return Err(CoreError::PermissionDenied(format!(
                    "hook `{name}` is waiting for an operator's approval; only an operator can \
                     enable it"
                )));
            }
            tx.execute(
                "UPDATE hooks SET enabled = 1, approval_status = 'approved',
                                  approved_by = CASE WHEN approval_status = 'pending' THEN ?2
                                                     ELSE approved_by END,
                                  consecutive_failures = 0, disabled_reason = NULL
                 WHERE id = ?1",
                params![hook.id.as_str(), env.actor],
            )?;
            let hook = reload_hook(tx, &hook.id)?;
            let seq = hook_event(tx, env, "hook.enabled", &hook)?;
            tx.execute(
                "UPDATE hooks SET activated_at_seq = ?2 WHERE id = ?1",
                params![hook.id.as_str(), to_i64(seq.get(), "event seq")?],
            )?;
            Ok(hook)
        })
    }

    /// Remove a hook so it never runs again. Its run history is kept. Emits `hook.removed`.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board or hook.
    pub fn remove_hook(
        &mut self,
        ctx: &WriteContext,
        board: Option<&str>,
        name: &str,
    ) -> CoreResult<Hook> {
        let input = json!({ "board": board, "name": name });
        self.write(ctx, "remove_hook", &input, |tx, env| {
            let scope = board
                .map(|name| board_by_name(tx, name))
                .transpose()?
                .map(|board| board.id);
            let hook = named_hook(tx, scope.as_ref(), name)?;
            tx.execute(
                "UPDATE hooks SET enabled = 0, removed_at_ms = ?2 WHERE id = ?1",
                params![hook.id.as_str(), env.now.utc_ms],
            )?;
            insert_event(
                tx,
                &env.now,
                &NewEvent {
                    kind: "hook.removed",
                    board_id: hook.board_id.as_ref(),
                    channel_name: hook.channel_filter.as_deref(),
                    thread_number: None,
                    actor: env.actor,
                    entity_id: hook.id.as_str(),
                    causal_id: None,
                    payload: json!({ "hook_id": hook.id, "name": hook.name }),
                },
            )?;
            Ok(Hook {
                enabled: false,
                ..hook
            })
        })
    }

    /// Enabled, live hooks that the event `event_seq` of `event_kind` on `board_id` in
    /// `channel_name` with `payload` triggers: the project's own hooks first, then workspace
    /// hooks whose project filter includes the project, each ordered by name.
    ///
    /// Card type and label pre-filters are checked here, so a non-matching event never
    /// reaches a Lua worker. A hook only matches events written after it was approved (or
    /// last enabled), so a dispatcher catching up on a backlog never runs it on older events.
    ///
    /// # Errors
    /// Returns a storage error.
    pub fn list_matching_hooks(
        &self,
        board_id: &BoardId,
        event_kind: &str,
        channel_name: Option<&str>,
        event_seq: EventSeq,
        payload: &Value,
    ) -> CoreResult<Vec<Hook>> {
        let seq = to_i64(event_seq.get(), "event seq")?;
        self.read(|conn, _| {
            let board = board_name_by_id(conn, board_id)?;
            let hooks = query_hooks(
                conn,
                "(h.board_id = ?1 OR h.board_id IS NULL) AND h.event_kind = ?2
                 AND h.enabled = 1 AND h.removed_at_ms IS NULL
                 AND (h.channel_filter IS NULL OR h.channel_filter = ?3)
                 AND h.activated_at_seq < ?4
                 ORDER BY h.board_id IS NULL, h.name",
                params![board_id.as_str(), event_kind, channel_name, seq],
            )?;
            Ok(hooks
                .into_iter()
                .filter(|hook| hook_accepts(hook, &board, payload))
                .collect())
        })
    }

    /// Whether a hook already has a recorded run for an event.
    ///
    /// # Errors
    /// Returns a storage error.
    pub fn hook_run_recorded(&self, hook_id: &HookId, event_seq: EventSeq) -> CoreResult<bool> {
        let seq = to_i64(event_seq.get(), "event seq")?;
        self.read(|conn, _| {
            let found: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM hook_runs WHERE hook_id = ?1 AND event_seq = ?2",
                    params![hook_id.as_str(), seq],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(found.is_some())
        })
    }

    /// Record a hook run that committed no plan (`failed` or `skipped`; successful runs are
    /// recorded by [`BoardStore::apply_script_plan`] in the plan's own transaction).
    ///
    /// Runs are unique per `(hook_id, event_seq)`, so a hook never runs twice for one event.
    /// Failed runs emit `hook.ran` and appear as `hook_failed` attention items. A failed run
    /// of a hook that is no longer enabled is recorded as `skipped` instead.
    ///
    /// # Errors
    /// Returns [`CoreError::AlreadyExists`] if the hook already ran for the event, and
    /// [`CoreError::NotFound`] for an unknown hook or event.
    pub fn record_hook_run(
        &mut self,
        hook_id: &HookId,
        event_seq: EventSeq,
        status: &str,
        error: Option<&str>,
        mutations_applied: u32,
    ) -> CoreResult<HookRun> {
        self.system_write(|tx, env| {
            let hook = query_hooks(tx, "h.id = ?1", [hook_id.as_str()])?
                .into_iter()
                .next()
                .ok_or_else(|| CoreError::not_found("hook", hook_id.as_str()))?;
            let run_id = HookRunId::new(env.ids.next_ulid())?;
            // A hook disabled or removed while it ran does not count the failure.
            let (status, error) = if status == "failed" && !hook.enabled {
                ("skipped", Some(HOOK_DISABLED_WHILE_RUNNING))
            } else {
                (status, error)
            };
            let actor = format!("hook:{}", hook.name);
            let env = TxEnv {
                now: env.now.clone(),
                ids: env.ids,
                actor: &actor,
            };
            insert_hook_run(
                tx,
                &env,
                &NewHookRun {
                    id: &run_id,
                    hook: &hook,
                    event_seq,
                    status,
                    error,
                    mutations_applied,
                },
            )
        })
    }

    /// Last event sequence the hook dispatcher has finished.
    ///
    /// # Errors
    /// Returns a storage error.
    pub fn hook_cursor(&self) -> CoreResult<EventSeq> {
        self.read(|conn, _| {
            let raw: Option<String> = conn
                .query_row(
                    "SELECT value FROM meta WHERE key = ?1",
                    [HOOK_CURSOR_KEY],
                    |row| row.get(0),
                )
                .optional()?;
            let value = raw
                .map(|text| {
                    text.parse::<u64>()
                        .map_err(|_| CoreError::internal("hook cursor is not a number"))
                })
                .transpose()?
                .unwrap_or(0);
            Ok(EventSeq::new(value))
        })
    }

    /// Move the hook dispatcher cursor forward to `seq` (never backwards).
    ///
    /// # Errors
    /// Returns a storage error.
    pub fn advance_hook_cursor(&mut self, seq: EventSeq) -> CoreResult<()> {
        let current = self.hook_cursor()?;
        if seq <= current {
            return Ok(());
        }
        self.system_write(|tx, _| {
            tx.execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                params![HOOK_CURSOR_KEY, seq.get().to_string()],
            )?;
            Ok(())
        })
    }

    /// Events strictly after `after` with their causal ancestry, oldest first.
    ///
    /// Fleet-wide events (`board_id: None`) are included so the dispatcher cursor moves
    /// past them; no hook ever matches them, since hooks act on a project's events.
    ///
    /// # Errors
    /// Returns a storage error.
    pub fn hook_events_since(&self, after: EventSeq, limit: usize) -> CoreResult<Vec<HookEvent>> {
        let limit = limit.clamp(1, MAX_HOOK_EVENT_PAGE);
        let after = to_i64(after.get(), "event cursor")?;
        self.read(|conn, _| {
            let mut stmt = conn.prepare(
                "SELECT seq, event_version, kind, board_id, channel_name, thread_number, actor,
                        entity_id, causal_id, payload_json, created_at_ms, causal_depth,
                        causal_hooks
                 FROM events WHERE seq > ?1 ORDER BY seq LIMIT ?2",
            )?;
            let raws = stmt
                .query_map(
                    params![after, i64::try_from(limit).unwrap_or(i64::MAX)],
                    |row| {
                        Ok((
                            (
                                row.get::<_, i64>(0)?,
                                row.get::<_, i64>(1)?,
                                row.get::<_, String>(2)?,
                                row.get::<_, Option<String>>(3)?,
                                row.get::<_, Option<String>>(4)?,
                                row.get::<_, Option<i64>>(5)?,
                            ),
                            (
                                row.get::<_, String>(6)?,
                                row.get::<_, String>(7)?,
                                row.get::<_, Option<String>>(8)?,
                                row.get::<_, String>(9)?,
                                row.get::<_, i64>(10)?,
                                row.get::<_, i64>(11)?,
                                row.get::<_, Option<String>>(12)?,
                            ),
                        ))
                    },
                )?
                .collect::<Result<Vec<_>, _>>()?;
            raws.into_iter()
                .map(
                    |(
                        (seq, version, kind, board_id, channel_name, number),
                        (actor, entity_id, causal_id, payload, created_at_ms, depth, hooks),
                    )| {
                        Ok(HookEvent {
                            event: BoardEvent {
                                seq: EventSeq::new(to_u64(seq, "event seq")?),
                                event_version: u32::try_from(version).map_err(|_| {
                                    CoreError::internal("event version out of range")
                                })?,
                                kind,
                                board_id: board_id.map(BoardId::new).transpose()?,
                                channel_name,
                                thread_number: number.map(thread_number).transpose()?,
                                actor,
                                entity_id,
                                causal_id,
                                payload: serde_json::from_str(&payload)?,
                                created_at_ms,
                            },
                            ancestry: ancestry_from_raw(depth, hooks)?,
                        })
                    },
                )
                .collect()
        })
    }
}
