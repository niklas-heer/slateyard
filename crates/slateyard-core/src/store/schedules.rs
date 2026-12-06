//! Operator-approved schedules, their ticks, and their runs.
//!
//! A schedule fires on a fixed interval or a cron expression. Each firing records one
//! `schedule.tick` event and one `schedule_runs` row for its due slot in a single
//! transaction; the `(schedule_id, tick_slot_ms)` uniqueness makes a slot fire at most once.
//! Ticks missed while the daemon was down are coalesced into the latest due slot.
//!
//! A schedule with a script runs it in one of two modes. A project fan-out schedule records
//! one run per project for each slot (its own project, or every project for a workspace
//! schedule); `(schedule_id, tick_slot_ms, board_id)` uniqueness deduplicates them. A
//! workspace digest records one read-only run whose JSON result is kept as the run output.
//! A slot settles once none of its runs is still `emitted`: it failed if any run failed,
//! and failing slots count towards a circuit breaker that disables the schedule after
//! [`CIRCUIT_BREAKER_THRESHOLD`] of them in a row. A run whose schedule was paused, disabled,
//! or removed while it waited or ran is `skipped`: it commits nothing and counts neither
//! way.

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Value, json};
use slateyard_model::{
    APPROVAL_APPROVED, APPROVAL_PENDING, BoardEvent, BoardId, EventSeq, Schedule, ScheduleId,
    ScheduleMode, ScheduleRun, ScheduleRunId, ScheduleSpec, ScriptKind, ScriptRevisionId,
};

use super::BoardStore;
use super::boards::validate_name;
use super::rows::{
    NewEvent, TxEnv, board_by_name, event_by_seq, insert_event, list_boards, to_i64, to_u64,
};
use super::scripts::script_detail;
use crate::cron::{CronSchedule, DEFAULT_TIMEZONE, parse_timezone};
use crate::error::{CoreError, CoreResult};
use crate::types::{
    AddSchedule, CIRCUIT_BREAKER_THRESHOLD, DueScheduleTick, ScheduleList, ScriptDetail,
    WriteContext,
};

/// Longest `every` interval in seconds (366 days).
pub const MAX_SCHEDULE_EVERY_SECS: u64 = 31_622_400;

/// Most recent schedule runs returned by [`BoardStore::list_schedules`].
pub const MAX_SCHEDULE_RUN_PAGE: usize = 50;

/// Largest serialized run output returned inline by [`BoardStore::list_schedules`]. A
/// larger output is replaced by a truncated preview, so a page of runs stays far below the
/// wire limit.
pub const MAX_LISTED_RUN_OUTPUT_BYTES: usize = 32 * 1024;

/// Characters of a truncated run output kept as its preview.
const TRUNCATED_PREVIEW_CHARS: usize = 2048;

/// Most unfinished script runs returned by [`BoardStore::pending_schedule_runs`].
const MAX_PENDING_RUNS: usize = 64;

/// How long a schedule whose spec cannot be evaluated waits before trying again.
const RETRY_BROKEN_SPEC_MS: i64 = 3_600_000;

/// Why a run of a paused schedule was skipped.
pub const SCHEDULE_PAUSED: &str = "schedule paused";

/// Final statuses accepted by [`BoardStore::finish_schedule_run`].
const FINISHED_STATUSES: &[&str] = &["succeeded", "failed", "skipped"];

const SCHEDULE_COLUMNS: &str = "s.id, s.board_id, b.name, s.name, s.spec_kind, s.every_secs, \
     s.cron_expr, s.timezone, s.script_name, s.script_revision, s.script_digest, s.enabled, \
     s.next_run_at_ms, s.last_tick_at_ms, s.last_run_status, s.last_error, s.approved_by, \
     s.created_at_ms, s.schedule_mode, s.script_revision_id, s.approval_status, \
     s.consecutive_failures, s.disabled_reason";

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
    mode: String,
    script_revision_id: Option<String>,
    approval_status: String,
    consecutive_failures: i64,
    disabled_reason: Option<String>,
}

/// Parse a stored schedule mode.
fn parse_mode(raw: &str) -> CoreResult<ScheduleMode> {
    match raw {
        "event" => Ok(ScheduleMode::Event),
        "project_fanout" => Ok(ScheduleMode::ProjectFanout),
        "workspace_digest" => Ok(ScheduleMode::WorkspaceDigest),
        other => Err(CoreError::internal(format!(
            "unknown schedule mode `{other}`"
        ))),
    }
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
        mode: row.get(18)?,
        script_revision_id: row.get(19)?,
        approval_status: row.get(20)?,
        consecutive_failures: row.get(21)?,
        disabled_reason: row.get(22)?,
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
        mode: parse_mode(&raw.mode)?,
        script_name: raw.script_name,
        script_revision: raw
            .script_revision
            .map(|revision| {
                u32::try_from(revision)
                    .map_err(|_| CoreError::internal("schedule script revision out of range"))
            })
            .transpose()?,
        script_revision_id: raw
            .script_revision_id
            .map(ScriptRevisionId::new)
            .transpose()?,
        script_digest: raw.script_digest,
        enabled: raw.enabled != 0,
        approval_status: raw.approval_status,
        consecutive_failures: u32::try_from(raw.consecutive_failures)
            .map_err(|_| CoreError::internal("schedule failure count out of range"))?,
        disabled_reason: raw.disabled_reason,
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

/// The project a schedule run acts on, if any.
///
/// # Errors
/// Returns [`CoreError::NotFound`] for an unknown run.
pub fn schedule_run_board(
    conn: &Connection,
    run_id: &ScheduleRunId,
) -> CoreResult<Option<BoardId>> {
    let board: Option<Option<String>> = conn
        .query_row(
            "SELECT board_id FROM schedule_runs WHERE id = ?1",
            [run_id.as_str()],
            |row| row.get(0),
        )
        .optional()?;
    board
        .ok_or_else(|| CoreError::not_found("schedule run", run_id.as_str()))?
        .map(BoardId::new)
        .transpose()
        .map_err(Into::into)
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

const RUN_COLUMNS: &str = "r.id, r.schedule_id, r.board_id, rb.name, r.tick_slot_ms, \
     r.event_seq, r.status, r.error, r.mutations_applied, r.output_json, r.created_at_ms";

struct RunRaw {
    id: String,
    schedule_id: String,
    board_id: Option<String>,
    board: Option<String>,
    tick_slot_ms: i64,
    event_seq: i64,
    status: String,
    error: Option<String>,
    mutations_applied: i64,
    output: Option<String>,
    created_at_ms: i64,
}

fn run_from_row(row: &Row<'_>) -> rusqlite::Result<RunRaw> {
    Ok(RunRaw {
        id: row.get(0)?,
        schedule_id: row.get(1)?,
        board_id: row.get(2)?,
        board: row.get(3)?,
        tick_slot_ms: row.get(4)?,
        event_seq: row.get(5)?,
        status: row.get(6)?,
        error: row.get(7)?,
        mutations_applied: row.get(8)?,
        output: row.get(9)?,
        created_at_ms: row.get(10)?,
    })
}

fn run_from_raw(raw: RunRaw) -> CoreResult<ScheduleRun> {
    Ok(ScheduleRun {
        id: ScheduleRunId::new(raw.id)?,
        schedule_id: ScheduleId::new(raw.schedule_id)?,
        board_id: raw.board_id.map(BoardId::new).transpose()?,
        board: raw.board,
        tick_slot_ms: raw.tick_slot_ms,
        event_seq: EventSeq::new(to_u64(raw.event_seq, "event seq")?),
        status: raw.status,
        error: raw.error,
        mutations_applied: u32::try_from(raw.mutations_applied)
            .map_err(|_| CoreError::internal("schedule mutation count out of range"))?,
        output: raw
            .output
            .map(|text| serde_json::from_str(&text))
            .transpose()?,
        created_at_ms: raw.created_at_ms,
    })
}

fn query_runs(
    conn: &Connection,
    where_clause: &str,
    params: impl rusqlite::Params,
) -> CoreResult<Vec<ScheduleRun>> {
    query_raw_runs(conn, where_clause, params)?
        .into_iter()
        .map(run_from_raw)
        .collect()
}

fn query_raw_runs(
    conn: &Connection,
    where_clause: &str,
    params: impl rusqlite::Params,
) -> CoreResult<Vec<RunRaw>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {RUN_COLUMNS} FROM schedule_runs r JOIN schedules s ON s.id = r.schedule_id
         LEFT JOIN boards rb ON rb.id = r.board_id
         WHERE {where_clause}"
    ))?;
    let raws = stmt
        .query_map(params, run_from_row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(raws)
}

/// Replace a stored output larger than [`MAX_LISTED_RUN_OUTPUT_BYTES`] with a compact
/// `{ "_truncated": true, "bytes": N, "preview": "..." }` object.
fn compact_output(mut raw: RunRaw) -> CoreResult<RunRaw> {
    if let Some(text) = &raw.output
        && text.len() > MAX_LISTED_RUN_OUTPUT_BYTES
    {
        let preview: String = text.chars().take(TRUNCATED_PREVIEW_CHARS).collect();
        raw.output = Some(serde_json::to_string(&json!({
            "_truncated": true,
            "bytes": text.len(),
            "preview": preview,
        }))?);
    }
    Ok(raw)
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
/// next due time strictly after `now_ms`. The next time is its own result: a slot that is
/// due still fires when no later one can be computed.
fn coalesce(spec: &ScheduleSpec, due_ms: i64, now_ms: i64) -> CoreResult<(i64, CoreResult<i64>)> {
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
            let next = slot.checked_add(period).ok_or_else(overflow);
            Ok((slot, next))
        }
        ScheduleSpec::Cron { expr, timezone } => {
            let cron = CronSchedule::parse(expr, timezone)?;
            let slot = cron.latest_at_or_before(now_ms, due_ms)?.unwrap_or(due_ms);
            Ok((slot, cron.next_after(now_ms)))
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
                "mode": schedule.mode,
                "script_name": schedule.script_name,
                "script_revision": schedule.script_revision,
                "script_revision_id": schedule.script_revision_id,
                "enabled": schedule.enabled,
                "approval_status": schedule.approval_status,
                "consecutive_failures": schedule.consecutive_failures,
                "disabled_reason": schedule.disabled_reason,
                "approved_by": schedule.approved_by,
                "next_run_at_ms": schedule.next_run_at_ms,
            }),
        },
    )
}

fn reload_schedule(conn: &Connection, id: &ScheduleId) -> CoreResult<Schedule> {
    query_schedules(conn, "s.id = ?1", [id.as_str()])?
        .into_iter()
        .next()
        .ok_or_else(|| CoreError::not_found("schedule", id.as_str()))
}

/// Settle a slot once none of its runs is still `emitted`. A slot with any failed run is
/// one failure: it sets the schedule's last status and error, counts towards the circuit
/// breaker, and disables the schedule (emitting `schedule.disabled`) once
/// [`CIRCUIT_BREAKER_THRESHOLD`] slots in a row failed. A slot whose runs succeeded (some
/// may have been skipped) resets the count. A slot whose runs were all skipped leaves the
/// schedule's status alone.
fn settle_slot(
    conn: &Connection,
    env: &TxEnv<'_>,
    schedule_id: &ScheduleId,
    tick_slot_ms: i64,
) -> CoreResult<()> {
    let (emitted, failed, succeeded): (i64, i64, i64) = conn.query_row(
        "SELECT count(*) FILTER (WHERE status = 'emitted'),
                count(*) FILTER (WHERE status = 'failed'),
                count(*) FILTER (WHERE status = 'succeeded')
         FROM schedule_runs WHERE schedule_id = ?1 AND tick_slot_ms = ?2",
        params![schedule_id.as_str(), tick_slot_ms],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if emitted > 0 {
        return Ok(());
    }
    if failed == 0 {
        if succeeded > 0 {
            conn.execute(
                "UPDATE schedules SET consecutive_failures = 0, last_run_status = 'succeeded',
                                      last_error = NULL
                 WHERE id = ?1",
                [schedule_id.as_str()],
            )?;
        }
        return Ok(());
    }
    let error: Option<String> = conn
        .query_row(
            "SELECT error FROM schedule_runs
             WHERE schedule_id = ?1 AND tick_slot_ms = ?2 AND status = 'failed'
             ORDER BY rowid DESC LIMIT 1",
            params![schedule_id.as_str(), tick_slot_ms],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let error = if failed > 1 {
        error.map(|error| format!("{failed} project runs failed; last: {error}"))
    } else {
        error
    };
    conn.execute(
        "UPDATE schedules SET consecutive_failures = consecutive_failures + 1,
                              last_run_status = 'failed', last_error = ?2
         WHERE id = ?1",
        params![schedule_id.as_str(), error],
    )?;
    let schedule = reload_schedule(conn, schedule_id)?;
    if schedule.enabled && schedule.consecutive_failures >= CIRCUIT_BREAKER_THRESHOLD {
        let reason = format!(
            "circuit_breaker: disabled after {} consecutive failures",
            schedule.consecutive_failures
        );
        disable_schedule(conn, env, &schedule, &reason)?;
    }
    Ok(())
}

/// Disable `schedule` with `reason`, skip its unfinished runs, and emit
/// `schedule.disabled`.
fn disable_schedule(
    conn: &Connection,
    env: &TxEnv<'_>,
    schedule: &Schedule,
    reason: &str,
) -> CoreResult<()> {
    conn.execute(
        "UPDATE schedules SET enabled = 0, disabled_reason = ?2 WHERE id = ?1",
        params![schedule.id.as_str(), reason],
    )?;
    skip_pending_runs(
        conn,
        env,
        &schedule.id,
        &format!("schedule disabled: {reason}"),
    )?;
    let schedule = reload_schedule(conn, &schedule.id)?;
    schedule_event(conn, env, "schedule.disabled", &schedule)?;
    Ok(())
}

/// Why a run of `schedule_id` may not commit now: its schedule was paused, disabled, or
/// removed. `None` when the schedule is live and enabled.
pub fn schedule_skip_reason(
    conn: &Connection,
    schedule_id: &ScheduleId,
) -> CoreResult<Option<String>> {
    let state: Option<(bool, Option<i64>, Option<String>)> = conn
        .query_row(
            "SELECT enabled, removed_at_ms, disabled_reason FROM schedules WHERE id = ?1",
            [schedule_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    Ok(match state {
        None | Some((_, Some(_), _)) => Some("schedule removed".to_owned()),
        Some((false, None, Some(reason))) => Some(format!("schedule disabled: {reason}")),
        Some((false, None, None)) => Some(SCHEDULE_PAUSED.to_owned()),
        Some((true, None, _)) => None,
    })
}

/// Mark every still `emitted` run of a scripted schedule `skipped` with `reason`, so a
/// paused, resumed, disabled, or removed schedule never runs a stale slot, and settle the
/// slots they belonged to. An event schedule's runs are complete once their tick is
/// emitted, so they stay as they are.
fn skip_pending_runs(
    conn: &Connection,
    env: &TxEnv<'_>,
    schedule_id: &ScheduleId,
    reason: &str,
) -> CoreResult<()> {
    let slots = conn
        .prepare(
            "SELECT DISTINCT r.tick_slot_ms FROM schedule_runs r
             JOIN schedules s ON s.id = r.schedule_id AND s.script_name IS NOT NULL
             WHERE r.schedule_id = ?1 AND r.status = 'emitted' ORDER BY r.tick_slot_ms",
        )?
        .query_map([schedule_id.as_str()], |row| row.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    conn.execute(
        "UPDATE schedule_runs SET status = 'skipped', error = ?2
         WHERE schedule_id = ?1 AND status = 'emitted'
           AND EXISTS (SELECT 1 FROM schedules s
                       WHERE s.id = ?1 AND s.script_name IS NOT NULL)",
        params![schedule_id.as_str(), reason],
    )?;
    for slot in slots {
        settle_slot(conn, env, schedule_id, slot)?;
    }
    Ok(())
}

/// Mark an `emitted` run finished, keep the script's JSON `output` (if any), settle its
/// slot (last status and circuit breaker), and emit `schedule.ran`.
///
/// A run whose schedule is no longer enabled finishes as `skipped` whatever its outcome,
/// without output.
///
/// Fails with [`CoreError::AlreadyExists`] when the run already finished.
pub fn finish_run_in_tx(
    conn: &Connection,
    env: &TxEnv<'_>,
    run_id: &ScheduleRunId,
    status: &str,
    error: Option<&str>,
    mutations_applied: u32,
    output: Option<&Value>,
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
    let skip_reason = if status == "skipped" {
        None
    } else {
        schedule_skip_reason(conn, &run.schedule_id)?
    };
    let (status, error, output) = skip_reason
        .as_deref()
        .map_or((status, error, output), |reason| {
            ("skipped", Some(reason), None)
        });
    let output_json = output
        .filter(|value| !value.is_null())
        .map(serde_json::to_string)
        .transpose()?;
    let changed = conn.execute(
        "UPDATE schedule_runs SET status = ?2, error = ?3, mutations_applied = ?4,
                                  output_json = ?5
         WHERE id = ?1 AND status = 'emitted'",
        params![
            run_id.as_str(),
            status,
            error,
            i64::from(mutations_applied),
            output_json
        ],
    )?;
    if changed == 0 {
        return Err(CoreError::AlreadyExists {
            entity: "schedule run result",
            key: run_id.as_str().to_owned(),
        });
    }
    settle_slot(conn, env, &run.schedule_id, run.tick_slot_ms)?;
    let schedule = reload_schedule(conn, &run.schedule_id)?;
    insert_event(
        conn,
        &env.now,
        &NewEvent {
            kind: "schedule.ran",
            board_id: run.board_id.as_ref().or(schedule.board_id.as_ref()),
            channel_name: None,
            thread_number: None,
            actor: env.actor,
            entity_id: run_id.as_str(),
            causal_id: None,
            payload: json!({
                "run_id": run_id,
                "schedule_id": schedule.id,
                "name": schedule.name,
                "board": run.board.as_ref().or(schedule.board.as_ref()),
                "mode": schedule.mode,
                "tick_slot_ms": run.tick_slot_ms,
                "trigger_seq": run.event_seq,
                "script_name": schedule.script_name,
                "script_revision": schedule.script_revision,
                "status": status,
                "error": error,
                "mutations_applied": mutations_applied,
                "has_output": output_json.is_some(),
            }),
        },
    )?;
    Ok(ScheduleRun {
        status: status.to_owned(),
        error: error.map(str::to_owned),
        mutations_applied,
        output: output.filter(|value| !value.is_null()).cloned(),
        ..run
    })
}

/// The projects a slot of `schedule` runs on: one run per entry, `None` for a run that is
/// not tied to a project (event-only and digest schedules).
fn run_targets(
    conn: &Connection,
    schedule: &Schedule,
) -> CoreResult<Vec<Option<(BoardId, String)>>> {
    match (schedule.mode, &schedule.board_id) {
        (ScheduleMode::ProjectFanout, Some(board_id)) => Ok(vec![Some((
            board_id.clone(),
            schedule.board.clone().unwrap_or_default(),
        ))]),
        (ScheduleMode::ProjectFanout, None) => Ok(list_boards(conn)?
            .into_iter()
            .map(|board| Some((board.id, board.name)))
            .collect()),
        (ScheduleMode::Event | ScheduleMode::WorkspaceDigest, _) => Ok(vec![None]),
    }
}

/// Record one `emitted` run of a fired slot, on `target` (a project) or on none.
fn insert_emitted_run(
    conn: &Connection,
    schedule: &Schedule,
    run_id: ScheduleRunId,
    target: Option<(BoardId, String)>,
    slot: i64,
    seq: EventSeq,
    now: i64,
) -> CoreResult<ScheduleRun> {
    let (board_id, board) = target.unzip();
    conn.execute(
        "INSERT INTO schedule_runs (id, schedule_id, board_id, tick_slot_ms, event_seq,
                                    status, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, 'emitted', ?6)",
        params![
            run_id.as_str(),
            schedule.id.as_str(),
            board_id.as_ref().map(BoardId::as_str),
            slot,
            to_i64(seq.get(), "event seq")?,
            now
        ],
    )?;
    Ok(ScheduleRun {
        id: run_id,
        schedule_id: schedule.id.clone(),
        board_id,
        board,
        tick_slot_ms: slot,
        event_seq: seq,
        status: "emitted".to_owned(),
        error: None,
        mutations_applied: 0,
        output: None,
        created_at_ms: now,
    })
}

/// Whether `slot` already has runs: without a project when `global`, else per project. Each
/// lookup matches one partial unique index exactly.
fn slot_fired(conn: &Connection, schedule: &Schedule, slot: i64, global: bool) -> CoreResult<bool> {
    let sql = if global {
        "SELECT 1 FROM schedule_runs
         WHERE schedule_id = ?1 AND tick_slot_ms = ?2 AND board_id IS NULL LIMIT 1"
    } else {
        "SELECT 1 FROM schedule_runs
         WHERE schedule_id = ?1 AND tick_slot_ms = ?2 AND board_id IS NOT NULL LIMIT 1"
    };
    let fired: Option<i64> = conn
        .query_row(sql, params![schedule.id.as_str(), slot], |row| row.get(0))
        .optional()?;
    Ok(fired.is_some())
}

/// Fire one due schedule. Returns one tick per new run: none when the slot already fired,
/// one for event and digest schedules, and one per project for a fan-out schedule.
fn tick_one(
    conn: &Connection,
    env: &TxEnv<'_>,
    schedule: &Schedule,
) -> CoreResult<Vec<DueScheduleTick>> {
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
            return Ok(Vec::new());
        }
    };
    // A slot that fired before has no successor to wait for: keep it as the (disabled)
    // schedule's last due time.
    let (next, no_successor) = match next {
        Ok(next) => (next, None),
        Err(error) => (slot, Some(error)),
    };
    let targets = run_targets(conn, schedule)?;
    if slot_fired(conn, schedule, slot, targets.iter().all(Option::is_none))? {
        conn.execute(
            "UPDATE schedules SET next_run_at_ms = ?2 WHERE id = ?1",
            params![schedule.id.as_str(), next],
        )?;
        if let Some(error) = &no_successor {
            disable_without_successor(conn, env, schedule, error)?;
        }
        return Ok(Vec::new());
    }
    let run_ids = targets
        .iter()
        .map(|_| ScheduleRunId::new(env.ids.next_ulid()))
        .collect::<Result<Vec<_>, _>>()?;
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
            causal_id: run_ids.first().map(ScheduleRunId::as_str),
            payload: json!({
                "schedule_id": schedule.id,
                "run_id": run_ids.first(),
                "run_ids": run_ids,
                "name": schedule.name,
                "board": schedule.board,
                "mode": schedule.mode,
                "tick_slot_ms": slot,
                "spec": schedule.spec,
                "script_name": schedule.script_name,
                "script_revision": schedule.script_revision,
                "boards": targets
                    .iter()
                    .filter_map(|target| target.as_ref().map(|(_, name)| name))
                    .collect::<Vec<_>>(),
            }),
        },
    )?;
    let runs = run_ids
        .into_iter()
        .zip(targets)
        .map(|(run_id, target)| insert_emitted_run(conn, schedule, run_id, target, slot, seq, now))
        .collect::<CoreResult<Vec<_>>>()?;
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
    if let Some(error) = &no_successor {
        disable_without_successor(conn, env, schedule, error)?;
    }
    let schedule = reload_schedule(conn, &schedule.id)?;
    let event = event_by_seq(conn, seq)?;
    Ok(runs
        .into_iter()
        .map(|run| DueScheduleTick {
            schedule: schedule.clone(),
            run,
            event: event.clone(),
        })
        .collect())
}

/// Disable a schedule whose due slot fired but whose next run time cannot be computed.
fn disable_without_successor(
    conn: &Connection,
    env: &TxEnv<'_>,
    schedule: &Schedule,
    error: &CoreError,
) -> CoreResult<()> {
    let schedule = reload_schedule(conn, &schedule.id)?;
    disable_schedule(conn, env, &schedule, &format!("no next run time: {error}"))
}

/// The runnable script a schedule pins. A workspace schedule (`board_id` of `None`) may only
/// pin a workspace script.
fn schedule_script(
    conn: &Connection,
    board_id: Option<&BoardId>,
    name: &str,
    revision: Option<u32>,
) -> CoreResult<ScriptDetail> {
    let detail = script_detail(conn, board_id, name, revision)?;
    if detail.package.kind != ScriptKind::Runnable {
        return Err(CoreError::invalid(format!(
            "`{name}` is a library; schedules run runnable scripts"
        )));
    }
    if board_id.is_none() && detail.package.board_id.is_some() {
        return Err(CoreError::invalid(format!(
            "`{name}` is project-local; a workspace schedule runs a workspace script"
        )));
    }
    Ok(detail)
}

/// The mode an `add_schedule` request asks for, checked against its scope and script.
fn checked_mode(input: &AddSchedule) -> CoreResult<ScheduleMode> {
    match (input.script_name.is_some(), input.mode) {
        (false, None | Some(ScheduleMode::Event)) => Ok(ScheduleMode::Event),
        (false, Some(_)) => Err(CoreError::invalid(
            "only a schedule with a script (`--script`) can fan out or build a digest",
        )),
        (true, Some(ScheduleMode::Event)) => Err(CoreError::invalid(
            "a schedule with a script runs it as a project fan-out or a workspace digest",
        )),
        (true, None | Some(ScheduleMode::ProjectFanout)) => Ok(ScheduleMode::ProjectFanout),
        (true, Some(ScheduleMode::WorkspaceDigest)) if input.board.is_some() => {
            Err(CoreError::invalid(
                "a workspace digest reads every project; add it without a board (`--all`)",
            ))
        }
        (true, Some(ScheduleMode::WorkspaceDigest)) => Ok(ScheduleMode::WorkspaceDigest),
    }
}

impl BoardStore {
    /// Approve a schedule. It may pin a runnable script (the latest revision when
    /// unspecified) by revision ID and digest. A project schedule runs the script on its
    /// project; a workspace schedule (`board: None`) pins a workspace script and either fans
    /// out over every project or builds one read-only workspace digest. Without a script, a
    /// schedule only emits `schedule.tick`. The first tick is due strictly after now. Emits
    /// `schedule.added`.
    ///
    /// With `pending_approval`, the schedule is stored `pending` and paused until an
    /// operator resumes it with [`BoardStore::set_schedule_enabled`].
    ///
    /// # Errors
    /// Returns [`CoreError::InvalidInput`] for a bad name, spec, mode, or time zone, a
    /// project-local script on a workspace schedule, or a library script;
    /// [`CoreError::NotFound`] for an unknown board, script, or revision; and
    /// [`CoreError::AlreadyExists`] when a live schedule in the same scope already uses the
    /// name.
    pub fn add_schedule(
        &mut self,
        ctx: &WriteContext,
        input: &AddSchedule,
    ) -> CoreResult<Schedule> {
        validate_name("schedule", &input.name)?;
        let spec = checked_spec(input)?;
        let mode = checked_mode(input)?;
        if let Some(script) = &input.script_name {
            if script.trim().is_empty() {
                return Err(CoreError::invalid("the script name must not be empty"));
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
            let script = input
                .script_name
                .as_deref()
                .map(|name| schedule_script(tx, board_id, name, input.script_revision))
                .transpose()?;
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
            let approval = if input.pending_approval {
                APPROVAL_PENDING
            } else {
                APPROVAL_APPROVED
            };
            tx.execute(
                "INSERT INTO schedules (id, board_id, name, spec_kind, every_secs, cron_expr,
                                        timezone, schedule_mode, script_name, script_revision,
                                        script_revision_id, script_digest, enabled,
                                        approval_status, next_run_at_ms, approved_by,
                                        created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                         ?17)",
                params![
                    id.as_str(),
                    board_id.map(BoardId::as_str),
                    input.name,
                    spec_kind,
                    every_secs,
                    cron_expr,
                    timezone,
                    mode.as_str(),
                    script.as_ref().map(|s| s.package.address()),
                    script.as_ref().map(|s| i64::from(s.revision.revision)),
                    script.as_ref().map(|s| s.revision.id.as_str()),
                    script.as_ref().map(|s| s.revision.digest.as_str()),
                    i64::from(!input.pending_approval),
                    approval,
                    next_run_at_ms,
                    env.actor,
                    env.now.utc_ms,
                ],
            )?;
            let schedule = reload_schedule(tx, &id)?;
            schedule_event(tx, env, "schedule.added", &schedule)?;
            Ok(schedule)
        })
    }

    /// Live schedules and their most recent runs (newest first, at most
    /// [`MAX_SCHEDULE_RUN_PAGE`]). A run output over [`MAX_LISTED_RUN_OUTPUT_BYTES`] is
    /// returned as a truncated preview.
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
            let recent_runs = query_raw_runs(
                conn,
                "(?1 OR s.board_id IS ?2) ORDER BY r.rowid DESC LIMIT ?3",
                params![include_all, scope, page(MAX_SCHEDULE_RUN_PAGE)],
            )?
            .into_iter()
            .map(|raw| compact_output(raw).and_then(run_from_raw))
            .collect::<CoreResult<Vec<_>>>()?;
            Ok(ScheduleList {
                schedules,
                recent_runs,
            })
        })
    }

    /// Pause (`enabled: false`) or resume a schedule. Resuming moves the next due time to
    /// the first slot strictly after now, so a long pause never fires a stale tick, and
    /// resets the failure count and circuit breaker reason. Both mark the schedule's
    /// unfinished runs `skipped`, so a resumed schedule never runs a stale slot. Emits `schedule.paused` or
    /// `schedule.resumed`; a schedule already in the requested state is returned unchanged.
    ///
    /// Resuming a `pending` schedule approves it (`approved_by` becomes the caller) and
    /// needs `allow_approval` (the daemon grants it to operators only).
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board or schedule and
    /// [`CoreError::PermissionDenied`] when approval is needed but not allowed.
    pub fn set_schedule_enabled(
        &mut self,
        ctx: &WriteContext,
        board: Option<&str>,
        name: &str,
        enabled: bool,
        allow_approval: bool,
    ) -> CoreResult<Schedule> {
        let input = json!({ "board": board, "name": name, "enabled": enabled });
        self.write(ctx, "set_schedule_enabled", &input, |tx, env| {
            let board_id = board
                .map(|name| board_by_name(tx, name))
                .transpose()?
                .map(|b| b.id);
            let schedule = named_schedule(tx, board_id.as_ref(), name)?;
            let pending = schedule.approval_status == APPROVAL_PENDING;
            if schedule.enabled == enabled && !pending {
                return Ok(schedule);
            }
            if enabled {
                if pending && !allow_approval {
                    return Err(CoreError::PermissionDenied(format!(
                        "schedule `{name}` is waiting for an operator's approval; only an \
                         operator can resume it"
                    )));
                }
                let next = first_run_after(&schedule.spec, env.now.utc_ms)?;
                tx.execute(
                    "UPDATE schedules SET enabled = 1, next_run_at_ms = ?2,
                                          approval_status = 'approved',
                                          approved_by = CASE WHEN approval_status = 'pending'
                                                             THEN ?3 ELSE approved_by END,
                                          consecutive_failures = 0, disabled_reason = NULL
                     WHERE id = ?1",
                    params![schedule.id.as_str(), next, env.actor],
                )?;
            } else if schedule.enabled {
                tx.execute(
                    "UPDATE schedules SET enabled = 0, disabled_reason = NULL WHERE id = ?1",
                    [schedule.id.as_str()],
                )?;
            } else {
                return Ok(schedule);
            }
            skip_pending_runs(tx, env, &schedule.id, SCHEDULE_PAUSED)?;
            let schedule = reload_schedule(tx, &schedule.id)?;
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
            skip_pending_runs(tx, env, &schedule.id, "schedule removed")?;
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
                ticks.extend(tick_one(tx, env, schedule)?);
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
                "r.status = 'emitted' AND s.script_revision_id IS NOT NULL AND s.enabled = 1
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

    /// Record the outcome of a schedule run's pinned script (`succeeded`, `failed`, or
    /// `skipped`) and its JSON `output`, if any. Failed runs appear as `schedule_failed`
    /// attention items until a later run succeeds, and a slot with a failed run counts
    /// towards the circuit breaker once all its runs finished. A run whose schedule was
    /// paused, disabled, or removed meanwhile is recorded as `skipped`. Emits
    /// `schedule.ran`.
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
        output: Option<&Value>,
    ) -> CoreResult<ScheduleRun> {
        self.system_write(|tx, env| {
            finish_run_in_tx(tx, env, run_id, status, error, mutations_applied, output)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_due_slot_survives_a_successor_that_cannot_be_computed() {
        let spec = ScheduleSpec::Every { seconds: 60 };
        let due = i64::MAX - 1_000;
        let (slot, next) = coalesce(&spec, due, i64::MAX - 500).unwrap();
        assert_eq!(slot, due);
        assert!(next.is_err());
    }
}
