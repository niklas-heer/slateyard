//! Workspace statistics for dashboards and `slateyard stats`.

use std::collections::BTreeMap;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use rusqlite::{Connection, params};
use slateyard_model::{
    ActorStats, DEFAULT_STATS_DAYS, DailyActivity, MAX_STATS_ACTORS, MAX_STATS_DAYS,
    MAX_STATS_SCRIPTS, NamedCount, ProjectStats, ScriptStats, StatsTotals, WorkspaceStats,
};

use super::BoardStore;
use super::rows::to_u64;
use crate::error::{CoreError, CoreResult};
use crate::types::SYSTEM_ACTOR;

/// Milliseconds in a UTC day.
const DAY_MS: i64 = 86_400_000;

/// SQL condition: `column` (a board id) belongs to a project named in the JSON array `?1`,
/// or `?1` is NULL (the whole workspace).
fn in_scope(column: &str) -> String {
    format!(
        "(?1 IS NULL OR {column} IN (SELECT id FROM boards
             WHERE name IN (SELECT value FROM json_each(?1))))"
    )
}

/// Like [`in_scope`], but workspace rows (`column IS NULL`) apply to every project too.
fn in_scope_or_workspace(column: &str) -> String {
    format!("({column} IS NULL OR {})", in_scope(column))
}

/// The board a hook run belongs to: the hook's project, else the triggering event's.
const HOOK_RUN_BOARD: &str = "ifnull(h.board_id, e.board_id)";

/// The board a schedule run belongs to: the run's project, else the schedule's.
const SCHEDULE_RUN_BOARD: &str = "ifnull(r.board_id, s.board_id)";

impl BoardStore {
    /// Statistics of the projects named in `boards` (every project when empty), read in one
    /// snapshot.
    ///
    /// `days` (clamped to `1..=90`, `0` meaning the default 14) sets how many UTC days,
    /// today included, the zero-filled daily activity covers; every other count covers the
    /// whole history. Unknown project names select nothing. With a project selection, hook
    /// runs count for the project whose event triggered them (a workspace hook's run counts
    /// for the project it ran on), schedule runs for the project they ran against
    /// (workspace digests belong to no project and drop out), and active hooks, active
    /// schedules, and published scripts include the workspace's own, which apply to every
    /// project.
    ///
    /// # Errors
    /// Returns a storage error.
    pub fn workspace_stats(&self, boards: &[String], days: u32) -> CoreResult<WorkspaceStats> {
        let days = if days == 0 { DEFAULT_STATS_DAYS } else { days }.clamp(1, MAX_STATS_DAYS);
        let scope = (!boards.is_empty())
            .then(|| serde_json::to_string(boards))
            .transpose()?;
        self.read(|conn, now| {
            let scope = scope.as_deref();
            let mut totals = StatsTotals::default();
            let projects = project_stats(conn, scope, &mut totals)?;
            automation_totals(conn, scope, &mut totals)?;
            Ok(WorkspaceStats {
                days,
                totals,
                projects,
                actors: actor_stats(conn, scope)?,
                card_types: card_types(conn, scope)?,
                daily: daily_activity(conn, scope, now.utc_ms, days)?,
                top_scripts: top_scripts(conn, scope)?,
            })
        })
    }
}

fn count(value: i64) -> CoreResult<u64> {
    to_u64(value, "statistics count")
}

/// `(name, count)` rows of a grouped query whose only parameter is the scope.
fn named_counts(
    conn: &Connection,
    sql: &str,
    scope: Option<&str>,
) -> CoreResult<Vec<(String, u64)>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt
        .query_map([scope], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(|(name, value)| Ok((name, count(value)?)))
        .collect()
}

/// `(board, group, count)` rows of a grouped query whose only parameter is the scope.
fn board_group_counts(
    conn: &Connection,
    sql: &str,
    scope: Option<&str>,
) -> CoreResult<Vec<(String, String, u64)>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt
        .query_map([scope], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(|(board, group, value)| Ok((board, group, count(value)?)))
        .collect()
}

/// One row per selected project, most recently active first (then by name), adding the
/// thread, card, and lease counts to `totals`.
fn project_stats(
    conn: &Connection,
    scope: Option<&str>,
    totals: &mut StatsTotals,
) -> CoreResult<Vec<ProjectStats>> {
    let mut rows: BTreeMap<String, ProjectStats> = BTreeMap::new();
    let mut names = conn.prepare(&format!(
        "SELECT name FROM boards WHERE {} ORDER BY name",
        in_scope("id")
    ))?;
    for name in names.query_map([scope], |row| row.get::<_, String>(0))? {
        let name = name?;
        rows.insert(
            name.clone(),
            ProjectStats {
                board: name,
                ..ProjectStats::default()
            },
        );
    }

    let thread_counts = board_group_counts(
        conn,
        &format!(
            "SELECT b.name, t.state, count(*) FROM threads t JOIN boards b ON b.id = t.board_id
             WHERE {} GROUP BY b.name, t.state",
            in_scope("t.board_id")
        ),
        scope,
    )?;
    for (board, state, value) in thread_counts {
        let Some(row) = rows.get_mut(&board) else {
            continue;
        };
        let (project, total) = match state.as_str() {
            "open" => (&mut row.threads_open, &mut totals.threads_open),
            "done" => (&mut row.threads_done, &mut totals.threads_done),
            "cancelled" => (&mut row.threads_cancelled, &mut totals.threads_cancelled),
            _ => continue,
        };
        *project = project.saturating_add(value);
        *total = total.saturating_add(value);
    }

    let card_counts = named_counts(
        conn,
        &format!(
            "SELECT b.name, count(*) FROM cards c JOIN boards b ON b.id = c.board_id
             WHERE {} GROUP BY b.name",
            in_scope("c.board_id")
        ),
        scope,
    )?;
    for (board, value) in card_counts {
        if let Some(row) = rows.get_mut(&board) {
            row.cards_total = row.cards_total.saturating_add(value);
            totals.cards_total = totals.cards_total.saturating_add(value);
        }
    }

    let lease_counts = board_group_counts(
        conn,
        &format!(
            "SELECT b.name, l.disposition, count(*) FROM lease_attempts l
             JOIN boards b ON b.id = l.board_id
             WHERE {} GROUP BY b.name, l.disposition",
            in_scope("l.board_id")
        ),
        scope,
    )?;
    for (board, disposition, value) in lease_counts {
        let Some(row) = rows.get_mut(&board) else {
            continue;
        };
        let (project, total) = match disposition.as_str() {
            "active" => (Some(&mut row.leases_active), &mut totals.leases_active),
            "completed" => (
                Some(&mut row.leases_completed),
                &mut totals.leases_completed,
            ),
            "expired" => (Some(&mut row.leases_expired), &mut totals.leases_expired),
            "released" => (None, &mut totals.leases_released),
            "invalidated" => (None, &mut totals.leases_invalidated),
            _ => continue,
        };
        if let Some(project) = project {
            *project = project.saturating_add(value);
        }
        *total = total.saturating_add(value);
    }

    record_last_activity(conn, scope, &mut rows)?;
    let mut projects: Vec<ProjectStats> = rows.into_values().collect();
    projects.sort_by(|left, right| {
        right
            .last_activity_ms
            .cmp(&left.last_activity_ms)
            .then_with(|| left.board.cmp(&right.board))
    });
    Ok(projects)
}

/// Set each project's newest event time.
fn record_last_activity(
    conn: &Connection,
    scope: Option<&str>,
    rows: &mut BTreeMap<String, ProjectStats>,
) -> CoreResult<()> {
    let mut activity = conn.prepare(&format!(
        "SELECT b.name, max(e.created_at_ms) FROM events e JOIN boards b ON b.id = e.board_id
         WHERE {} GROUP BY b.name",
        in_scope("e.board_id")
    ))?;
    let last_activity = activity
        .query_map([scope], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (board, at) in last_activity {
        if let Some(row) = rows.get_mut(&board) {
            row.last_activity_ms = at;
        }
    }

    Ok(())
}

/// Hook and schedule run outcomes, committed mutations, published scripts, and live
/// automations, added to `totals`.
fn automation_totals(
    conn: &Connection,
    scope: Option<&str>,
    totals: &mut StatsTotals,
) -> CoreResult<()> {
    let mut hook_runs = conn.prepare(&format!(
        "SELECT r.status, count(*), ifnull(sum(r.mutations_applied), 0)
         FROM hook_runs r
         JOIN hooks h ON h.id = r.hook_id
         JOIN events e ON e.seq = r.event_seq
         WHERE {} GROUP BY r.status",
        in_scope(HOOK_RUN_BOARD)
    ))?;
    let hook_counts = hook_runs
        .query_map([scope], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (status, value, mutations) in hook_counts {
        let value = count(value)?;
        totals.automation_mutations_applied = totals
            .automation_mutations_applied
            .saturating_add(count(mutations)?);
        let slot = match status.as_str() {
            "succeeded" => &mut totals.hook_runs_succeeded,
            "failed" => &mut totals.hook_runs_failed,
            "skipped" => &mut totals.hook_runs_skipped,
            _ => continue,
        };
        *slot = slot.saturating_add(value);
    }

    let mut schedule_runs = conn.prepare(&format!(
        "SELECT r.status, count(*), ifnull(sum(r.mutations_applied), 0)
         FROM schedule_runs r
         JOIN schedules s ON s.id = r.schedule_id
         WHERE {} GROUP BY r.status",
        in_scope(SCHEDULE_RUN_BOARD)
    ))?;
    let schedule_counts = schedule_runs
        .query_map([scope], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (status, value, mutations) in schedule_counts {
        let value = count(value)?;
        totals.automation_mutations_applied = totals
            .automation_mutations_applied
            .saturating_add(count(mutations)?);
        let slot = match status.as_str() {
            "succeeded" => &mut totals.schedule_runs_succeeded,
            "failed" => &mut totals.schedule_runs_failed,
            "skipped" => &mut totals.schedule_runs_skipped,
            _ => continue,
        };
        *slot = slot.saturating_add(value);
    }

    let scripts: i64 = conn.query_row(
        &format!(
            "SELECT count(*) FROM script_revisions v
             JOIN script_packages p ON p.id = v.script_id
             WHERE v.author != ?2 AND {}",
            in_scope_or_workspace("p.board_id")
        ),
        params![scope, SYSTEM_ACTOR],
        |row| row.get(0),
    )?;
    totals.scripts_published = count(scripts)?;

    let hooks: i64 = conn.query_row(
        &format!(
            "SELECT count(*) FROM hooks
             WHERE removed_at_ms IS NULL AND enabled = 1 AND approval_status = 'approved'
               AND {}",
            in_scope_or_workspace("board_id")
        ),
        [scope],
        |row| row.get(0),
    )?;
    totals.hooks_active = count(hooks)?;

    let schedules: i64 = conn.query_row(
        &format!(
            "SELECT count(*) FROM schedules
             WHERE removed_at_ms IS NULL AND enabled = 1 AND approval_status = 'approved'
               AND {}",
            in_scope_or_workspace("board_id")
        ),
        [scope],
        |row| row.get(0),
    )?;
    totals.schedules_active = count(schedules)?;
    Ok(())
}

/// The most active actors (not the daemon itself), by completed leases plus posted cards,
/// then by name.
fn actor_stats(conn: &Connection, scope: Option<&str>) -> CoreResult<Vec<ActorStats>> {
    let mut actors: BTreeMap<String, ActorStats> = BTreeMap::new();
    let mut cards = conn.prepare(&format!(
        "SELECT c.actor, count(*) FROM cards c WHERE c.actor != ?2 AND {} GROUP BY c.actor",
        in_scope("c.board_id")
    ))?;
    let card_counts = cards
        .query_map(params![scope, SYSTEM_ACTOR], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (actor, value) in card_counts {
        actors
            .entry(actor.clone())
            .or_insert_with(|| ActorStats {
                actor,
                ..ActorStats::default()
            })
            .cards_posted = count(value)?;
    }

    // Whole seconds of average claim-to-close time over the closed leases.
    let mut leases = conn.prepare(&format!(
        "SELECT l.actor, count(*),
                sum(l.disposition = 'completed'), sum(l.disposition = 'expired'),
                CAST(avg(CASE WHEN l.closed_at_ms IS NOT NULL
                              THEN max(l.closed_at_ms - l.created_at_ms, 0) END) / 1000
                     AS INTEGER)
         FROM lease_attempts l WHERE l.actor != ?2 AND {} GROUP BY l.actor",
        in_scope("l.board_id")
    ))?;
    let lease_counts = leases
        .query_map(params![scope, SYSTEM_ACTOR], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, Option<i64>>(4)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (actor, claimed, completed, expired, avg_secs) in lease_counts {
        let row = actors.entry(actor.clone()).or_insert_with(|| ActorStats {
            actor,
            ..ActorStats::default()
        });
        row.leases_claimed = count(claimed)?;
        row.leases_completed = count(completed)?;
        row.leases_expired = count(expired)?;
        row.avg_lease_secs = avg_secs.map(count).transpose()?;
    }

    let mut ranked: Vec<ActorStats> = actors.into_values().collect();
    ranked.sort_by(|left, right| {
        let rank = |row: &ActorStats| row.leases_completed.saturating_add(row.cards_posted);
        rank(right)
            .cmp(&rank(left))
            .then_with(|| left.actor.cmp(&right.actor))
    });
    ranked.truncate(MAX_STATS_ACTORS);
    Ok(ranked)
}

/// Cards per card type, most used first, ties by name.
fn card_types(conn: &Connection, scope: Option<&str>) -> CoreResult<Vec<NamedCount>> {
    Ok(named_counts(
        conn,
        &format!(
            "SELECT c.card_type, count(*) FROM cards c WHERE {}
             GROUP BY c.card_type ORDER BY count(*) DESC, c.card_type",
            in_scope("c.board_id")
        ),
        scope,
    )?
    .into_iter()
    .map(|(name, count)| NamedCount { name, count })
    .collect())
}

/// UTC date (`YYYY-MM-DD`) of an epoch-millisecond instant.
fn utc_date(ms: i64) -> CoreResult<String> {
    let timestamp = Timestamp::from_millisecond(ms)
        .map_err(|error| CoreError::internal(format!("statistics date out of range: {error}")))?;
    Ok(timestamp.to_zoned(TimeZone::UTC).date().to_string())
}

/// Per-day counts keyed by UTC date for one query that selects `(date, count)` rows.
fn daily_counts(
    conn: &Connection,
    sql: &str,
    scope: Option<&str>,
    since_ms: i64,
) -> CoreResult<BTreeMap<String, u64>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt
        .query_map(params![scope, since_ms], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(|(date, value)| Ok((date, count(value)?)))
        .collect()
}

/// Zero-filled activity of the `days` UTC days ending today, oldest first.
fn daily_activity(
    conn: &Connection,
    scope: Option<&str>,
    now_ms: i64,
    days: u32,
) -> CoreResult<Vec<DailyActivity>> {
    let today_ms = now_ms.saturating_sub(now_ms.checked_rem_euclid(DAY_MS).unwrap_or(0));
    let span_ms = i64::from(days.saturating_sub(1)).saturating_mul(DAY_MS);
    let since_ms = today_ms.saturating_sub(span_ms);
    let day = |column: &str| format!("date({column} / 1000, 'unixepoch')");

    let threads = daily_counts(
        conn,
        &format!(
            "SELECT {}, count(*) FROM threads t WHERE t.created_at_ms >= ?2 AND {} GROUP BY 1",
            day("t.created_at_ms"),
            in_scope("t.board_id")
        ),
        scope,
        since_ms,
    )?;
    let cards = daily_counts(
        conn,
        &format!(
            "SELECT {}, count(*) FROM cards c WHERE c.created_at_ms >= ?2 AND {} GROUP BY 1",
            day("c.created_at_ms"),
            in_scope("c.board_id")
        ),
        scope,
        since_ms,
    )?;
    let completed = daily_counts(
        conn,
        &format!(
            "SELECT {}, count(*) FROM lease_attempts l
             WHERE l.disposition = 'completed' AND l.closed_at_ms >= ?2 AND {} GROUP BY 1",
            day("l.closed_at_ms"),
            in_scope("l.board_id")
        ),
        scope,
        since_ms,
    )?;
    let hook_runs = daily_counts(
        conn,
        &format!(
            "SELECT {}, count(*) FROM hook_runs r
             JOIN hooks h ON h.id = r.hook_id JOIN events e ON e.seq = r.event_seq
             WHERE r.status IN ('succeeded', 'failed') AND r.created_at_ms >= ?2 AND {}
             GROUP BY 1",
            day("r.created_at_ms"),
            in_scope(HOOK_RUN_BOARD)
        ),
        scope,
        since_ms,
    )?;
    let schedule_runs = daily_counts(
        conn,
        &format!(
            "SELECT {}, count(*) FROM schedule_runs r JOIN schedules s ON s.id = r.schedule_id
             WHERE r.status IN ('succeeded', 'failed') AND r.created_at_ms >= ?2 AND {}
             GROUP BY 1",
            day("r.created_at_ms"),
            in_scope(SCHEDULE_RUN_BOARD)
        ),
        scope,
        since_ms,
    )?;

    let lookup = |map: &BTreeMap<String, u64>, date: &str| map.get(date).copied().unwrap_or(0);
    let mut daily = Vec::new();
    for offset in 0..i64::from(days) {
        let date = utc_date(since_ms.saturating_add(offset.saturating_mul(DAY_MS)))?;
        daily.push(DailyActivity {
            threads_opened: lookup(&threads, &date),
            cards_posted: lookup(&cards, &date),
            leases_completed: lookup(&completed, &date),
            automation_runs: lookup(&hook_runs, &date)
                .saturating_add(lookup(&schedule_runs, &date)),
            date,
        });
    }
    Ok(daily)
}

/// Scripts hooks and schedules ran most (succeeded plus failed runs), then by name.
fn top_scripts(conn: &Connection, scope: Option<&str>) -> CoreResult<Vec<ScriptStats>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT script_name, sum(status = 'succeeded'), sum(status = 'failed'), sum(mutations)
         FROM (
             SELECT h.script_name AS script_name, r.status AS status,
                    r.mutations_applied AS mutations
             FROM hook_runs r
             JOIN hooks h ON h.id = r.hook_id
             JOIN events e ON e.seq = r.event_seq
             WHERE {}
             UNION ALL
             SELECT s.script_name, r.status, r.mutations_applied
             FROM schedule_runs r
             JOIN schedules s ON s.id = r.schedule_id
             WHERE s.script_name IS NOT NULL AND {}
         )
         GROUP BY script_name
         HAVING sum(status IN ('succeeded', 'failed')) > 0
         ORDER BY sum(status IN ('succeeded', 'failed')) DESC, script_name
         LIMIT ?2",
        in_scope(HOOK_RUN_BOARD),
        in_scope(SCHEDULE_RUN_BOARD)
    ))?;
    let limit = i64::try_from(MAX_STATS_SCRIPTS).unwrap_or(i64::MAX);
    let rows = stmt
        .query_map(params![scope, limit], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(|(script_name, succeeded, failed, mutations)| {
            Ok(ScriptStats {
                script_name,
                runs_succeeded: count(succeeded)?,
                runs_failed: count(failed)?,
                mutations_applied: count(mutations)?,
            })
        })
        .collect()
}
