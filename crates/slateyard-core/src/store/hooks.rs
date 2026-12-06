//! Operator-approved hooks, their runs, causal ancestry, and the hook dispatch cursor.

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::json;
use slateyard_model::{
    BoardEvent, BoardId, EventSeq, Hook, HookId, HookRun, HookRunId, ScriptKind,
};

use super::BoardStore;
use super::boards::validate_name;
use super::rows::{
    NewEvent, TxEnv, board_by_name, find_channel, insert_event, thread_number, to_i64, to_u64,
};
use super::scripts::script_detail;
use crate::error::{CoreError, CoreResult};
use crate::types::{AddHook, CausalAncestry, HookEvent, HookList, WriteContext};

/// Most recent hook runs returned by [`BoardStore::list_hooks`].
pub const MAX_HOOK_RUN_PAGE: usize = 50;

/// Largest page of events returned by [`BoardStore::hook_events_since`].
const MAX_HOOK_EVENT_PAGE: usize = 256;

/// `meta` key holding the last event sequence the hook dispatcher finished.
const HOOK_CURSOR_KEY: &str = "hook_cursor";

/// Hook run outcomes accepted by [`BoardStore::record_hook_run`].
pub const HOOK_RUN_STATUSES: &[&str] = &["succeeded", "failed", "skipped"];

const HOOK_COLUMNS: &str = "id, board_id, name, script_name, script_revision, script_digest, \
     event_kind, channel_filter, enabled, approved_by, created_at_ms";

struct HookRaw {
    id: String,
    board_id: String,
    name: String,
    script_name: String,
    script_revision: i64,
    script_digest: String,
    event_kind: String,
    channel_filter: Option<String>,
    enabled: i64,
    approved_by: String,
    created_at_ms: i64,
}

fn hook_from_row(row: &Row<'_>) -> rusqlite::Result<HookRaw> {
    Ok(HookRaw {
        id: row.get(0)?,
        board_id: row.get(1)?,
        name: row.get(2)?,
        script_name: row.get(3)?,
        script_revision: row.get(4)?,
        script_digest: row.get(5)?,
        event_kind: row.get(6)?,
        channel_filter: row.get(7)?,
        enabled: row.get(8)?,
        approved_by: row.get(9)?,
        created_at_ms: row.get(10)?,
    })
}

fn hook_from_raw(raw: HookRaw) -> CoreResult<Hook> {
    Ok(Hook {
        id: HookId::new(raw.id)?,
        board_id: BoardId::new(raw.board_id)?,
        name: raw.name,
        script_name: raw.script_name,
        script_revision: u32::try_from(raw.script_revision)
            .map_err(|_| CoreError::internal("hook script revision out of range"))?,
        script_digest: raw.script_digest,
        event_kind: raw.event_kind,
        channel_filter: raw.channel_filter,
        enabled: raw.enabled != 0,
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
        "SELECT {HOOK_COLUMNS} FROM hooks WHERE {where_clause}"
    ))?;
    let raws = stmt
        .query_map(params, hook_from_row)?
        .collect::<Result<Vec<_>, _>>()?;
    raws.into_iter().map(hook_from_raw).collect()
}

/// The hook with this ID, unless it was removed.
pub fn live_hook(conn: &Connection, id: &HookId) -> CoreResult<Option<Hook>> {
    Ok(
        query_hooks(conn, "id = ?1 AND removed_at_ms IS NULL", [id.as_str()])?
            .into_iter()
            .next(),
    )
}

const RUN_COLUMNS: &str =
    "r.id, r.hook_id, r.event_seq, r.status, r.error, r.mutations_applied, r.created_at_ms";

type RunRaw = (String, String, i64, String, Option<String>, i64, i64);

fn run_from_row(row: &Row<'_>) -> rusqlite::Result<RunRaw> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
    ))
}

fn run_from_raw(raw: RunRaw) -> CoreResult<HookRun> {
    let (id, hook_id, seq, status, error, mutations, created_at_ms) = raw;
    Ok(HookRun {
        id: HookRunId::new(id)?,
        hook_id: HookId::new(hook_id)?,
        event_seq: EventSeq::new(to_u64(seq, "event seq")?),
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

/// Kind, channel, thread, causal depth, and causal hooks of a triggering event.
type TriggerRaw = (String, Option<String>, Option<i64>, i64, Option<String>);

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

/// Insert a hook run and, unless it was skipped, a `hook.ran` event scoped like the
/// triggering event. The event is stamped with the run as its cause and the triggering
/// ancestry extended by this hook, so a hook listening to `hook.ran` never re-triggers itself.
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
            "SELECT kind, channel_name, thread_number, causal_depth, causal_hooks
             FROM events WHERE seq = ?1",
            [seq],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()?;
    let (kind, channel, number, depth, hooks) =
        trigger.ok_or_else(|| CoreError::not_found("event", event_seq.to_string()))?;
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
        insert_event(
            conn,
            &env.now,
            &NewEvent {
                kind: "hook.ran",
                board_id: Some(&hook.board_id),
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
        let ancestry = extend_ancestry(&ancestry_from_raw(depth, hooks)?, &hook.id)?;
        stamp_events(conn, before, run_id.as_str(), &ancestry)?;
    }
    Ok(HookRun {
        id: run_id.clone(),
        hook_id: hook.id.clone(),
        event_seq,
        status: status.to_owned(),
        error: error.map(str::to_owned),
        mutations_applied,
        created_at_ms: env.now.utc_ms,
    })
}

impl BoardStore {
    /// Approve a hook: pin the exact runnable revision (latest when unspecified) and its
    /// digest, and record the approving actor. Emits `hook.added`.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board, channel, script, or revision,
    /// [`CoreError::InvalidInput`] for bad names or a library script, and
    /// [`CoreError::AlreadyExists`] when a live hook already uses the name.
    pub fn add_hook(&mut self, ctx: &WriteContext, input: &AddHook) -> CoreResult<Hook> {
        validate_name("hook", &input.name)?;
        validate_name("event kind", &input.event_kind)?;
        validate_name("script", &input.script_name)?;
        if let Some(channel) = &input.channel_filter {
            validate_name("channel", channel)?;
        }
        self.write(ctx, "add_hook", input, |tx, env| {
            let board = board_by_name(tx, &input.board)?;
            if let Some(channel) = &input.channel_filter
                && find_channel(tx, &board.id, channel)?.is_none()
            {
                return Err(CoreError::not_found("channel", channel.as_str()));
            }
            let script = script_detail(tx, &board.id, &input.script_name, input.script_revision)?;
            if script.package.kind != ScriptKind::Runnable {
                return Err(CoreError::invalid(format!(
                    "`{}` is a library; hooks run runnable scripts",
                    input.script_name
                )));
            }
            let taken: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM hooks WHERE board_id = ?1 AND name = ?2 AND removed_at_ms IS NULL",
                    params![board.id.as_str(), input.name],
                    |row| row.get(0),
                )
                .optional()?;
            if taken.is_some() {
                return Err(CoreError::AlreadyExists {
                    entity: "hook",
                    key: input.name.clone(),
                });
            }
            let hook = Hook {
                id: HookId::new(env.ids.next_ulid())?,
                board_id: board.id.clone(),
                name: input.name.clone(),
                script_name: script.package.name.clone(),
                script_revision: script.revision.revision,
                script_digest: script.revision.digest,
                event_kind: input.event_kind.clone(),
                channel_filter: input.channel_filter.clone(),
                enabled: true,
                approved_by: env.actor.to_owned(),
                created_at_ms: env.now.utc_ms,
            };
            tx.execute(
                "INSERT INTO hooks (id, board_id, name, script_name, script_revision,
                                    script_digest, event_kind, channel_filter, enabled,
                                    approved_by, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1, ?9, ?10)",
                params![
                    hook.id.as_str(),
                    board.id.as_str(),
                    hook.name,
                    hook.script_name,
                    i64::from(hook.script_revision),
                    hook.script_digest,
                    hook.event_kind,
                    hook.channel_filter,
                    hook.approved_by,
                    hook.created_at_ms,
                ],
            )?;
            let added = insert_event(
                tx,
                &env.now,
                &NewEvent {
                    kind: "hook.added",
                    board_id: Some(&board.id),
                    channel_name: hook.channel_filter.as_deref(),
                    thread_number: None,
                    actor: env.actor,
                    entity_id: hook.id.as_str(),
                    causal_id: None,
                    payload: json!({
                        "hook_id": hook.id,
                        "name": hook.name,
                        "script": hook.script_name,
                        "revision": hook.script_revision,
                        "digest": hook.script_digest,
                        "event_kind": hook.event_kind,
                        "channel": hook.channel_filter,
                        "approved_by": hook.approved_by,
                    }),
                },
            )?;
            // Only events after the approval trigger the hook, so a dispatcher backlog never
            // runs a newly approved hook on history.
            tx.execute(
                "UPDATE hooks SET activated_at_seq = ?2 WHERE id = ?1",
                params![hook.id.as_str(), to_i64(added.get(), "event seq")?],
            )?;
            Ok(hook)
        })
    }

    /// Live hooks on a board and its most recent hook runs.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board.
    pub fn list_hooks(&self, board: &str) -> CoreResult<HookList> {
        self.read(|conn, _| {
            let board = board_by_name(conn, board)?;
            let hooks = query_hooks(
                conn,
                "board_id = ?1 AND removed_at_ms IS NULL ORDER BY name",
                [board.id.as_str()],
            )?;
            let mut stmt = conn.prepare(&format!(
                "SELECT {RUN_COLUMNS} FROM hook_runs r JOIN hooks h ON h.id = r.hook_id
                 WHERE h.board_id = ?1 ORDER BY r.rowid DESC LIMIT ?2"
            ))?;
            let raws = stmt
                .query_map(
                    params![
                        board.id.as_str(),
                        i64::try_from(MAX_HOOK_RUN_PAGE).unwrap_or(i64::MAX)
                    ],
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

    /// Remove a hook so it never runs again. Its run history is kept. Emits `hook.removed`.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board or hook.
    pub fn remove_hook(&mut self, ctx: &WriteContext, board: &str, name: &str) -> CoreResult<Hook> {
        let input = json!({ "board": board, "name": name });
        self.write(ctx, "remove_hook", &input, |tx, env| {
            let board = board_by_name(tx, board)?;
            let hook = query_hooks(
                tx,
                "board_id = ?1 AND name = ?2 AND removed_at_ms IS NULL",
                params![board.id.as_str(), name],
            )?
            .into_iter()
            .next()
            .ok_or_else(|| CoreError::not_found("hook", name))?;
            tx.execute(
                "UPDATE hooks SET enabled = 0, removed_at_ms = ?2 WHERE id = ?1",
                params![hook.id.as_str(), env.now.utc_ms],
            )?;
            insert_event(
                tx,
                &env.now,
                &NewEvent {
                    kind: "hook.removed",
                    board_id: Some(&board.id),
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

    /// Enabled, live hooks on a board that the event `event_seq` of `event_kind` in
    /// `channel_name` triggers, ordered by name.
    ///
    /// A hook only matches events written after it was approved (its `hook.added` event),
    /// so a dispatcher catching up on a backlog never runs it on older events.
    ///
    /// # Errors
    /// Returns a storage error.
    pub fn list_matching_hooks(
        &self,
        board_id: &BoardId,
        event_kind: &str,
        channel_name: Option<&str>,
        event_seq: EventSeq,
    ) -> CoreResult<Vec<Hook>> {
        let seq = to_i64(event_seq.get(), "event seq")?;
        self.read(|conn, _| {
            query_hooks(
                conn,
                "board_id = ?1 AND event_kind = ?2 AND enabled = 1 AND removed_at_ms IS NULL
                 AND (channel_filter IS NULL OR channel_filter = ?3)
                 AND activated_at_seq < ?4
                 ORDER BY name",
                params![board_id.as_str(), event_kind, channel_name, seq],
            )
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
    /// Failed runs emit `hook.ran` and appear as `hook_failed` attention items.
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
            let hook = query_hooks(tx, "id = ?1", [hook_id.as_str()])?
                .into_iter()
                .next()
                .ok_or_else(|| CoreError::not_found("hook", hook_id.as_str()))?;
            let run_id = HookRunId::new(env.ids.next_ulid())?;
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
    /// past them; no hook ever matches them, since hooks belong to a board.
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
