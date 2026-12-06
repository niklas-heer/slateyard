//! Row loading, enum parsing, and shared write helpers used by every store module.

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::Value;
use slateyard_model::{
    AttemptDisposition, AttemptId, Board, BoardEvent, BoardId, Card, CardId, CardSchema, Channel,
    ChannelId, ClockReading, EffectId, EffectIntent, EffectKind, EffectStatus, Epoch, EventSeq,
    IdSource, InstanceId, LeaseAttempt, LeaseSummary, RunnerKind, SchemaId, SessionHandle, Thread,
    ThreadId, ThreadNumber, ThreadState, WorktreeBinding,
};

use crate::error::{CoreError, CoreResult};

/// Version of the event envelope written by this build.
pub const EVENT_VERSION: u32 = 1;

const NANOS_PER_MILLI: u64 = 1_000_000;

/// Per-transaction environment: the clock reading sampled after taking the write lock,
/// the ID source, and the acting participant.
pub struct TxEnv<'a> {
    pub now: ClockReading,
    pub ids: &'a dyn IdSource,
    pub actor: &'a str,
}

// ---------------------------------------------------------------------------
// Integer conversions
// ---------------------------------------------------------------------------

pub fn to_i64(value: u64, what: &str) -> CoreResult<i64> {
    i64::try_from(value).map_err(|_| CoreError::internal(format!("{what} exceeds i64 range")))
}

pub fn to_u64(value: i64, what: &str) -> CoreResult<u64> {
    u64::try_from(value).map_err(|_| CoreError::internal(format!("{what} is negative in storage")))
}

pub fn thread_number(value: i64) -> CoreResult<ThreadNumber> {
    Ok(ThreadNumber::new(to_u64(value, "thread number")?)?)
}

pub fn ns_to_ms(ns: u64) -> u64 {
    ns.checked_div(NANOS_PER_MILLI).unwrap_or(0)
}

pub fn secs_to_ms(secs: u64) -> CoreResult<u64> {
    secs.checked_mul(1_000)
        .ok_or_else(|| CoreError::invalid("ttl overflow"))
}

pub fn ms_to_ns(ms: u64) -> CoreResult<u64> {
    ms.checked_mul(NANOS_PER_MILLI)
        .ok_or_else(|| CoreError::invalid("ttl overflow"))
}

// ---------------------------------------------------------------------------
// Enum parsing
// ---------------------------------------------------------------------------

pub fn parse_thread_state(raw: &str) -> CoreResult<ThreadState> {
    match raw {
        "open" => Ok(ThreadState::Open),
        "done" => Ok(ThreadState::Done),
        "cancelled" => Ok(ThreadState::Cancelled),
        other => Err(CoreError::internal(format!(
            "unknown thread state `{other}`"
        ))),
    }
}

pub fn parse_disposition(raw: &str) -> CoreResult<AttemptDisposition> {
    match raw {
        "active" => Ok(AttemptDisposition::Active),
        "released" => Ok(AttemptDisposition::Released),
        "completed" => Ok(AttemptDisposition::Completed),
        "expired" => Ok(AttemptDisposition::Expired),
        "invalidated" => Ok(AttemptDisposition::Invalidated),
        other => Err(CoreError::internal(format!(
            "unknown disposition `{other}`"
        ))),
    }
}

pub fn parse_runner(raw: &str) -> CoreResult<RunnerKind> {
    match raw {
        "none" => Ok(RunnerKind::None),
        "tmux" => Ok(RunnerKind::Tmux),
        "t3" => Ok(RunnerKind::T3),
        other => Err(CoreError::internal(format!("unknown runner `{other}`"))),
    }
}

pub fn parse_effect_kind(raw: &str) -> CoreResult<EffectKind> {
    match raw {
        "worktree_provision" => Ok(EffectKind::WorktreeProvision),
        "runner_start" => Ok(EffectKind::RunnerStart),
        "runner_stop" => Ok(EffectKind::RunnerStop),
        "worktree_cleanup" => Ok(EffectKind::WorktreeCleanup),
        "latchrun_exec" => Ok(EffectKind::LatchrunExec),
        other => Err(CoreError::internal(format!(
            "unknown effect kind `{other}`"
        ))),
    }
}

pub fn parse_effect_status(raw: &str) -> CoreResult<EffectStatus> {
    match raw {
        "pending" => Ok(EffectStatus::Pending),
        "admitted" => Ok(EffectStatus::Admitted),
        "succeeded" => Ok(EffectStatus::Succeeded),
        "failed" => Ok(EffectStatus::Failed),
        "unresolved" => Ok(EffectStatus::Unresolved),
        other => Err(CoreError::internal(format!(
            "unknown effect status `{other}`"
        ))),
    }
}

fn parse_json_opt<T: serde::de::DeserializeOwned>(raw: Option<String>) -> CoreResult<Option<T>> {
    raw.map(|text| serde_json::from_str(&text))
        .transpose()
        .map_err(CoreError::from)
}

// ---------------------------------------------------------------------------
// Boards, channels, schemas
// ---------------------------------------------------------------------------

const BOARD_COLUMNS: &str = "id, name, repo_root, git_common_dir, created_at_ms";

type BoardRaw = (String, String, Option<String>, Option<String>, i64);

fn board_from_row(row: &Row<'_>) -> rusqlite::Result<BoardRaw> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
    ))
}

fn board_from_raw(raw: BoardRaw) -> CoreResult<Board> {
    let (id, name, repo_root, git_common_dir, created_at_ms) = raw;
    Ok(Board {
        id: BoardId::new(id)?,
        name,
        repo_root,
        git_common_dir,
        created_at_ms,
    })
}

pub fn find_board(conn: &Connection, name: &str) -> CoreResult<Option<Board>> {
    conn.query_row(
        &format!("SELECT {BOARD_COLUMNS} FROM boards WHERE name = ?1"),
        [name],
        board_from_row,
    )
    .optional()?
    .map(board_from_raw)
    .transpose()
}

pub fn board_by_name(conn: &Connection, name: &str) -> CoreResult<Board> {
    find_board(conn, name)?.ok_or_else(|| CoreError::not_found("board", name))
}

pub fn board_name_by_id(conn: &Connection, id: &BoardId) -> CoreResult<String> {
    conn.query_row(
        "SELECT name FROM boards WHERE id = ?1",
        [id.as_str()],
        |row| row.get(0),
    )
    .optional()?
    .ok_or_else(|| CoreError::not_found("board", id.as_str()))
}

pub fn list_boards(conn: &Connection) -> CoreResult<Vec<Board>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {BOARD_COLUMNS} FROM boards ORDER BY created_at_ms, rowid"
    ))?;
    let raws = stmt
        .query_map([], board_from_row)?
        .collect::<Result<Vec<_>, _>>()?;
    raws.into_iter().map(board_from_raw).collect()
}

type ChannelRaw = (String, String, String, Option<String>, i64);

const CHANNEL_COLUMNS: &str = "id, board_id, name, default_schema_id, created_at_ms";

fn channel_from_row(row: &Row<'_>) -> rusqlite::Result<ChannelRaw> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
    ))
}

fn channel_from_raw(raw: ChannelRaw) -> CoreResult<Channel> {
    let (id, board_id, name, default_schema_id, created_at_ms) = raw;
    Ok(Channel {
        id: ChannelId::new(id)?,
        board_id: BoardId::new(board_id)?,
        name,
        default_schema_id: default_schema_id.map(SchemaId::new).transpose()?,
        created_at_ms,
    })
}

pub fn find_channel(
    conn: &Connection,
    board_id: &BoardId,
    name: &str,
) -> CoreResult<Option<Channel>> {
    conn.query_row(
        &format!("SELECT {CHANNEL_COLUMNS} FROM channels WHERE board_id = ?1 AND name = ?2"),
        params![board_id.as_str(), name],
        channel_from_row,
    )
    .optional()?
    .map(channel_from_raw)
    .transpose()
}

pub fn list_channels(conn: &Connection, board_id: &BoardId) -> CoreResult<Vec<Channel>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {CHANNEL_COLUMNS} FROM channels WHERE board_id = ?1 ORDER BY created_at_ms, rowid"
    ))?;
    let raws = stmt
        .query_map([board_id.as_str()], channel_from_row)?
        .collect::<Result<Vec<_>, _>>()?;
    raws.into_iter().map(channel_from_raw).collect()
}

type SchemaRaw = (String, Option<String>, String, i64, String, i64);

pub const SCHEMA_COLUMNS: &str = "id, board_id, card_type, revision, schema_json, created_at_ms";

pub fn schema_from_row(row: &Row<'_>) -> rusqlite::Result<SchemaRaw> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
    ))
}

pub fn schema_from_raw(raw: SchemaRaw) -> CoreResult<CardSchema> {
    let (id, board_id, card_type, revision, schema_json, created_at_ms) = raw;
    Ok(CardSchema {
        id: SchemaId::new(id)?,
        board_id: board_id.map(BoardId::new).transpose()?,
        card_type,
        revision: u32::try_from(revision)
            .map_err(|_| CoreError::internal("schema revision out of range"))?,
        schema: serde_json::from_str(&schema_json)?,
        created_at_ms,
    })
}

/// Latest schema revision for `card_type` visible on `board_id` (board-specific first).
pub fn resolve_schema(
    conn: &Connection,
    board_id: &BoardId,
    card_type: &str,
) -> CoreResult<CardSchema> {
    conn.query_row(
        &format!(
            "SELECT {SCHEMA_COLUMNS} FROM card_schemas
             WHERE card_type = ?2 AND (board_id = ?1 OR board_id IS NULL)
             ORDER BY board_id IS NULL, revision DESC LIMIT 1"
        ),
        params![board_id.as_str(), card_type],
        schema_from_row,
    )
    .optional()?
    .map(schema_from_raw)
    .transpose()?
    .ok_or_else(|| CoreError::not_found("card type", card_type))
}

pub fn schema_by_id(conn: &Connection, id: &SchemaId) -> CoreResult<Option<CardSchema>> {
    conn.query_row(
        &format!("SELECT {SCHEMA_COLUMNS} FROM card_schemas WHERE id = ?1"),
        [id.as_str()],
        schema_from_row,
    )
    .optional()?
    .map(schema_from_raw)
    .transpose()
}

// ---------------------------------------------------------------------------
// Threads
// ---------------------------------------------------------------------------

/// Thread row with the context needed for events and lease checks.
#[derive(Debug, Clone)]
pub struct ThreadRow {
    pub id: ThreadId,
    pub board_id: BoardId,
    pub channel_id: ChannelId,
    pub channel_name: String,
    pub number: ThreadNumber,
    pub title: String,
    pub external_key: Option<String>,
    pub state: ThreadState,
    pub last_epoch: Epoch,
    pub current_attempt_id: Option<AttemptId>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

type ThreadRaw = (
    String,
    String,
    String,
    String,
    i64,
    String,
    Option<String>,
    String,
    i64,
    Option<String>,
    i64,
    i64,
);

pub const THREAD_COLUMNS: &str = "t.id, t.board_id, t.channel_id, c.name, t.number, t.title, \
     t.external_key, t.state, t.last_epoch, t.current_attempt_id, t.created_at_ms, t.updated_at_ms";

/// Number of columns in [`THREAD_COLUMNS`]; extra selected columns start at this index.
pub const THREAD_COLUMN_COUNT: usize = 12;

pub const THREAD_FROM: &str = "threads t JOIN channels c ON c.id = t.channel_id";

pub fn thread_from_row(row: &Row<'_>) -> rusqlite::Result<ThreadRaw> {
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
        row.get(9)?,
        row.get(10)?,
        row.get(11)?,
    ))
}

pub fn thread_from_raw(raw: ThreadRaw) -> CoreResult<ThreadRow> {
    let (
        id,
        board_id,
        channel_id,
        channel_name,
        number,
        title,
        external_key,
        state,
        last_epoch,
        current,
        created,
        updated,
    ) = raw;
    Ok(ThreadRow {
        id: ThreadId::new(id)?,
        board_id: BoardId::new(board_id)?,
        channel_id: ChannelId::new(channel_id)?,
        channel_name,
        number: thread_number(number)?,
        title,
        external_key,
        state: parse_thread_state(&state)?,
        last_epoch: Epoch::new(to_u64(last_epoch, "epoch")?),
        current_attempt_id: current.map(AttemptId::new).transpose()?,
        created_at_ms: created,
        updated_at_ms: updated,
    })
}

pub fn thread_row(
    conn: &Connection,
    board_id: &BoardId,
    number: ThreadNumber,
) -> CoreResult<ThreadRow> {
    conn.query_row(
        &format!(
            "SELECT {THREAD_COLUMNS} FROM {THREAD_FROM} WHERE t.board_id = ?1 AND t.number = ?2"
        ),
        params![board_id.as_str(), to_i64(number.get(), "thread number")?],
        thread_from_row,
    )
    .optional()?
    .map(thread_from_raw)
    .transpose()?
    .ok_or_else(|| CoreError::not_found("thread", number.to_string()))
}

pub fn thread_row_by_id(conn: &Connection, id: &str) -> CoreResult<ThreadRow> {
    conn.query_row(
        &format!("SELECT {THREAD_COLUMNS} FROM {THREAD_FROM} WHERE t.id = ?1"),
        [id],
        thread_from_row,
    )
    .optional()?
    .map(thread_from_raw)
    .transpose()?
    .ok_or_else(|| CoreError::not_found("thread", id))
}

pub fn thread_labels(conn: &Connection, thread_id: &ThreadId) -> CoreResult<Vec<String>> {
    let mut stmt =
        conn.prepare("SELECT label FROM thread_labels WHERE thread_id = ?1 ORDER BY label")?;
    let labels = stmt
        .query_map([thread_id.as_str()], |row| row.get(0))?
        .collect::<Result<Vec<String>, _>>()?;
    Ok(labels)
}

/// Build the public [`Thread`] view, deriving the active lease from `now`.
pub fn build_thread(conn: &Connection, row: &ThreadRow, now: &ClockReading) -> CoreResult<Thread> {
    let active_lease = match &row.current_attempt_id {
        Some(id) => attempt_by_id(conn, id)?.and_then(|attempt| attempt.summary(now)),
        None => None,
    };
    Ok(Thread {
        id: row.id.clone(),
        board_id: row.board_id.clone(),
        channel_id: row.channel_id.clone(),
        channel_name: row.channel_name.clone(),
        number: row.number,
        title: row.title.clone(),
        external_key: row.external_key.clone(),
        state: row.state,
        last_epoch: row.last_epoch,
        active_lease,
        labels: thread_labels(conn, &row.id)?,
        created_at_ms: row.created_at_ms,
        updated_at_ms: row.updated_at_ms,
    })
}

// ---------------------------------------------------------------------------
// Lease attempts
// ---------------------------------------------------------------------------

/// Stored attempt including private proof material.
#[derive(Debug, Clone)]
pub struct Attempt {
    pub model: LeaseAttempt,
    pub instance_id: String,
    pub token: String,
    pub ttl_ms: u64,
    pub runner: RunnerKind,
}

impl Attempt {
    /// Whether the attempt holds a live lease at `now`.
    pub fn is_live(&self, now: &ClockReading) -> bool {
        self.model.disposition == AttemptDisposition::Active
            && self.model.clock_id == now.clock_id
            && now.monotonic_ns < self.model.deadline_ns
    }

    /// Remaining lease time at `now` (zero if not live).
    pub fn remaining_ms(&self, now: &ClockReading) -> u64 {
        if self.is_live(now) {
            ns_to_ms(self.model.deadline_ns.saturating_sub(now.monotonic_ns))
        } else {
            0
        }
    }

    /// Whether a runner session is bound or was requested for this attempt.
    pub const fn runner_bound(&self) -> bool {
        self.model.session.is_some() || !matches!(self.runner, RunnerKind::None)
    }

    pub fn summary(&self, now: &ClockReading) -> Option<LeaseSummary> {
        self.is_live(now).then(|| LeaseSummary {
            attempt_id: self.model.attempt_id.clone(),
            actor: self.model.actor.clone(),
            epoch: self.model.epoch,
            remaining_ms: self.remaining_ms(now),
            expires_at_ms: self.model.expires_at_ms,
            worktree: self.model.worktree.clone(),
            session: self.model.session.clone(),
        })
    }
}

pub const ATTEMPT_COLUMNS: &str = "a.attempt_id, a.board_id, a.thread_id, t.number, a.actor, \
     a.epoch, a.instance_id, a.token, a.clock_id, a.deadline_ns, a.ttl_ms, a.expires_at_ms, \
     a.disposition, a.runner, a.worktree_json, a.session_json, a.created_at_ms, \
     a.grant_revoked_at_ms";

pub const ATTEMPT_FROM: &str = "lease_attempts a JOIN threads t ON t.id = a.thread_id";

pub struct AttemptRaw {
    attempt_id: String,
    board_id: String,
    thread_id: String,
    number: i64,
    actor: String,
    epoch: i64,
    instance_id: String,
    token: String,
    clock_id: String,
    deadline_ns: i64,
    ttl_ms: i64,
    expires_at_ms: i64,
    disposition: String,
    runner: String,
    worktree_json: Option<String>,
    session_json: Option<String>,
    created_at_ms: i64,
    grant_revoked_at_ms: Option<i64>,
}

pub fn attempt_from_row(row: &Row<'_>) -> rusqlite::Result<AttemptRaw> {
    Ok(AttemptRaw {
        attempt_id: row.get(0)?,
        board_id: row.get(1)?,
        thread_id: row.get(2)?,
        number: row.get(3)?,
        actor: row.get(4)?,
        epoch: row.get(5)?,
        instance_id: row.get(6)?,
        token: row.get(7)?,
        clock_id: row.get(8)?,
        deadline_ns: row.get(9)?,
        ttl_ms: row.get(10)?,
        expires_at_ms: row.get(11)?,
        disposition: row.get(12)?,
        runner: row.get(13)?,
        worktree_json: row.get(14)?,
        session_json: row.get(15)?,
        created_at_ms: row.get(16)?,
        grant_revoked_at_ms: row.get(17)?,
    })
}

pub fn attempt_from_raw(raw: AttemptRaw) -> CoreResult<Attempt> {
    let worktree: Option<WorktreeBinding> = parse_json_opt(raw.worktree_json)?;
    let session: Option<SessionHandle> = parse_json_opt(raw.session_json)?;
    Ok(Attempt {
        model: LeaseAttempt {
            attempt_id: AttemptId::new(raw.attempt_id)?,
            board_id: BoardId::new(raw.board_id)?,
            thread_id: ThreadId::new(raw.thread_id)?,
            thread_number: thread_number(raw.number)?,
            actor: raw.actor,
            epoch: Epoch::new(to_u64(raw.epoch, "epoch")?),
            clock_id: raw.clock_id,
            deadline_ns: to_u64(raw.deadline_ns, "deadline")?,
            expires_at_ms: raw.expires_at_ms,
            disposition: parse_disposition(&raw.disposition)?,
            worktree,
            session,
            created_at_ms: raw.created_at_ms,
            grant_revoked_at_ms: raw.grant_revoked_at_ms,
        },
        instance_id: raw.instance_id,
        token: raw.token,
        ttl_ms: to_u64(raw.ttl_ms, "ttl")?,
        runner: parse_runner(&raw.runner)?,
    })
}

pub fn attempt_by_id(conn: &Connection, id: &AttemptId) -> CoreResult<Option<Attempt>> {
    conn.query_row(
        &format!("SELECT {ATTEMPT_COLUMNS} FROM {ATTEMPT_FROM} WHERE a.attempt_id = ?1"),
        [id.as_str()],
        attempt_from_row,
    )
    .optional()?
    .map(attempt_from_raw)
    .transpose()
}

pub fn query_attempts(
    conn: &Connection,
    where_clause: &str,
    params: impl rusqlite::Params,
) -> CoreResult<Vec<Attempt>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {ATTEMPT_COLUMNS} FROM {ATTEMPT_FROM} WHERE {where_clause}"
    ))?;
    let raws = stmt
        .query_map(params, attempt_from_row)?
        .collect::<Result<Vec<_>, _>>()?;
    raws.into_iter().map(attempt_from_raw).collect()
}

// ---------------------------------------------------------------------------
// Cards
// ---------------------------------------------------------------------------

pub fn thread_cards(conn: &Connection, thread: &ThreadRow) -> CoreResult<Vec<Card>> {
    query_thread_cards(conn, thread, &CardQuery::default())
}

/// Filter, order, and page of a card query, applied in SQL.
#[derive(Debug, Clone, Copy, Default)]
pub struct CardQuery<'a> {
    /// Only cards of this type.
    pub card_type: Option<&'a str>,
    /// Newest first instead of oldest first.
    pub newest_first: bool,
    /// Most cards to return.
    pub limit: Option<u32>,
}

/// Cards on a thread, filtered by type, ordered, and limited inside `SQLite`, so asking for
/// the latest card never decodes the whole thread.
pub fn query_thread_cards(
    conn: &Connection,
    thread: &ThreadRow,
    query: &CardQuery<'_>,
) -> CoreResult<Vec<Card>> {
    let order = if query.newest_first { "DESC" } else { "ASC" };
    let mut stmt = conn.prepare(&format!(
        "SELECT id, card_type, schema_id, actor, attempt_id, data_json, created_at_ms
         FROM cards WHERE thread_id = ?1 AND (?2 IS NULL OR card_type = ?2)
         ORDER BY rowid {order} LIMIT ?3"
    ))?;
    // SQLite treats a negative LIMIT as "no limit".
    let limit = query.limit.map_or(-1, i64::from);
    let raws = stmt
        .query_map(params![thread.id.as_str(), query.card_type, limit], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    raws.into_iter()
        .map(
            |(id, card_type, schema_id, actor, attempt_id, data, created_at_ms)| {
                Ok(Card {
                    id: CardId::new(id)?,
                    board_id: thread.board_id.clone(),
                    thread_id: thread.id.clone(),
                    thread_number: thread.number,
                    card_type,
                    schema_id: SchemaId::new(schema_id)?,
                    actor,
                    attempt_id: attempt_id.map(AttemptId::new).transpose()?,
                    data: serde_json::from_str(&data)?,
                    created_at_ms,
                })
            },
        )
        .collect()
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

/// Event to append in the current transaction.
pub struct NewEvent<'a> {
    pub kind: &'a str,
    /// Owning board, or `None` for a fleet-wide event.
    pub board_id: Option<&'a BoardId>,
    pub channel_name: Option<&'a str>,
    pub thread_number: Option<ThreadNumber>,
    pub actor: &'a str,
    pub entity_id: &'a str,
    pub causal_id: Option<&'a str>,
    pub payload: Value,
}

impl<'a> NewEvent<'a> {
    /// Event scoped to a thread.
    pub fn thread(
        kind: &'a str,
        thread: &'a ThreadRow,
        actor: &'a str,
        entity_id: &'a str,
        payload: Value,
    ) -> Self {
        Self {
            kind,
            board_id: Some(&thread.board_id),
            channel_name: Some(&thread.channel_name),
            thread_number: Some(thread.number),
            actor,
            entity_id,
            causal_id: None,
            payload,
        }
    }
}

pub fn insert_event(
    conn: &Connection,
    now: &ClockReading,
    event: &NewEvent<'_>,
) -> CoreResult<EventSeq> {
    let thread_number = event
        .thread_number
        .map(|n| to_i64(n.get(), "thread number"))
        .transpose()?;
    conn.execute(
        "INSERT INTO events (event_version, kind, board_id, channel_name, thread_number, actor,
                             entity_id, causal_id, payload_json, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            EVENT_VERSION,
            event.kind,
            event.board_id.map(BoardId::as_str),
            event.channel_name,
            thread_number,
            event.actor,
            event.entity_id,
            event.causal_id,
            serde_json::to_string(&event.payload)?,
            now.utc_ms,
        ],
    )?;
    Ok(EventSeq::new(to_u64(
        conn.last_insert_rowid(),
        "event seq",
    )?))
}

/// Event columns selected from `events e`, in the order [`event_from_row`] reads them.
pub const EVENT_COLUMNS: &str = "e.seq, e.event_version, e.kind, e.board_id, e.channel_name, \
     e.thread_number, e.actor, e.entity_id, e.causal_id, e.payload_json, e.created_at_ms";

/// Number of columns in [`EVENT_COLUMNS`]; extra selected columns start at this index.
pub const EVENT_COLUMN_COUNT: usize = 11;

/// An event row as stored.
pub struct EventRaw {
    seq: i64,
    version: i64,
    kind: String,
    board_id: Option<String>,
    channel_name: Option<String>,
    thread_number: Option<i64>,
    actor: String,
    entity_id: String,
    causal_id: Option<String>,
    payload: String,
    created_at_ms: i64,
}

pub fn event_from_row(row: &Row<'_>) -> rusqlite::Result<EventRaw> {
    Ok(EventRaw {
        seq: row.get(0)?,
        version: row.get(1)?,
        kind: row.get(2)?,
        board_id: row.get(3)?,
        channel_name: row.get(4)?,
        thread_number: row.get(5)?,
        actor: row.get(6)?,
        entity_id: row.get(7)?,
        causal_id: row.get(8)?,
        payload: row.get(9)?,
        created_at_ms: row.get(10)?,
    })
}

pub fn event_from_raw(raw: EventRaw) -> CoreResult<BoardEvent> {
    Ok(BoardEvent {
        seq: EventSeq::new(to_u64(raw.seq, "event seq")?),
        event_version: u32::try_from(raw.version)
            .map_err(|_| CoreError::internal("event version out of range"))?,
        kind: raw.kind,
        board_id: raw.board_id.map(BoardId::new).transpose()?,
        channel_name: raw.channel_name,
        thread_number: raw.thread_number.map(thread_number).transpose()?,
        actor: raw.actor,
        entity_id: raw.entity_id,
        causal_id: raw.causal_id,
        payload: serde_json::from_str(&raw.payload)?,
        created_at_ms: raw.created_at_ms,
    })
}

/// The event with sequence number `seq`.
pub fn event_by_seq(conn: &Connection, seq: EventSeq) -> CoreResult<BoardEvent> {
    conn.query_row(
        &format!("SELECT {EVENT_COLUMNS} FROM events e WHERE e.seq = ?1"),
        [to_i64(seq.get(), "event seq")?],
        event_from_row,
    )
    .optional()?
    .map(event_from_raw)
    .transpose()?
    .ok_or_else(|| CoreError::not_found("event", seq.to_string()))
}

/// Sequence of the newest event on one board (`0` when it has none).
pub fn board_cursor(conn: &Connection, board_id: &BoardId) -> CoreResult<EventSeq> {
    let seq: i64 = conn.query_row(
        "SELECT ifnull(max(seq), 0) FROM events WHERE board_id = ?1",
        [board_id.as_str()],
        |row| row.get(0),
    )?;
    Ok(EventSeq::new(to_u64(seq, "event seq")?))
}

pub fn current_cursor(conn: &Connection) -> CoreResult<EventSeq> {
    let seq: i64 = conn.query_row("SELECT ifnull(max(seq), 0) FROM events", [], |row| {
        row.get(0)
    })?;
    Ok(EventSeq::new(to_u64(seq, "event seq")?))
}

// ---------------------------------------------------------------------------
// Effect intents
// ---------------------------------------------------------------------------

pub const EFFECT_COLUMNS: &str =
    "id, board_id, thread_id, attempt_id, kind, status, payload_json, created_at_ms, updated_at_ms";

type EffectRaw = (
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    i64,
    i64,
);

pub fn effect_from_row(row: &Row<'_>) -> rusqlite::Result<EffectRaw> {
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

pub fn effect_from_raw(raw: EffectRaw) -> CoreResult<EffectIntent> {
    let (id, board_id, thread_id, attempt_id, kind, status, payload, created_at_ms, updated_at_ms) =
        raw;
    Ok(EffectIntent {
        id: EffectId::new(id)?,
        board_id: BoardId::new(board_id)?,
        thread_id: ThreadId::new(thread_id)?,
        attempt_id: AttemptId::new(attempt_id)?,
        kind: parse_effect_kind(&kind)?,
        status: parse_effect_status(&status)?,
        payload: serde_json::from_str(&payload)?,
        created_at_ms,
        updated_at_ms,
    })
}

pub fn query_effects(
    conn: &Connection,
    where_clause: &str,
    params: impl rusqlite::Params,
) -> CoreResult<Vec<EffectIntent>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {EFFECT_COLUMNS} FROM effect_intents WHERE {where_clause} ORDER BY rowid"
    ))?;
    let raws = stmt
        .query_map(params, effect_from_row)?
        .collect::<Result<Vec<_>, _>>()?;
    raws.into_iter().map(effect_from_raw).collect()
}

/// Persist a pending effect intent and its `effect.enqueued` event.
pub fn insert_effect(
    conn: &Connection,
    env: &TxEnv<'_>,
    thread: &ThreadRow,
    attempt_id: &AttemptId,
    kind: EffectKind,
    payload: Value,
) -> CoreResult<EffectIntent> {
    let now = &env.now;
    let intent = EffectIntent {
        id: EffectId::new(env.ids.next_ulid())?,
        board_id: thread.board_id.clone(),
        thread_id: thread.id.clone(),
        attempt_id: attempt_id.clone(),
        kind,
        status: EffectStatus::Pending,
        payload,
        created_at_ms: now.utc_ms,
        updated_at_ms: now.utc_ms,
    };
    conn.execute(
        "INSERT INTO effect_intents (id, board_id, thread_id, attempt_id, kind, status,
                                     payload_json, created_at_ms, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
        params![
            intent.id.as_str(),
            intent.board_id.as_str(),
            intent.thread_id.as_str(),
            intent.attempt_id.as_str(),
            kind.as_str(),
            intent.status.as_str(),
            serde_json::to_string(&intent.payload)?,
            now.utc_ms,
        ],
    )?;
    insert_event(
        conn,
        now,
        &NewEvent::thread(
            "effect.enqueued",
            thread,
            env.actor,
            intent.id.as_str(),
            serde_json::json!({
                "effect_id": intent.id,
                "attempt_id": attempt_id,
                "kind": kind,
            }),
        ),
    )?;
    Ok(intent)
}

/// Read the instance identity from `meta`.
pub fn instance_id(conn: &Connection) -> CoreResult<InstanceId> {
    let raw: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'instance_id'",
            [],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| CoreError::internal("instance_id missing from meta"))?;
    Ok(InstanceId::new(raw)?)
}
