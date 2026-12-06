//! Operator-approved schedules, their ticks, and their runs.
//!
//! A schedule fires on a fixed interval or a cron expression. Each firing records one
//! `schedule.tick` event and one `schedule_runs` row for its due slot in a single
//! transaction; the `(schedule_id, tick_slot_ms)` uniqueness makes a slot fire at most once.
//! Ticks missed while the daemon was down are coalesced into the latest due slot.

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::json;
use slateyard_model::{
    BoardEvent, BoardId, EventSeq, Schedule, ScheduleId, ScheduleRun, ScheduleRunId, ScheduleSpec,
    ScriptKind,
};

use super::BoardStore;
use super::boards::validate_name;
use super::rows::{NewEvent, TxEnv, board_by_name, event_by_seq, insert_event, to_i64, to_u64};
use super::scripts::script_detail;
use crate::cron::{CronSchedule, DEFAULT_TIMEZONE, parse_timezone};
use crate::error::{CoreError, CoreResult};
use crate::types::{AddSchedule, DueScheduleTick, ScheduleList, WriteContext};

/// Longest `every` interval in seconds (366 days).
pub const MAX_SCHEDULE_EVERY_SECS: u64 = 31_622_400;

/// Most recent schedule runs returned by [`BoardStore::list_schedules`].
pub const MAX_SCHEDULE_RUN_PAGE: usize = 100;

/// Most unfinished script runs returned by [`BoardStore::pending_schedule_runs`].
const MAX_PENDING_RUNS: usize = 64;

/// How long a schedule whose spec cannot be evaluated waits before trying again.
const RETRY_BROKEN_SPEC_MS: i64 = 3_600_000;

/// Final statuses accepted by [`BoardStore::finish_schedule_run`].
const FINISHED_STATUSES: &[&str] = &["succeeded", "failed"];

const SCHEDULE_COLUMNS: &str = "s.id, s.board_id, b.name, s.name, s.spec_kind, s.every_secs, \
     s.cron_expr, s.timezone, s.script_name, s.script_revision, s.script_digest, s.enabled, \
     s.next_run_at_ms, s.last_tick_at_ms, s.last_run_status, s.last_error, s.approved_by, \
     s.created_at_ms";

const SCHEDULE_FROM: &str = "schedules s LEFT JOIN boards b ON b.id = s.board_id";

struct ScheduleRaw {
    id: String,
    board_id: Option<String>,
    board: Option<String>,
    name: String,
    spec_kind: String,
    every_secs: Option<i64>,
    cron_expr: Option<String>,
    timezone: String,
    script_name: Option<String>,
    script_revision: Option<i64>,
    script_digest: Option<String>,
    enabled: i64,
    next_run_at_ms: i64,
    last_tick_at_ms: Option<i64>,
    last_run_status: Option<String>,
    last_error: Option<String>,
    approved_by: String,
    created_at_ms: i64,
}

fn schedule_from_row(row: &Row<'_>) -> rusqlite::Result<ScheduleRaw> {
    Ok(ScheduleRaw {
        id: row.get(0)?,
        board_id: row.get(1)?,
        board: row.get(2)?,
        name: row.get(3)?,
        spec_kind: row.get(4)?,
        every_secs: row.get(5)?,
        cron_expr: row.get(6)?,
        timezone: row.get(7)?,
        script_name: row.get(8)?,
        script_revision: row.get(9)?,
        script_digest: row.get(10)?,
        enabled: row.get(11)?,
        next_run_at_ms: row.get(12)?,
        last_tick_at_ms: row.get(13)?,
        last_run_status: row.get(14)?,
        last_error: row.get(15)?,
        approved_by: row.get(16)?,
        created_at_ms: row.get(17)?,
    })
}

fn schedule_from_raw(raw: ScheduleRaw) -> CoreResult<Schedule> {
    let spec = match (raw.spec_kind.as_str(), raw.every_secs, raw.cron_expr) {
        ("every", Some(secs), _) => ScheduleSpec::Every {
            seconds: to_u64(secs, "schedule interval")?,
        },
        ("cron", _, Some(expr)) => ScheduleSpec::Cron {
            expr,
            timezone: raw.timezone,
        },
        (kind, ..) => {
            return Err(CoreError::internal(format!(
                "schedule {} has an incomplete `{kind}` spec",
                raw.id
            )));
        }
    };
    Ok(Schedule {
        id: ScheduleId::new(raw.id)?,
        board_id: raw.board_id.map(BoardId::new).transpose()?,
        board: raw.board,
        name: raw.name,
        spec,
        script_name: raw.script_name,
        script_revision: raw
            .script_revision
            .map(|revision| {
                u32::try_from(revision)
                    .map_err(|_| CoreError::internal("schedule script revision out of range"))
            })
            .transpose()?,
        script_digest: raw.script_digest,
        enabled: raw.enabled != 0,
        next_run_at_ms: raw.next_run_at_ms,
        last_tick_at_ms: raw.last_tick_at_ms,
        last_run_status: raw.last_run_status,
        last_error: raw.last_error,
        approved_by: raw.approved_by,
        created_at_ms: raw.created_at_ms,
    })
}

fn query_schedules(
    conn: &Connection,
    where_clause: &str,
    params: impl rusqlite::Params,
) -> CoreResult<Vec<Schedule>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {SCHEDULE_COLUMNS} FROM {SCHEDULE_FROM} WHERE {where_clause}"
    ))?;
    let raws = stmt
        .query_map(params, schedule_from_row)?
        .collect::<Result<Vec<_>, _>>()?;
    raws.into_iter().map(schedule_from_raw).collect()
}

/// The live schedule with this ID.
pub fn live_schedule(conn: &Connection, id: &ScheduleId) -> CoreResult<Option<Schedule>> {
    Ok(
        query_schedules(conn, "s.id = ?1 AND s.removed_at_ms IS NULL", [id.as_str()])?
            .into_iter()
            .next(),
    )
}

/// The live schedule called `name` in a board's scope (`None` for the fleet scope).
fn named_schedule(
    conn: &Connection,
    board_id: Option<&BoardId>,
    name: &str,
) -> CoreResult<Schedule> {
    query_schedules(
        conn,
        "s.board_id IS ?1 AND s.name = ?2 AND s.removed_at_ms IS NULL",
        params![board_id.map(BoardId::as_str), name],
    )?
    .into_iter()
    .next()
    .ok_or_else(|| CoreError::not_found("schedule", name))
}

const RUN_COLUMNS: &str = "r.id, r.schedule_id, r.tick_slot_ms, r.event_seq, r.status, r.error, \
     r.mutations_applied, r.created_at_ms";

type RunRaw = (String, String, i64, i64, String, Option<String>, i64, i64);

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

fn run_from_raw(raw: RunRaw) -> CoreResult<ScheduleRun> {
    let (id, schedule_id, tick_slot_ms, seq, status, error, mutations, created_at_ms) = raw;
    Ok(ScheduleRun {
        id: ScheduleRunId::new(id)?,
        schedule_id: ScheduleId::new(schedule_id)?,
        tick_slot_ms,
        event_seq: EventSeq::new(to_u64(seq, "event seq")?),
        status,
        error,
        mutations_applied: u32::try_from(mutations)
            .map_err(|_| CoreError::internal("schedule mutation count out of range"))?,
        created_at_ms,
    })
}

fn query_runs(
    conn: &Connection,
    where_clause: &str,
    params: impl rusqlite::Params,
) -> CoreResult<Vec<ScheduleRun>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {RUN_COLUMNS} FROM schedule_runs r JOIN schedules s ON s.id = r.schedule_id
         WHERE {where_clause}"
    ))?;
    let raws = stmt
        .query_map(params, run_from_row)?
        .collect::<Result<Vec<_>, _>>()?;
    raws.into_iter().map(run_from_raw).collect()
}

fn page(limit: usize) -> i64 {
    i64::try_from(limit).unwrap_or(i64::MAX)
}

/// The spec an `add_schedule` request asks for, checked.
fn checked_spec(input: &AddSchedule) -> CoreResult<ScheduleSpec> {
    match (input.every_secs, &input.cron) {
        (Some(seconds), None) => {
            if input.timezone.is_some() {
                return Err(CoreError::invalid(
                    "a time zone only applies to cron schedules",
                ));
            }
            if seconds == 0 || seconds > MAX_SCHEDULE_EVERY_SECS {
                return Err(CoreError::invalid(format!(
                    "the interval must be between 1 second and {MAX_SCHEDULE_EVERY_SECS} \
                     seconds (366 days)"
                )));
            }
            Ok(ScheduleSpec::Every { seconds })
        }
        (None, Some(expr)) => {
            let timezone = input
                .timezone
                .clone()
                .unwrap_or_else(|| DEFAULT_TIMEZONE.to_owned());
            let expr = expr.split_whitespace().collect::<Vec<_>>().join(" ");
            CronSchedule::parse(&expr, &timezone)?;
            Ok(ScheduleSpec::Cron { expr, timezone })
        }
        _ => Err(CoreError::invalid(
            "a schedule needs exactly one of an interval (`--every`) or a cron expression \
             (`--cron`)",
        )),
    }
}

fn interval_ms(seconds: u64) -> CoreResult<i64> {
    seconds
        .checked_mul(1_000)
        .and_then(|ms| i64::try_from(ms).ok())
        .ok_or_else(|| CoreError::invalid("schedule interval overflow"))
}

/// First due time strictly after `now_ms`.
fn first_run_after(spec: &ScheduleSpec, now_ms: i64) -> CoreResult<i64> {
    match spec {
        ScheduleSpec::Every { seconds } => now_ms
            .checked_add(interval_ms(*seconds)?)
            .ok_or_else(|| CoreError::invalid("schedule time overflow")),
        ScheduleSpec::Cron { expr, timezone } => {
            CronSchedule::parse(expr, timezone)?.next_after(now_ms)
        }
    }
}

/// The latest due slot at or before `now_ms` (given that `due_ms <= now_ms` is due) and the
/// next due time strictly after `now_ms`.
fn coalesce(spec: &ScheduleSpec, due_ms: i64, now_ms: i64) -> CoreResult<(i64, i64)> {
    let overflow = || CoreError::internal("schedule time overflow");
    match spec {
        ScheduleSpec::Every { seconds } => {
            let period = interval_ms(*seconds)?;
            let missed = now_ms
                .checked_sub(due_ms)
                .and_then(|late| late.checked_div(period))
                .ok_or_else(overflow)?;
            let slot = missed
                .checked_mul(period)
                .and_then(|skip| due_ms.checked_add(skip))
                .ok_or_else(overflow)?;
            let next = slot.checked_add(period).ok_or_else(overflow)?;
            Ok((slot, next))
        }
        ScheduleSpec::Cron { expr, timezone } => {
            let cron = CronSchedule::parse(expr, timezone)?;
            let slot = cron.latest_at_or_before(now_ms, due_ms)?.unwrap_or(due_ms);
            Ok((slot, cron.next_after(now_ms)?))
        }
    }
}

/// Actor label of events and script runs caused by a schedule.
pub fn schedule_actor(schedule: &Schedule) -> String {
    format!("schedule:{}", schedule.name)
}

/// Insert a schedule lifecycle event (`schedule.added`, `schedule.paused`, and so on).
fn schedule_event(
    conn: &Connection,
    env: &TxEnv<'_>,
    kind: &str,
    schedule: &Schedule,
) -> CoreResult<EventSeq> {
    insert_event(
        conn,
        &env.now,
        &NewEvent {
            kind,
            board_id: schedule.board_id.as_ref(),
            channel_name: None,
            thread_number: None,
            actor: env.actor,
            entity_id: schedule.id.as_str(),
            causal_id: None,
            payload: json!({
                "schedule_id": schedule.id,
                "name": schedule.name,
                "board": schedule.board,
                "spec": schedule.spec,
                "script_name": schedule.script_name,
                "script_revision": schedule.script_revision,
                "enabled": schedule.enabled,
                "next_run_at_ms": schedule.next_run_at_ms,
            }),
        },
    )
}

/// Mark an `emitted` run finished, update its schedule's last status, and emit
/// `schedule.ran`.
///
/// Fails with [`CoreError::AlreadyExists`] when the run already finished.
pub fn finish_run_in_tx(
    conn: &Connection,
    env: &TxEnv<'_>,
    run_id: &ScheduleRunId,
    status: &str,
    error: Option<&str>,
    mutations_applied: u32,
) -> CoreResult<ScheduleRun> {
    if !FINISHED_STATUSES.contains(&status) {
        return Err(CoreError::invalid(format!(
            "a schedule run finishes as one of {}",
            FINISHED_STATUSES.join(", ")
        )));
    }
    let run = query_runs(conn, "r.id = ?1", [run_id.as_str()])?
        .into_iter()
        .next()
        .ok_or_else(|| CoreError::not_found("schedule run", run_id.as_str()))?;
    let changed = conn.execute(
        "UPDATE schedule_runs SET status = ?2, error = ?3, mutations_applied = ?4
         WHERE id = ?1 AND status = 'emitted'",
        params![run_id.as_str(), status, error, i64::from(mutations_applied)],
    )?;
    if changed == 0 {
        return Err(CoreError::AlreadyExists {
            entity: "schedule run result",
            key: run_id.as_str().to_owned(),
        });
    }
    conn.execute(
        "UPDATE schedules SET last_run_status = ?2, last_error = ?3 WHERE id = ?1",
        params![run.schedule_id.as_str(), status, error],
    )?;
    let schedule = query_schedules(conn, "s.id = ?1", [run.schedule_id.as_str()])?
        .into_iter()
        .next()
        .ok_or_else(|| CoreError::not_found("schedule", run.schedule_id.as_str()))?;
    insert_event(
        conn,
        &env.now,
        &NewEvent {
            kind: "schedule.ran",
            board_id: schedule.board_id.as_ref(),
            channel_name: None,
            thread_number: None,
            actor: env.actor,
            entity_id: run_id.as_str(),
            causal_id: None,
            payload: json!({
                "run_id": run_id,
                "schedule_id": schedule.id,
                "name": schedule.name,
                "board": schedule.board,
                "tick_slot_ms": run.tick_slot_ms,
                "trigger_seq": run.event_seq,
                "script_name": schedule.script_name,
                "script_revision": schedule.script_revision,
                "status": status,
                "error": error,
                "mutations_applied": mutations_applied,
            }),
        },
    )?;
    Ok(ScheduleRun {
        status: status.to_owned(),
        error: error.map(str::to_owned),
        mutations_applied,
        ..run
    })
}

/// Fire one due schedule. Returns the tick when a new run was recorded.
fn tick_one(
    conn: &Connection,
    env: &TxEnv<'_>,
    schedule: &Schedule,
) -> CoreResult<Option<DueScheduleTick>> {
    let now = env.now.utc_ms;
    let (slot, next) = match coalesce(&schedule.spec, schedule.next_run_at_ms, now) {
        Ok(times) => times,
        Err(error) => {
            // A spec that no longer evaluates (for example, a removed time zone) must not
            // stop other schedules; record why and try again later.
            conn.execute(
                "UPDATE schedules SET next_run_at_ms = ?2, last_run_status = 'failed',
                                      last_error = ?3
                 WHERE id = ?1",
                params![
                    schedule.id.as_str(),
                    now.saturating_add(RETRY_BROKEN_SPEC_MS),
                    error.to_string()
                ],
            )?;
            return Ok(None);
        }
    };
    let fired: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM schedule_runs WHERE schedule_id = ?1 AND tick_slot_ms = ?2",
            params![schedule.id.as_str(), slot],
            |row| row.get(0),
        )
        .optional()?;
    if fired.is_some() {
        conn.execute(
            "UPDATE schedules SET next_run_at_ms = ?2 WHERE id = ?1",
            params![schedule.id.as_str(), next],
        )?;
        return Ok(None);
    }
    let run_id = ScheduleRunId::new(env.ids.next_ulid())?;
    let actor = schedule_actor(schedule);
    let seq = insert_event(
        conn,
        &env.now,
        &NewEvent {
            kind: "schedule.tick",
            board_id: schedule.board_id.as_ref(),
            channel_name: None,
            thread_number: None,
            actor: &actor,
            entity_id: schedule.id.as_str(),
            causal_id: Some(run_id.as_str()),
            payload: json!({
                "schedule_id": schedule.id,
                "run_id": run_id,
                "name": schedule.name,
                "board": schedule.board,
                "tick_slot_ms": slot,
                "spec": schedule.spec,
                "script_name": schedule.script_name,
                "script_revision": schedule.script_revision,
            }),
        },
    )?;
    conn.execute(
        "INSERT INTO schedule_runs (id, schedule_id, tick_slot_ms, event_seq, status,
                                    created_at_ms)
         VALUES (?1, ?2, ?3, ?4, 'emitted', ?5)",
        params![
            run_id.as_str(),
            schedule.id.as_str(),
            slot,
            to_i64(seq.get(), "event seq")?,
            now
        ],
    )?;
    if schedule.script_name.is_some() {
        conn.execute(
            "UPDATE schedules SET next_run_at_ms = ?2, last_tick_at_ms = ?3 WHERE id = ?1",
            params![schedule.id.as_str(), next, slot],
        )?;
    } else {
        conn.execute(
            "UPDATE schedules SET next_run_at_ms = ?2, last_tick_at_ms = ?3,
                                  last_run_status = 'emitted', last_error = NULL
             WHERE id = ?1",
            params![schedule.id.as_str(), next, slot],
        )?;
    }
    let schedule = query_schedules(conn, "s.id = ?1", [schedule.id.as_str()])?
        .into_iter()
        .next()
        .ok_or_else(|| CoreError::not_found("schedule", schedule.id.as_str()))?;
    Ok(Some(DueScheduleTick {
        run: ScheduleRun {
            id: run_id,
            schedule_id: schedule.id.clone(),
            tick_slot_ms: slot,
            event_seq: seq,
            status: "emitted".to_owned(),
            error: None,
            mutations_applied: 0,
            created_at_ms: now,
        },
        event: event_by_seq(conn, seq)?,
        schedule,
    }))
}

impl BoardStore {
    /// Approve a schedule. A board-scoped schedule may pin a runnable script (the latest
    /// revision when unspecified) and its digest; a fleet-wide schedule (`board: None`)
    /// only emits `schedule.tick`. The first tick is due strictly after now. Emits
    /// `schedule.added`.
    ///
    /// # Errors
    /// Returns [`CoreError::InvalidInput`] for a bad name, spec, or time zone, a script on a
    /// fleet-wide schedule, or a library script; [`CoreError::NotFound`] for an unknown
    /// board, script, or revision; and [`CoreError::AlreadyExists`] when a live schedule in
    /// the same scope already uses the name.
    pub fn add_schedule(
        &mut self,
        ctx: &WriteContext,
        input: &AddSchedule,
    ) -> CoreResult<Schedule> {
        validate_name("schedule", &input.name)?;
        let spec = checked_spec(input)?;
        if let Some(script) = &input.script_name {
            validate_name("script", script)?;
            if input.board.is_none() {
                return Err(CoreError::invalid(
                    "scripts are board-scoped: a fleet-wide (`--all`) schedule cannot run a \
                     script; add the schedule to a board instead",
                ));
            }
        } else if input.script_revision.is_some() {
            return Err(CoreError::invalid("a script revision needs a script name"));
        }
        if let ScheduleSpec::Cron { timezone, .. } = &spec {
            parse_timezone(timezone)?;
        }
        self.write(ctx, "add_schedule", input, |tx, env| {
            let board = input
                .board
                .as_deref()
                .map(|name| board_by_name(tx, name))
                .transpose()?;
            let board_id = board.as_ref().map(|board| &board.id);
            let script = match (&board, &input.script_name) {
                (Some(board), Some(name)) => {
                    let detail = script_detail(tx, &board.id, name, input.script_revision)?;
                    if detail.package.kind != ScriptKind::Runnable {
                        return Err(CoreError::invalid(format!(
                            "`{name}` is a library; schedules run runnable scripts"
                        )));
                    }
                    Some(detail)
                }
                _ => None,
            };
            let taken: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM schedules
                     WHERE board_id IS ?1 AND name = ?2 AND removed_at_ms IS NULL",
                    params![board_id.map(BoardId::as_str), input.name],
                    |row| row.get(0),
                )
                .optional()?;
            if taken.is_some() {
                return Err(CoreError::AlreadyExists {
                    entity: "schedule",
                    key: input.name.clone(),
                });
            }
            let id = ScheduleId::new(env.ids.next_ulid())?;
            let next_run_at_ms = first_run_after(&spec, env.now.utc_ms)?;
            let (every_secs, cron_expr, timezone) = match &spec {
                ScheduleSpec::Every { seconds } => (
                    Some(to_i64(*seconds, "schedule interval")?),
                    None,
                    DEFAULT_TIMEZONE,
                ),
                ScheduleSpec::Cron { expr, timezone } => {
                    (None, Some(expr.as_str()), timezone.as_str())
                }
            };
            let spec_kind = match spec {
                ScheduleSpec::Every { .. } => "every",
                ScheduleSpec::Cron { .. } => "cron",
            };
            tx.execute(
                "INSERT INTO schedules (id, board_id, name, spec_kind, every_secs, cron_expr,
                                        timezone, script_name, script_revision, script_digest,
                                        enabled, next_run_at_ms, approved_by, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 1, ?11, ?12, ?13)",
                params![
                    id.as_str(),
                    board_id.map(BoardId::as_str),
                    input.name,
                    spec_kind,
                    every_secs,
                    cron_expr,
                    timezone,
                    script.as_ref().map(|s| s.package.name.as_str()),
                    script.as_ref().map(|s| i64::from(s.revision.revision)),
                    script.as_ref().map(|s| s.revision.digest.as_str()),
                    next_run_at_ms,
                    env.actor,
                    env.now.utc_ms,
                ],
            )?;
            let schedule = query_schedules(tx, "s.id = ?1", [id.as_str()])?
                .into_iter()
                .next()
                .ok_or_else(|| CoreError::internal("new schedule vanished"))?;
            schedule_event(tx, env, "schedule.added", &schedule)?;
            Ok(schedule)
        })
    }

    /// Live schedules and their most recent runs (newest first, at most
    /// [`MAX_SCHEDULE_RUN_PAGE`]).
    ///
    /// With `include_all`, every schedule on every board plus the fleet-wide ones. Otherwise
    /// the schedules of `board`, or the fleet-wide schedules when `board` is `None`.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board.
    pub fn list_schedules(
        &self,
        board: Option<&str>,
        include_all: bool,
    ) -> CoreResult<ScheduleList> {
        self.read(|conn, _| {
            let board_id = if include_all {
                None
            } else {
                board
                    .map(|name| board_by_name(conn, name))
                    .transpose()?
                    .map(|b| b.id)
            };
            let scope = board_id.as_ref().map(BoardId::as_str);
            let schedules = query_schedules(
                conn,
                "s.removed_at_ms IS NULL AND (?1 OR s.board_id IS ?2)
                 ORDER BY ifnull(b.name, ''), s.name",
                params![include_all, scope],
            )?;
            let recent_runs = query_runs(
                conn,
                "(?1 OR s.board_id IS ?2) ORDER BY r.rowid DESC LIMIT ?3",
                params![include_all, scope, page(MAX_SCHEDULE_RUN_PAGE)],
            )?;
            Ok(ScheduleList {
                schedules,
                recent_runs,
            })
        })
    }

    /// Pause (`enabled: false`) or resume a schedule. Resuming moves the next due time to
    /// the first slot strictly after now, so a long pause never fires a stale tick. Emits
    /// `schedule.paused` or `schedule.resumed`; a schedule already in the requested state
    /// is returned unchanged.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board or schedule.
    pub fn set_schedule_enabled(
        &mut self,
        ctx: &WriteContext,
        board: Option<&str>,
        name: &str,
        enabled: bool,
    ) -> CoreResult<Schedule> {
        let input = json!({ "board": board, "name": name, "enabled": enabled });
        self.write(ctx, "set_schedule_enabled", &input, |tx, env| {
            let board_id = board
                .map(|name| board_by_name(tx, name))
                .transpose()?
                .map(|b| b.id);
            let schedule = named_schedule(tx, board_id.as_ref(), name)?;
            if schedule.enabled == enabled {
                return Ok(schedule);
            }
            if enabled {
                let next = first_run_after(&schedule.spec, env.now.utc_ms)?;
                tx.execute(
                    "UPDATE schedules SET enabled = 1, next_run_at_ms = ?2 WHERE id = ?1",
                    params![schedule.id.as_str(), next],
                )?;
            } else {
                tx.execute(
                    "UPDATE schedules SET enabled = 0 WHERE id = ?1",
                    [schedule.id.as_str()],
                )?;
            }
            let schedule = query_schedules(tx, "s.id = ?1", [schedule.id.as_str()])?
                .into_iter()
                .next()
                .ok_or_else(|| CoreError::internal("schedule vanished"))?;
            let kind = if enabled {
                "schedule.resumed"
            } else {
                "schedule.paused"
            };
            schedule_event(tx, env, kind, &schedule)?;
            Ok(schedule)
        })
    }

    /// Remove a schedule so it never fires again. Its run history is kept. Emits
    /// `schedule.removed`.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board or schedule.
    pub fn remove_schedule(
        &mut self,
        ctx: &WriteContext,
        board: Option<&str>,
        name: &str,
    ) -> CoreResult<Schedule> {
        let input = json!({ "board": board, "name": name });
        self.write(ctx, "remove_schedule", &input, |tx, env| {
            let board_id = board
                .map(|name| board_by_name(tx, name))
                .transpose()?
                .map(|b| b.id);
            let schedule = named_schedule(tx, board_id.as_ref(), name)?;
            tx.execute(
                "UPDATE schedules SET enabled = 0, removed_at_ms = ?2 WHERE id = ?1",
                params![schedule.id.as_str(), env.now.utc_ms],
            )?;
            let schedule = Schedule {
                enabled: false,
                ..schedule
            };
            schedule_event(tx, env, "schedule.removed", &schedule)?;
            Ok(schedule)
        })
    }

    /// Fire every enabled, live schedule that is due now.
    ///
    /// Each due schedule fires once for the latest due slot (missed slots are coalesced),
    /// and its next due time moves strictly after now. A slot that already has a run only
    /// advances the schedule. Returns the new ticks; those with a pinned script still have
    /// to run it and record the outcome with [`BoardStore::finish_schedule_run`] or through
    /// [`BoardStore::apply_script_plan`].
    ///
    /// # Errors
    /// Returns a storage error.
    pub fn tick_due_schedules(&mut self) -> CoreResult<Vec<DueScheduleTick>> {
        self.system_write(|tx, env| {
            let due = query_schedules(
                tx,
                "s.enabled = 1 AND s.removed_at_ms IS NULL AND s.next_run_at_ms <= ?1
                 ORDER BY s.next_run_at_ms, s.rowid",
                [env.now.utc_ms],
            )?;
            let mut ticks = Vec::new();
            for schedule in &due {
                if let Some(tick) = tick_one(tx, env, schedule)? {
                    ticks.push(tick);
                }
            }
            Ok(ticks)
        })
    }

    /// Ticks of enabled, live schedules whose pinned script has not finished yet, oldest
    /// first. This includes ticks just returned by [`BoardStore::tick_due_schedules`] and
    /// ticks whose script never ran because the daemon stopped in between.
    ///
    /// # Errors
    /// Returns a storage error.
    pub fn pending_schedule_runs(&self) -> CoreResult<Vec<DueScheduleTick>> {
        self.read(|conn, _| {
            let runs = query_runs(
                conn,
                "r.status = 'emitted' AND s.script_name IS NOT NULL AND s.enabled = 1
                 AND s.removed_at_ms IS NULL ORDER BY r.rowid LIMIT ?1",
                [page(MAX_PENDING_RUNS)],
            )?;
            runs.into_iter()
                .map(|run| {
                    let schedule = live_schedule(conn, &run.schedule_id)?.ok_or_else(|| {
                        CoreError::not_found("schedule", run.schedule_id.as_str())
                    })?;
                    Ok(DueScheduleTick {
                        event: event_by_seq(conn, run.event_seq)?,
                        schedule,
                        run,
                    })
                })
                .collect()
        })
    }

    /// Record the outcome of a schedule run's pinned script (`succeeded` or `failed`).
    /// Failed runs appear as `schedule_failed` attention items until a later run succeeds.
    /// Emits `schedule.ran`.
    ///
    /// # Errors
    /// Returns [`CoreError::AlreadyExists`] when the run already finished,
    /// [`CoreError::NotFound`] for an unknown run, and [`CoreError::InvalidInput`] for an
    /// unknown status.
    pub fn finish_schedule_run(
        &mut self,
        run_id: &ScheduleRunId,
        status: &str,
        error: Option<&str>,
        mutations_applied: u32,
    ) -> CoreResult<ScheduleRun> {
        self.system_write(|tx, env| {
            finish_run_in_tx(tx, env, run_id, status, error, mutations_applied)
        })
    }

    /// The `schedule.tick` event of a run.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown event.
    pub fn event(&self, seq: EventSeq) -> CoreResult<BoardEvent> {
        self.read(|conn, _| event_by_seq(conn, seq))
    }
}
