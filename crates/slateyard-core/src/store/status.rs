//! Status snapshots and event log queries.

use rusqlite::{Connection, params};
use serde_json::Value;
use slateyard_model::{BoardEvent, BoardId, EventSeq};

use super::BoardStore;
use super::rows::{
    THREAD_COLUMN_COUNT, THREAD_COLUMNS, THREAD_FROM, board_by_name, build_thread, current_cursor,
    thread_from_raw, thread_from_row, thread_number, to_i64, to_u64,
};
use crate::error::{CoreError, CoreResult};
use crate::types::{ActiveLease, AttentionItem, AttentionKind, EventQuery, StatusSnapshot};

/// Largest event page returned by [`BoardStore::list_events_since`].
pub const MAX_EVENT_PAGE: usize = 1_000;

const MAX_SUMMARY_CHARS: usize = 200;

fn truncate(text: &str) -> String {
    let mut out: String = text.chars().take(MAX_SUMMARY_CHARS).collect();
    if text.chars().nth(MAX_SUMMARY_CHARS).is_some() {
        out.push('…');
    }
    out
}

impl BoardStore {
    /// Live leases, attention items, and the event cursor from one read snapshot.
    ///
    /// Attention items are `question` cards with no later card from a different actor in
    /// the same thread, `unresolved` effect intents, failed runs of live hooks that have
    /// not succeeded since, and `policy_denied` cards on open threads with no later card from
    /// a different actor (someone other than the refused agent has to look at them).
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board filter.
    pub fn status_snapshot(&self, board: Option<&str>) -> CoreResult<StatusSnapshot> {
        self.read(|conn, now| {
            let board_id: Option<BoardId> = board
                .map(|name| board_by_name(conn, name).map(|b| b.id))
                .transpose()?;
            let board_param = board_id.as_ref().map(BoardId::as_str);

            let mut stmt = conn.prepare(&format!(
                "SELECT {THREAD_COLUMNS}, b.name FROM {THREAD_FROM}
                 JOIN boards b ON b.id = t.board_id
                 WHERE t.current_attempt_id IS NOT NULL AND (?1 IS NULL OR t.board_id = ?1)
                 ORDER BY b.name, t.number"
            ))?;
            let leased = stmt
                .query_map([board_param], |row| {
                    Ok((thread_from_row(row)?, row.get(THREAD_COLUMN_COUNT)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            let mut active = Vec::new();
            for (raw, board_name) in leased {
                let thread = build_thread(conn, &thread_from_raw(raw)?, now)?;
                if thread.active_lease.is_some() {
                    active.push(ActiveLease {
                        board: board_name,
                        thread,
                    });
                }
            }

            let mut attention = Vec::new();
            let mut questions = conn.prepare(
                "SELECT b.name, t.number, q.actor, q.data_json, q.created_at_ms
                 FROM cards q
                 JOIN threads t ON t.id = q.thread_id
                 JOIN boards b ON b.id = q.board_id
                 WHERE q.card_type = 'question' AND (?1 IS NULL OR q.board_id = ?1)
                   AND NOT EXISTS (
                       SELECT 1 FROM cards r
                       WHERE r.thread_id = q.thread_id AND r.rowid > q.rowid AND r.actor != q.actor)
                 ORDER BY q.rowid",
            )?;
            let open_questions = questions
                .query_map([board_param], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            for (board_name, number, actor, data, created_at_ms) in open_questions {
                let data: Value = serde_json::from_str(&data)?;
                let text = data.get("text").and_then(Value::as_str).unwrap_or_default();
                attention.push(AttentionItem {
                    board: board_name,
                    thread: Some(thread_number(number)?),
                    kind: AttentionKind::Question,
                    summary: truncate(&format!("question from {actor}: {text}")),
                    created_at_ms,
                });
            }

            let mut unresolved = conn.prepare(
                "SELECT b.name, t.number, e.kind, e.id, e.attempt_id, e.updated_at_ms
                 FROM effect_intents e
                 JOIN threads t ON t.id = e.thread_id
                 JOIN boards b ON b.id = e.board_id
                 WHERE e.status = 'unresolved' AND (?1 IS NULL OR e.board_id = ?1)
                 ORDER BY e.rowid",
            )?;
            let unresolved_effects = unresolved
                .query_map([board_param], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, i64>(5)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            for (board_name, number, kind, id, attempt_id, updated_at_ms) in unresolved_effects {
                attention.push(AttentionItem {
                    board: board_name,
                    thread: Some(thread_number(number)?),
                    kind: AttentionKind::UnresolvedEffect,
                    summary: format!(
                        "{kind} intent {id} for attempt {attempt_id} needs manual reconciliation"
                    ),
                    created_at_ms: updated_at_ms,
                });
            }

            attention.extend(failed_hook_runs(conn, board_param)?);
            attention.extend(policy_denials(conn, board_param)?);

            Ok(StatusSnapshot {
                cursor: current_cursor(conn)?,
                active,
                attention,
            })
        })
    }

    /// Events strictly after `query.since`, filtered by board, channel, and kinds.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board filter.
    pub fn list_events_since(&self, query: &EventQuery) -> CoreResult<Vec<BoardEvent>> {
        let limit = query.limit.clamp(1, MAX_EVENT_PAGE);
        let since = query
            .since
            .map_or(Ok(0), |seq| to_i64(seq.get(), "event cursor"))?;
        let kinds = (!query.kinds.is_empty())
            .then(|| serde_json::to_string(&query.kinds))
            .transpose()?;
        self.read(|conn, _| {
            let board_id: Option<BoardId> = query
                .board
                .as_deref()
                .map(|name| board_by_name(conn, name).map(|b| b.id))
                .transpose()?;
            let mut stmt = conn.prepare(
                "SELECT seq, event_version, kind, board_id, channel_name, thread_number, actor,
                        entity_id, causal_id, payload_json, created_at_ms
                 FROM events
                 WHERE seq > ?1
                   AND (?2 IS NULL OR board_id = ?2)
                   AND (?3 IS NULL OR channel_name = ?3)
                   AND (?4 IS NULL OR kind IN (SELECT value FROM json_each(?4)))
                 ORDER BY seq LIMIT ?5",
            )?;
            let raws = stmt
                .query_map(
                    params![
                        since,
                        board_id.as_ref().map(BoardId::as_str),
                        query.channel,
                        kinds,
                        i64::try_from(limit).unwrap_or(i64::MAX),
                    ],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, Option<String>>(4)?,
                            row.get::<_, Option<i64>>(5)?,
                            row.get::<_, String>(6)?,
                            row.get::<_, String>(7)?,
                            row.get::<_, Option<String>>(8)?,
                            row.get::<_, String>(9)?,
                            row.get::<_, i64>(10)?,
                        ))
                    },
                )?
                .collect::<Result<Vec<_>, _>>()?;
            raws.into_iter()
                .map(
                    |(
                        seq,
                        version,
                        kind,
                        board_id,
                        channel_name,
                        number,
                        actor,
                        entity_id,
                        causal_id,
                        payload,
                        created_at_ms,
                    )| {
                        Ok(BoardEvent {
                            seq: EventSeq::new(to_u64(seq, "event seq")?),
                            event_version: u32::try_from(version)
                                .map_err(|_| CoreError::internal("event version out of range"))?,
                            kind,
                            board_id: BoardId::new(board_id)?,
                            channel_name,
                            thread_number: number.map(thread_number).transpose()?,
                            actor,
                            entity_id,
                            causal_id,
                            payload: serde_json::from_str(&payload)?,
                            created_at_ms,
                        })
                    },
                )
                .collect()
        })
    }
}

/// Failed runs of live hooks with no later successful run of the same hook.
fn failed_hook_runs(conn: &Connection, board: Option<&str>) -> CoreResult<Vec<AttentionItem>> {
    let mut stmt = conn.prepare(
        "SELECT b.name, e.thread_number, h.name, r.event_seq, e.kind, r.error, r.created_at_ms
         FROM hook_runs r
         JOIN hooks h ON h.id = r.hook_id
         JOIN boards b ON b.id = h.board_id
         JOIN events e ON e.seq = r.event_seq
         WHERE r.status = 'failed' AND h.removed_at_ms IS NULL
           AND (?1 IS NULL OR h.board_id = ?1)
           AND NOT EXISTS (
               SELECT 1 FROM hook_runs s
               WHERE s.hook_id = r.hook_id AND s.status = 'succeeded' AND s.rowid > r.rowid)
         ORDER BY r.rowid",
    )?;
    let rows = stmt
        .query_map([board], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(
            |(board_name, number, hook, seq, kind, error, created_at_ms)| {
                Ok(AttentionItem {
                    board: board_name,
                    thread: number.map(thread_number).transpose()?,
                    kind: AttentionKind::HookFailed,
                    summary: truncate(&format!(
                        "hook {hook} failed on {kind} (event {seq}): {}",
                        error.as_deref().unwrap_or("unknown error")
                    )),
                    created_at_ms,
                })
            },
        )
        .collect()
}

/// `policy_denied` cards on open threads that nobody but the refused actor has answered.
fn policy_denials(conn: &Connection, board: Option<&str>) -> CoreResult<Vec<AttentionItem>> {
    let mut stmt = conn.prepare(
        "SELECT b.name, t.number, d.actor, d.data_json, d.created_at_ms
         FROM cards d
         JOIN threads t ON t.id = d.thread_id
         JOIN boards b ON b.id = d.board_id
         WHERE d.card_type = 'policy_denied' AND t.state = 'open'
           AND (?1 IS NULL OR d.board_id = ?1)
           AND NOT EXISTS (
               SELECT 1 FROM cards r
               WHERE r.thread_id = d.thread_id AND r.rowid > d.rowid AND r.actor != d.actor)
         ORDER BY d.rowid",
    )?;
    let rows = stmt
        .query_map([board], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(|(board_name, number, actor, data, created_at_ms)| {
            let data: Value = serde_json::from_str(&data)?;
            let text = |name: &str| data.get(name).and_then(Value::as_str).unwrap_or_default();
            Ok(AttentionItem {
                board: board_name,
                thread: Some(thread_number(number)?),
                kind: AttentionKind::PolicyDenied,
                summary: truncate(&format!(
                    "Latchrun refused alias {} for {actor} (operation {}): {}",
                    text("alias"),
                    text("operation_id"),
                    text("reason")
                )),
                created_at_ms,
            })
        })
        .collect()
}
