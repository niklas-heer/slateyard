//! Status snapshots and event log queries.

use rusqlite::{Connection, params};
use serde_json::Value;
use slateyard_model::{BoardEvent, BoardId, ClockReading, ThreadState};

use super::BoardStore;
use super::rows::{
    EVENT_COLUMN_COUNT, EVENT_COLUMNS, THREAD_COLUMN_COUNT, THREAD_COLUMNS, THREAD_FROM,
    board_by_name, build_thread, current_cursor, event_from_raw, event_from_row, thread_from_raw,
    thread_from_row, thread_number, to_i64, to_u64,
};

use crate::error::CoreResult;
use crate::types::{
    ActiveLease, AttentionItem, AttentionKind, EventQuery, FleetEvent, FleetEventList, FleetThread,
    FleetThreadList, SYSTEM_ACTOR, StatusSnapshot,
};

/// SQL condition that is true when the card aliased `r` counts as a reply: a card from a
/// different actor that is not automation. Notes from hooks (`hook:*`), schedules
/// (`schedule:*`), and the daemon itself never answer a question or a policy denial.
const HUMAN_REPLY: &str = "r.actor NOT LIKE 'hook:%' AND r.actor NOT LIKE 'schedule:%' \
     AND r.actor != ?2";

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
    /// Attention items are `question` cards with no later reply in the same thread,
    /// `unresolved` effect intents, failed runs of live hooks that have not succeeded since,
    /// `policy_denied` cards on open threads with no later reply (someone other than the
    /// refused agent has to look at them), live schedules whose last finished run failed,
    /// and hooks or schedules waiting for an operator's approval. A reply is a card from a
    /// different actor that is not a hook, a schedule, or the daemon itself. Items that
    /// belong to no project (workspace hooks and schedules) have `board: None` and only
    /// appear without a board filter.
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

            let mut attention = open_questions(conn, board_param)?;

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
                attention.push(AttentionItem::new(
                    Some(board_name),
                    Some(thread_number(number)?),
                    AttentionKind::UnresolvedEffect,
                    format!(
                        "{kind} intent {id} for attempt {attempt_id} needs manual reconciliation"
                    ),
                    updated_at_ms,
                ));
            }

            attention.extend(failed_hook_runs(conn, board_param)?);
            attention.extend(policy_denials(conn, board_param)?);
            attention.extend(failed_schedules(conn, board_param)?);
            attention.extend(pending_approvals(conn, board_param)?);

            Ok(StatusSnapshot {
                cursor: current_cursor(conn)?,
                active,
                attention,
            })
        })
    }

    /// Events strictly after `query.since`, filtered by board, channel, and kinds.
    ///
    /// Without a board filter, fleet-wide events (which belong to no board, such as the
    /// `schedule.tick` of a schedule added with `--all`) are included.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board filter.
    pub fn list_events_since(&self, query: &EventQuery) -> CoreResult<Vec<BoardEvent>> {
        let limit = query.limit.clamp(1, MAX_EVENT_PAGE);
        let since = query
            .since
            .map_or(Ok(0), |seq| to_i64(seq.get(), "event cursor"))?;
        let kinds = event_kinds(query)?;
        let excluded = excluded_kinds(query)?;
        self.read(|conn, _| {
            let board_id = event_board(conn, query)?;
            let mut stmt = conn.prepare(&format!(
                "SELECT {EVENT_COLUMNS} FROM events e
                 WHERE e.seq > ?1
                   AND (?2 IS NULL OR e.board_id = ?2)
                   AND (?3 IS NULL OR e.channel_name = ?3)
                   AND (?4 IS NULL OR e.kind IN (SELECT value FROM json_each(?4)))
                   AND (?6 IS NULL OR e.kind NOT IN (SELECT value FROM json_each(?6)))
                 ORDER BY e.seq LIMIT ?5"
            ))?;
            let raws = stmt
                .query_map(
                    params![
                        since,
                        board_id.as_ref().map(BoardId::as_str),
                        query.channel,
                        kinds,
                        i64::try_from(limit).unwrap_or(i64::MAX),
                        excluded,
                    ],
                    event_from_row,
                )?
                .collect::<Result<Vec<_>, _>>()?;
            raws.into_iter().map(event_from_raw).collect()
        })
    }

    /// Recent events across the fleet with their board names, for live activity views.
    ///
    /// Without `query.since`, returns the newest `query.limit` matching events, newest
    /// first. With `query.since`, returns matching events strictly after it, oldest first,
    /// so a caller can poll for new activity. The limit is clamped to `1..=1000`.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board filter.
    pub fn list_fleet_events(&self, query: &EventQuery) -> CoreResult<FleetEventList> {
        let limit = i64::try_from(query.limit.clamp(1, MAX_EVENT_PAGE)).unwrap_or(i64::MAX);
        let since = query
            .since
            .map(|seq| to_i64(seq.get(), "event cursor"))
            .transpose()?;
        let kinds = event_kinds(query)?;
        let excluded = excluded_kinds(query)?;
        self.read(|conn, _| {
            let board_id = event_board(conn, query)?;
            // A plain range on the primary key lets `SQLite` seek straight to the cursor.
            let (order, after) = if since.is_some() {
                ("ASC", "e.seq > ?1")
            } else {
                ("DESC", "?1 IS NULL")
            };
            let mut stmt = conn.prepare(&format!(
                "SELECT {EVENT_COLUMNS}, b.name FROM events e
                 LEFT JOIN boards b ON b.id = e.board_id
                 WHERE {after}
                   AND (?2 IS NULL OR e.board_id = ?2)
                   AND (?3 IS NULL OR e.channel_name = ?3)
                   AND (?4 IS NULL OR e.kind IN (SELECT value FROM json_each(?4)))
                   AND (?6 IS NULL OR e.kind NOT IN (SELECT value FROM json_each(?6)))
                 ORDER BY e.seq {order} LIMIT ?5"
            ))?;
            let raws = stmt
                .query_map(
                    params![
                        since,
                        board_id.as_ref().map(BoardId::as_str),
                        query.channel,
                        kinds,
                        limit,
                        excluded,
                    ],
                    |row| {
                        Ok((
                            event_from_row(row)?,
                            row.get::<_, Option<String>>(EVENT_COLUMN_COUNT)?,
                        ))
                    },
                )?
                .collect::<Result<Vec<_>, _>>()?;
            let events = raws
                .into_iter()
                .map(|(raw, board)| {
                    Ok(FleetEvent {
                        board,
                        event: event_from_raw(raw)?,
                    })
                })
                .collect::<CoreResult<_>>()?;
            Ok(FleetEventList {
                events,
                cursor: current_cursor(conn)?,
            })
        })
    }

    /// Threads across every board, most recently updated first (ties by board name, then
    /// newest thread number), with their board names. `boards`, when not empty, keeps the
    /// threads of those boards only; the state and board filters apply before the limit.
    /// `limit` defaults to [`DEFAULT_FLEET_THREADS`] and is clamped to `1..=1000`. The list
    /// carries the total number of matching threads, so a caller can tell when it was cut.
    ///
    /// # Errors
    /// Returns a storage error.
    pub fn list_fleet_threads(
        &self,
        state: Option<ThreadState>,
        boards: &[String],
        limit: Option<u32>,
    ) -> CoreResult<FleetThreadList> {
        let limit = i64::from(
            limit
                .unwrap_or(DEFAULT_FLEET_THREADS)
                .clamp(1, MAX_FLEET_THREADS),
        );
        let boards = (!boards.is_empty())
            .then(|| serde_json::to_string(boards))
            .transpose()?;
        self.read(|conn, now| {
            let total: i64 = conn.query_row(
                "SELECT count(*) FROM threads t JOIN boards b ON b.id = t.board_id
                 WHERE (?1 IS NULL OR t.state = ?1)
                   AND (?2 IS NULL OR b.name IN (SELECT value FROM json_each(?2)))",
                params![state.map(ThreadState::as_str), boards],
                |row| row.get(0),
            )?;
            Ok(FleetThreadList {
                threads: fleet_threads(conn, now, state, boards.as_deref(), limit)?,
                total: to_u64(total, "thread count")?,
                cursor: current_cursor(conn)?,
            })
        })
    }
}

/// Threads across every board (or the boards named in the JSON array `boards`), most
/// recently updated first (ties by board name, then newest thread number), at most `limit`.
///
/// # Errors
/// Returns a storage error.
pub fn fleet_threads(
    conn: &Connection,
    now: &ClockReading,
    state: Option<ThreadState>,
    boards: Option<&str>,
    limit: i64,
) -> CoreResult<Vec<FleetThread>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {THREAD_COLUMNS}, b.name FROM {THREAD_FROM}
         JOIN boards b ON b.id = t.board_id
         WHERE (?1 IS NULL OR t.state = ?1)
           AND (?3 IS NULL OR b.name IN (SELECT value FROM json_each(?3)))
         ORDER BY t.updated_at_ms DESC, b.name ASC, t.number DESC
         LIMIT ?2"
    ))?;
    let rows = stmt
        .query_map(
            params![state.map(ThreadState::as_str), limit, boards],
            |row| {
                Ok((
                    thread_from_row(row)?,
                    row.get::<_, String>(THREAD_COLUMN_COUNT)?,
                ))
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(|(raw, board)| {
            Ok(FleetThread {
                board,
                thread: build_thread(conn, &thread_from_raw(raw)?, now)?,
            })
        })
        .collect()
}

/// Default page of [`BoardStore::list_fleet_events`] callers use when they name no limit.
pub const DEFAULT_FLEET_EVENTS: usize = 80;

/// Default page of [`BoardStore::list_fleet_threads`].
pub const DEFAULT_FLEET_THREADS: u32 = 200;

/// Largest page of [`BoardStore::list_fleet_threads`].
pub const MAX_FLEET_THREADS: u32 = 1_000;

/// The kinds filter of an event query as a JSON array, or `None` to match every kind.
fn event_kinds(query: &EventQuery) -> CoreResult<Option<String>> {
    Ok((!query.kinds.is_empty())
        .then(|| serde_json::to_string(&query.kinds))
        .transpose()?)
}

/// The kinds an event query leaves out as a JSON array, or `None` to leave out none.
fn excluded_kinds(query: &EventQuery) -> CoreResult<Option<String>> {
    Ok((!query.exclude_kinds.is_empty())
        .then(|| serde_json::to_string(&query.exclude_kinds))
        .transpose()?)
}

/// The board an event query is limited to, if any.
fn event_board(conn: &Connection, query: &EventQuery) -> CoreResult<Option<BoardId>> {
    query
        .board
        .as_deref()
        .map(|name| board_by_name(conn, name).map(|b| b.id))
        .transpose()
}

/// Failed runs of live hooks with no later successful run of the same hook.
fn failed_hook_runs(conn: &Connection, board: Option<&str>) -> CoreResult<Vec<AttentionItem>> {
    let mut stmt = conn.prepare(
        "SELECT b.name, e.thread_number, h.name, r.event_seq, e.kind, r.error, r.created_at_ms
         FROM hook_runs r
         JOIN hooks h ON h.id = r.hook_id
         JOIN events e ON e.seq = r.event_seq
         LEFT JOIN boards b ON b.id = ifnull(h.board_id, e.board_id)
         WHERE r.status = 'failed' AND h.removed_at_ms IS NULL
           AND (?1 IS NULL OR ifnull(h.board_id, e.board_id) = ?1)
           AND NOT EXISTS (
               SELECT 1 FROM hook_runs s
               WHERE s.hook_id = r.hook_id AND s.status = 'succeeded' AND s.rowid > r.rowid)
         ORDER BY r.rowid",
    )?;
    let rows = stmt
        .query_map([board], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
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
                let summary = truncate(&format!(
                    "hook {hook} failed on {kind} (event {seq}): {}",
                    error.as_deref().unwrap_or("unknown error")
                ));
                Ok(AttentionItem {
                    target_name: Some(hook),
                    target_kind: Some("hook".to_owned()),
                    ..AttentionItem::new(
                        board_name,
                        number.map(thread_number).transpose()?,
                        AttentionKind::HookFailed,
                        summary,
                        created_at_ms,
                    )
                })
            },
        )
        .collect()
}

/// Live schedules whose latest finished run failed, with the failures since the last success.
fn failed_schedules(conn: &Connection, board: Option<&str>) -> CoreResult<Vec<AttentionItem>> {
    let mut stmt = conn.prepare(
        "SELECT b.name, s.name, r.tick_slot_ms, r.event_seq, r.error, r.created_at_ms,
                (SELECT count(*) FROM schedule_runs f
                 WHERE f.schedule_id = r.schedule_id AND f.board_id IS r.board_id
                   AND f.status = 'failed'
                   AND f.rowid > ifnull((SELECT max(rowid) FROM schedule_runs g
                                         WHERE g.schedule_id = r.schedule_id
                                           AND g.board_id IS r.board_id
                                           AND g.status = 'succeeded'), 0))
         FROM schedule_runs r
         JOIN schedules s ON s.id = r.schedule_id
         LEFT JOIN boards b ON b.id = ifnull(r.board_id, s.board_id)
         WHERE r.status = 'failed' AND s.removed_at_ms IS NULL
           AND (?1 IS NULL OR ifnull(r.board_id, s.board_id) = ?1)
           AND NOT EXISTS (
               SELECT 1 FROM schedule_runs x
               WHERE x.schedule_id = r.schedule_id AND x.board_id IS r.board_id
                 AND x.status IN ('succeeded', 'failed') AND x.rowid > r.rowid)
         ORDER BY r.rowid",
    )?;
    let rows = stmt
        .query_map([board], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .map(
            |(board_name, schedule, slot, seq, error, created_at_ms, failures)| {
                let summary = truncate(&format!(
                    "schedule {schedule} failed on its tick at {slot} (event {seq}, {failures} \
                     failure{} since the last success): {}",
                    if failures == 1 { "" } else { "s" },
                    error.as_deref().unwrap_or("unknown error")
                ));
                AttentionItem {
                    target_name: Some(schedule),
                    target_kind: Some("schedule".to_owned()),
                    ..AttentionItem::new(
                        board_name,
                        None,
                        AttentionKind::ScheduleFailed,
                        summary,
                        created_at_ms,
                    )
                }
            },
        )
        .collect())
}

/// `policy_denied` cards on open threads that nobody but the refused actor has answered.
fn policy_denials(conn: &Connection, board: Option<&str>) -> CoreResult<Vec<AttentionItem>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT b.name, t.number, d.actor, d.data_json, d.created_at_ms
         FROM cards d
         JOIN threads t ON t.id = d.thread_id
         JOIN boards b ON b.id = d.board_id
         WHERE d.card_type = 'policy_denied' AND t.state = 'open'
           AND (?1 IS NULL OR d.board_id = ?1)
           AND NOT EXISTS (
               SELECT 1 FROM cards r
               WHERE r.thread_id = d.thread_id AND r.rowid > d.rowid AND r.actor != d.actor
                 AND {HUMAN_REPLY})
         ORDER BY d.rowid",
    ))?;
    let rows = stmt
        .query_map(params![board, SYSTEM_ACTOR], |row| {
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
            let summary = truncate(&format!(
                "Latchrun refused alias {} for {actor} (operation {}): {}",
                text("alias"),
                text("operation_id"),
                text("reason")
            ));
            Ok(AttentionItem {
                actor: Some(actor),
                ..AttentionItem::new(
                    Some(board_name),
                    Some(thread_number(number)?),
                    AttentionKind::PolicyDenied,
                    summary,
                    created_at_ms,
                )
            })
        })
        .collect()
}

/// Most choices one attention item carries (matches the `question` schema's `maxItems`).
const MAX_QUESTION_CHOICES: usize = 8;

/// The non-blank string `choices` of a `question` card body, or `None` when it offers none.
fn question_choices(data: &Value) -> Option<Vec<String>> {
    let choices: Vec<String> = data
        .get("choices")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|choice| !choice.is_empty())
        .take(MAX_QUESTION_CHOICES)
        .map(str::to_owned)
        .collect();
    (!choices.is_empty()).then_some(choices)
}

/// Questions that nobody but their author or automation has answered yet.
fn open_questions(conn: &Connection, board: Option<&str>) -> CoreResult<Vec<AttentionItem>> {
    let mut items = Vec::new();
    let mut questions = conn.prepare(&format!(
        "SELECT b.name, t.number, q.actor, q.data_json, q.created_at_ms
         FROM cards q
         JOIN threads t ON t.id = q.thread_id
         JOIN boards b ON b.id = q.board_id
         WHERE q.card_type = 'question' AND t.state = 'open'
           AND (?1 IS NULL OR q.board_id = ?1)
           AND NOT EXISTS (
               SELECT 1 FROM cards r
               WHERE r.thread_id = q.thread_id AND r.rowid > q.rowid AND r.actor != q.actor
                 AND {HUMAN_REPLY})
         ORDER BY q.rowid",
    ))?;
    let open_questions = questions
        .query_map(params![board, SYSTEM_ACTOR], |row| {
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
        let summary = truncate(&format!("question from {actor}: {text}"));
        items.push(AttentionItem {
            actor: Some(actor),
            choices: question_choices(&data),
            ..AttentionItem::new(
                Some(board_name),
                Some(thread_number(number)?),
                AttentionKind::Question,
                summary,
                created_at_ms,
            )
        });
    }
    Ok(items)
}

/// Live hooks and schedules that an agent proposed and an operator has not approved yet.
/// A project's view includes the workspace's own proposals, which apply to it too.
fn pending_approvals(conn: &Connection, board: Option<&str>) -> CoreResult<Vec<AttentionItem>> {
    let mut stmt = conn.prepare(
        "SELECT 'hook', b.name, h.name, h.script_name, h.approved_by, h.created_at_ms, h.rowid
         FROM hooks h LEFT JOIN boards b ON b.id = h.board_id
         WHERE h.approval_status = 'pending' AND h.removed_at_ms IS NULL
           AND (?1 IS NULL OR h.board_id = ?1 OR h.board_id IS NULL)
         UNION ALL
         SELECT 'schedule', b.name, s.name, s.script_name, s.approved_by, s.created_at_ms, s.rowid
         FROM schedules s LEFT JOIN boards b ON b.id = s.board_id
         WHERE s.approval_status = 'pending' AND s.removed_at_ms IS NULL
           AND (?1 IS NULL OR s.board_id = ?1 OR s.board_id IS NULL)
         ORDER BY 6, 7",
    )?;
    let rows = stmt
        .query_map([board], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .map(
            |(what, board_name, name, script, proposer, created_at_ms)| {
                let summary = truncate(&format!(
                    "{what} {name} ({}) proposed by {proposer} waits for an operator's approval",
                    script.as_deref().unwrap_or("no script")
                ));
                AttentionItem {
                    actor: Some(proposer),
                    target_name: Some(name),
                    target_kind: Some(what),
                    ..AttentionItem::new(
                        board_name,
                        None,
                        AttentionKind::ApprovalPending,
                        summary,
                        created_at_ms,
                    )
                }
            },
        )
        .collect())
}
