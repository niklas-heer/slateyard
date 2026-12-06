//! Idempotent, ordered schema migrations tracked with `PRAGMA user_version`.

use rusqlite::{Connection, TransactionBehavior};

use crate::error::{CoreError, CoreResult};

/// Ordered migration scripts. Index `n` upgrades `user_version` from `n` to `n + 1`.
const MIGRATIONS: &[&str] = &[
    r"
CREATE TABLE meta (
    key TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
) STRICT;

CREATE TABLE boards (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL UNIQUE,
    repo_root TEXT,
    git_common_dir TEXT,
    next_thread_number INTEGER NOT NULL DEFAULT 1,
    created_at_ms INTEGER NOT NULL
) STRICT;

CREATE TABLE card_schemas (
    id TEXT PRIMARY KEY NOT NULL,
    board_id TEXT REFERENCES boards(id),
    card_type TEXT NOT NULL,
    revision INTEGER NOT NULL,
    schema_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL
) STRICT;
CREATE UNIQUE INDEX card_schemas_revision
    ON card_schemas(ifnull(board_id, ''), card_type, revision);

CREATE TABLE channels (
    id TEXT PRIMARY KEY NOT NULL,
    board_id TEXT NOT NULL REFERENCES boards(id),
    name TEXT NOT NULL,
    default_schema_id TEXT REFERENCES card_schemas(id),
    created_at_ms INTEGER NOT NULL,
    UNIQUE (board_id, name)
) STRICT;

CREATE TABLE threads (
    id TEXT PRIMARY KEY NOT NULL,
    board_id TEXT NOT NULL REFERENCES boards(id),
    channel_id TEXT NOT NULL REFERENCES channels(id),
    number INTEGER NOT NULL CHECK (number > 0),
    title TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('open', 'done', 'cancelled')),
    last_epoch INTEGER NOT NULL DEFAULT 0 CHECK (last_epoch >= 0),
    current_attempt_id TEXT REFERENCES lease_attempts(attempt_id),
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    UNIQUE (board_id, number)
) STRICT;

CREATE TABLE labels (
    board_id TEXT NOT NULL REFERENCES boards(id),
    name TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (board_id, name)
) STRICT;

CREATE TABLE thread_labels (
    thread_id TEXT NOT NULL REFERENCES threads(id),
    label TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (thread_id, label)
) STRICT;

CREATE TABLE lease_attempts (
    attempt_id TEXT PRIMARY KEY NOT NULL,
    board_id TEXT NOT NULL REFERENCES boards(id),
    thread_id TEXT NOT NULL REFERENCES threads(id),
    actor TEXT NOT NULL,
    epoch INTEGER NOT NULL CHECK (epoch > 0),
    instance_id TEXT NOT NULL,
    token TEXT NOT NULL,
    clock_id TEXT NOT NULL,
    deadline_ns INTEGER NOT NULL,
    ttl_ms INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL,
    disposition TEXT NOT NULL
        CHECK (disposition IN ('active', 'released', 'completed', 'expired', 'invalidated')),
    runner TEXT NOT NULL CHECK (runner IN ('none', 'tmux')),
    worktree_json TEXT,
    session_json TEXT,
    from_attempt_id TEXT REFERENCES lease_attempts(attempt_id),
    created_at_ms INTEGER NOT NULL,
    closed_at_ms INTEGER,
    grant_revoked_at_ms INTEGER,
    UNIQUE (thread_id, epoch)
) STRICT;
CREATE INDEX lease_attempts_active ON lease_attempts(disposition) WHERE disposition = 'active';

CREATE TABLE grants (
    attempt_id TEXT PRIMARY KEY NOT NULL REFERENCES lease_attempts(attempt_id),
    thread_id TEXT NOT NULL REFERENCES threads(id),
    scope_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    revoked_at_ms INTEGER
) STRICT;

CREATE TABLE cards (
    id TEXT PRIMARY KEY NOT NULL,
    board_id TEXT NOT NULL REFERENCES boards(id),
    thread_id TEXT NOT NULL REFERENCES threads(id),
    card_type TEXT NOT NULL,
    schema_id TEXT NOT NULL REFERENCES card_schemas(id),
    actor TEXT NOT NULL,
    attempt_id TEXT REFERENCES lease_attempts(attempt_id),
    data_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL
) STRICT;
CREATE INDEX cards_thread ON cards(thread_id);

CREATE TABLE card_revisions (
    card_id TEXT NOT NULL REFERENCES cards(id),
    revision INTEGER NOT NULL,
    actor TEXT NOT NULL,
    data_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (card_id, revision)
) STRICT;

CREATE TABLE events (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    event_version INTEGER NOT NULL,
    kind TEXT NOT NULL,
    board_id TEXT NOT NULL REFERENCES boards(id),
    channel_name TEXT,
    thread_number INTEGER,
    actor TEXT NOT NULL,
    entity_id TEXT NOT NULL,
    causal_id TEXT,
    payload_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL
) STRICT;

CREATE TABLE request_receipts (
    actor TEXT NOT NULL,
    request_id TEXT NOT NULL,
    operation TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    response_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (actor, request_id)
) STRICT;

CREATE TABLE effect_intents (
    id TEXT PRIMARY KEY NOT NULL,
    board_id TEXT NOT NULL REFERENCES boards(id),
    thread_id TEXT NOT NULL REFERENCES threads(id),
    attempt_id TEXT NOT NULL REFERENCES lease_attempts(attempt_id),
    kind TEXT NOT NULL
        CHECK (kind IN ('worktree_provision', 'runner_start', 'runner_stop', 'worktree_cleanup')),
    status TEXT NOT NULL
        CHECK (status IN ('pending', 'admitted', 'succeeded', 'failed', 'unresolved')),
    payload_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
) STRICT;
CREATE INDEX effect_intents_open
    ON effect_intents(status) WHERE status IN ('pending', 'admitted', 'unresolved');
CREATE INDEX effect_intents_attempt ON effect_intents(attempt_id);
",
    r"
CREATE TABLE script_packages (
    id TEXT PRIMARY KEY NOT NULL,
    board_id TEXT NOT NULL REFERENCES boards(id),
    name TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('runnable', 'library')),
    latest_revision INTEGER NOT NULL DEFAULT 0 CHECK (latest_revision >= 0),
    created_at_ms INTEGER NOT NULL,
    UNIQUE (board_id, name)
) STRICT;

CREATE TABLE script_revisions (
    id TEXT PRIMARY KEY NOT NULL,
    script_id TEXT NOT NULL REFERENCES script_packages(id),
    revision INTEGER NOT NULL CHECK (revision > 0),
    kind TEXT NOT NULL CHECK (kind IN ('runnable', 'library')),
    digest TEXT NOT NULL,
    source TEXT NOT NULL,
    dependencies_json TEXT NOT NULL,
    author TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    UNIQUE (script_id, revision)
) STRICT;

CREATE TABLE hooks (
    id TEXT PRIMARY KEY NOT NULL,
    board_id TEXT NOT NULL REFERENCES boards(id),
    name TEXT NOT NULL,
    script_name TEXT NOT NULL,
    script_revision INTEGER NOT NULL CHECK (script_revision > 0),
    script_digest TEXT NOT NULL,
    event_kind TEXT NOT NULL,
    channel_filter TEXT,
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    approved_by TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    removed_at_ms INTEGER
) STRICT;
CREATE UNIQUE INDEX hooks_live_name ON hooks(board_id, name) WHERE removed_at_ms IS NULL;
CREATE INDEX hooks_trigger ON hooks(board_id, event_kind) WHERE removed_at_ms IS NULL;

CREATE TABLE hook_runs (
    id TEXT PRIMARY KEY NOT NULL,
    hook_id TEXT NOT NULL REFERENCES hooks(id),
    event_seq INTEGER NOT NULL REFERENCES events(seq),
    status TEXT NOT NULL CHECK (status IN ('succeeded', 'failed', 'skipped')),
    error TEXT,
    mutations_applied INTEGER NOT NULL DEFAULT 0 CHECK (mutations_applied >= 0),
    created_at_ms INTEGER NOT NULL,
    UNIQUE (hook_id, event_seq)
) STRICT;
CREATE INDEX hook_runs_failed ON hook_runs(status) WHERE status = 'failed';

ALTER TABLE events ADD COLUMN causal_depth INTEGER NOT NULL DEFAULT 0;
ALTER TABLE events ADD COLUMN causal_hooks TEXT;

INSERT INTO meta (key, value)
SELECT 'hook_cursor', CAST(ifnull(max(seq), 0) AS TEXT) FROM events;
",
    r"
ALTER TABLE hooks ADD COLUMN activated_at_seq INTEGER NOT NULL DEFAULT 0
    CHECK (activated_at_seq >= 0);

CREATE INDEX cards_thread_type ON cards(thread_id, card_type);
CREATE INDEX events_board_seq ON events(board_id, seq);

CREATE TABLE effect_intents_v3 (
    id TEXT PRIMARY KEY NOT NULL,
    board_id TEXT NOT NULL REFERENCES boards(id),
    thread_id TEXT NOT NULL REFERENCES threads(id),
    attempt_id TEXT NOT NULL REFERENCES lease_attempts(attempt_id),
    kind TEXT NOT NULL
        CHECK (kind IN ('worktree_provision', 'runner_start', 'runner_stop', 'worktree_cleanup',
                        'latchrun_exec')),
    status TEXT NOT NULL
        CHECK (status IN ('pending', 'admitted', 'succeeded', 'failed', 'unresolved')),
    payload_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
) STRICT;
INSERT INTO effect_intents_v3 SELECT id, board_id, thread_id, attempt_id, kind, status,
    payload_json, created_at_ms, updated_at_ms FROM effect_intents;
DROP TABLE effect_intents;
ALTER TABLE effect_intents_v3 RENAME TO effect_intents;
CREATE INDEX effect_intents_open
    ON effect_intents(status) WHERE status IN ('pending', 'admitted', 'unresolved');
CREATE INDEX effect_intents_attempt ON effect_intents(attempt_id);

CREATE TABLE latchrun_aliases (
    id TEXT PRIMARY KEY NOT NULL,
    board_id TEXT NOT NULL REFERENCES boards(id),
    name TEXT NOT NULL,
    session TEXT NOT NULL,
    argv_json TEXT NOT NULL,
    repo_common_dir TEXT,
    worktree_root_prefix TEXT,
    approved_by TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    UNIQUE (board_id, name)
) STRICT;
",
    // Allow the `t3` runner. `SQLite` cannot alter a CHECK constraint, so the table is
    // rebuilt; `migrate` turns foreign key enforcement off around it and checks every
    // reference before the commit.
    r"
CREATE TABLE lease_attempts_v4 (
    attempt_id TEXT PRIMARY KEY NOT NULL,
    board_id TEXT NOT NULL REFERENCES boards(id),
    thread_id TEXT NOT NULL REFERENCES threads(id),
    actor TEXT NOT NULL,
    epoch INTEGER NOT NULL CHECK (epoch > 0),
    instance_id TEXT NOT NULL,
    token TEXT NOT NULL,
    clock_id TEXT NOT NULL,
    deadline_ns INTEGER NOT NULL,
    ttl_ms INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL,
    disposition TEXT NOT NULL
        CHECK (disposition IN ('active', 'released', 'completed', 'expired', 'invalidated')),
    runner TEXT NOT NULL CHECK (runner IN ('none', 'tmux', 't3')),
    worktree_json TEXT,
    session_json TEXT,
    from_attempt_id TEXT REFERENCES lease_attempts(attempt_id),
    created_at_ms INTEGER NOT NULL,
    closed_at_ms INTEGER,
    grant_revoked_at_ms INTEGER,
    UNIQUE (thread_id, epoch)
) STRICT;
INSERT INTO lease_attempts_v4 SELECT attempt_id, board_id, thread_id, actor, epoch,
    instance_id, token, clock_id, deadline_ns, ttl_ms, expires_at_ms, disposition, runner,
    worktree_json, session_json, from_attempt_id, created_at_ms, closed_at_ms,
    grant_revoked_at_ms FROM lease_attempts;
DROP TABLE lease_attempts;
ALTER TABLE lease_attempts_v4 RENAME TO lease_attempts;
CREATE INDEX lease_attempts_active ON lease_attempts(disposition) WHERE disposition = 'active';
",
    // Board-scoped external keys. Only open threads must have unique keys, so a key can
    // name the thread of one cycle and be reused once that thread is done or cancelled.
    r"
ALTER TABLE threads ADD COLUMN external_key TEXT;
CREATE UNIQUE INDEX IF NOT EXISTS idx_threads_board_open_external_key
    ON threads(board_id, external_key)
    WHERE state = 'open' AND external_key IS NOT NULL;
",
    // Fleet-wide events and the built-in scheduler. `events.board_id` becomes nullable so a
    // schedule that belongs to no board can still emit `schedule.tick`. The rebuild keeps
    // every row and copies the AUTOINCREMENT high-water mark, so `seq` never goes back.
    r"
CREATE TABLE events_v6 (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    event_version INTEGER NOT NULL,
    kind TEXT NOT NULL,
    board_id TEXT REFERENCES boards(id),
    channel_name TEXT,
    thread_number INTEGER,
    actor TEXT NOT NULL,
    entity_id TEXT NOT NULL,
    causal_id TEXT,
    payload_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    causal_depth INTEGER NOT NULL DEFAULT 0,
    causal_hooks TEXT
) STRICT;
INSERT INTO events_v6 (seq, event_version, kind, board_id, channel_name, thread_number, actor,
    entity_id, causal_id, payload_json, created_at_ms, causal_depth, causal_hooks)
SELECT seq, event_version, kind, board_id, channel_name, thread_number, actor, entity_id,
    causal_id, payload_json, created_at_ms, causal_depth, causal_hooks FROM events;
DELETE FROM sqlite_sequence WHERE name = 'events_v6';
INSERT INTO sqlite_sequence (name, seq)
SELECT 'events_v6', max(ifnull((SELECT seq FROM sqlite_sequence WHERE name = 'events'), 0),
                        ifnull((SELECT max(seq) FROM events_v6), 0));
DROP TABLE events;
ALTER TABLE events_v6 RENAME TO events;
CREATE INDEX events_board_seq ON events(board_id, seq);

CREATE TABLE schedules (
    id TEXT PRIMARY KEY NOT NULL,
    board_id TEXT REFERENCES boards(id),
    name TEXT NOT NULL,
    spec_kind TEXT NOT NULL CHECK (spec_kind IN ('every', 'cron')),
    every_secs INTEGER CHECK (every_secs IS NULL OR every_secs > 0),
    cron_expr TEXT,
    timezone TEXT NOT NULL DEFAULT 'UTC',
    script_name TEXT,
    script_revision INTEGER CHECK (script_revision IS NULL OR script_revision > 0),
    script_digest TEXT,
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    next_run_at_ms INTEGER NOT NULL,
    last_tick_at_ms INTEGER,
    last_run_status TEXT
        CHECK (last_run_status IS NULL OR last_run_status IN ('emitted', 'succeeded', 'failed')),
    last_error TEXT,
    approved_by TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    removed_at_ms INTEGER
) STRICT;
CREATE UNIQUE INDEX schedules_live_name
    ON schedules(ifnull(board_id, ''), name) WHERE removed_at_ms IS NULL;
CREATE INDEX schedules_due
    ON schedules(next_run_at_ms) WHERE enabled = 1 AND removed_at_ms IS NULL;

CREATE TABLE schedule_runs (
    id TEXT PRIMARY KEY NOT NULL,
    schedule_id TEXT NOT NULL REFERENCES schedules(id),
    tick_slot_ms INTEGER NOT NULL,
    event_seq INTEGER NOT NULL REFERENCES events(seq),
    status TEXT NOT NULL CHECK (status IN ('emitted', 'succeeded', 'failed')),
    error TEXT,
    mutations_applied INTEGER NOT NULL DEFAULT 0 CHECK (mutations_applied >= 0),
    created_at_ms INTEGER NOT NULL,
    UNIQUE (schedule_id, tick_slot_ms)
) STRICT;
CREATE INDEX schedule_runs_failed ON schedule_runs(status) WHERE status = 'failed';
",
    // Workspace-shared scripts, hooks, and schedules. A NULL `board_id` now means
    // "workspace": shared packages, hooks that listen on every project, and fleet schedules
    // that run a workspace script. Hooks and schedules pin the exact revision row; the
    // packages that existed before stay project-local, so the scripts they pinned are now
    // addressed as `local:<name>`. Approval and circuit breaker state start out approved and
    // healthy. Each table is rebuilt because `SQLite` cannot relax NOT NULL or add
    // constraints in place.
    r"
CREATE TABLE script_packages_v7 (
    id TEXT PRIMARY KEY NOT NULL,
    board_id TEXT REFERENCES boards(id),
    name TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('runnable', 'library')),
    latest_revision INTEGER NOT NULL DEFAULT 0 CHECK (latest_revision >= 0),
    created_at_ms INTEGER NOT NULL
) STRICT;
INSERT INTO script_packages_v7 (id, board_id, name, kind, latest_revision, created_at_ms)
SELECT id, board_id, name, kind, latest_revision, created_at_ms FROM script_packages;
DROP TABLE script_packages;
ALTER TABLE script_packages_v7 RENAME TO script_packages;
CREATE UNIQUE INDEX script_packages_workspace_name
    ON script_packages(name) WHERE board_id IS NULL;
CREATE UNIQUE INDEX script_packages_board_name
    ON script_packages(board_id, name) WHERE board_id IS NOT NULL;

CREATE TABLE hooks_v7 (
    id TEXT PRIMARY KEY NOT NULL,
    board_id TEXT REFERENCES boards(id),
    name TEXT NOT NULL,
    board_filter_json TEXT,
    script_name TEXT NOT NULL,
    script_revision INTEGER NOT NULL CHECK (script_revision > 0),
    script_revision_id TEXT NOT NULL REFERENCES script_revisions(id),
    script_digest TEXT NOT NULL,
    event_kind TEXT NOT NULL,
    channel_filter TEXT,
    card_type_filter TEXT,
    label_filter TEXT,
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    approval_status TEXT NOT NULL DEFAULT 'approved'
        CHECK (approval_status IN ('approved', 'pending')),
    consecutive_failures INTEGER NOT NULL DEFAULT 0 CHECK (consecutive_failures >= 0),
    disabled_reason TEXT,
    approved_by TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    removed_at_ms INTEGER,
    activated_at_seq INTEGER NOT NULL DEFAULT 0 CHECK (activated_at_seq >= 0)
) STRICT;
INSERT INTO hooks_v7 (id, board_id, name, script_name, script_revision, script_revision_id,
    script_digest, event_kind, channel_filter, enabled, approved_by, created_at_ms,
    removed_at_ms, activated_at_seq)
SELECT h.id, h.board_id, h.name, 'local:' || h.script_name, h.script_revision, r.id,
    h.script_digest, h.event_kind, h.channel_filter, h.enabled, h.approved_by,
    h.created_at_ms, h.removed_at_ms, h.activated_at_seq
FROM hooks h
LEFT JOIN script_packages p ON p.board_id = h.board_id AND p.name = h.script_name
LEFT JOIN script_revisions r ON r.script_id = p.id AND r.revision = h.script_revision;
DROP TABLE hooks;
ALTER TABLE hooks_v7 RENAME TO hooks;
CREATE UNIQUE INDEX hooks_live_workspace_name
    ON hooks(name) WHERE board_id IS NULL AND removed_at_ms IS NULL;
CREATE UNIQUE INDEX hooks_live_board_name
    ON hooks(board_id, name) WHERE board_id IS NOT NULL AND removed_at_ms IS NULL;
CREATE INDEX hooks_trigger ON hooks(event_kind, board_id) WHERE removed_at_ms IS NULL;
CREATE INDEX hooks_pending ON hooks(approval_status)
    WHERE approval_status = 'pending' AND removed_at_ms IS NULL;

CREATE TABLE schedules_v7 (
    id TEXT PRIMARY KEY NOT NULL,
    board_id TEXT REFERENCES boards(id),
    name TEXT NOT NULL,
    spec_kind TEXT NOT NULL CHECK (spec_kind IN ('every', 'cron')),
    every_secs INTEGER CHECK (every_secs IS NULL OR every_secs > 0),
    cron_expr TEXT,
    timezone TEXT NOT NULL DEFAULT 'UTC',
    schedule_mode TEXT NOT NULL DEFAULT 'event'
        CHECK (schedule_mode IN ('event', 'project_fanout', 'workspace_digest')),
    script_name TEXT,
    script_revision INTEGER CHECK (script_revision IS NULL OR script_revision > 0),
    script_revision_id TEXT REFERENCES script_revisions(id),
    script_digest TEXT,
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    approval_status TEXT NOT NULL DEFAULT 'approved'
        CHECK (approval_status IN ('approved', 'pending')),
    consecutive_failures INTEGER NOT NULL DEFAULT 0 CHECK (consecutive_failures >= 0),
    disabled_reason TEXT,
    next_run_at_ms INTEGER NOT NULL,
    last_tick_at_ms INTEGER,
    last_run_status TEXT
        CHECK (last_run_status IS NULL OR last_run_status IN ('emitted', 'succeeded', 'failed')),
    last_error TEXT,
    approved_by TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    removed_at_ms INTEGER,
    CHECK ((script_name IS NULL) = (script_revision_id IS NULL))
) STRICT;
INSERT INTO schedules_v7 (id, board_id, name, spec_kind, every_secs, cron_expr, timezone,
    schedule_mode, script_name, script_revision, script_revision_id, script_digest, enabled,
    next_run_at_ms, last_tick_at_ms, last_run_status, last_error, approved_by, created_at_ms,
    removed_at_ms)
SELECT s.id, s.board_id, s.name, s.spec_kind, s.every_secs, s.cron_expr, s.timezone,
    CASE WHEN s.script_name IS NULL THEN 'event' ELSE 'project_fanout' END,
    CASE WHEN s.script_name IS NULL THEN NULL ELSE 'local:' || s.script_name END,
    s.script_revision, r.id, s.script_digest, s.enabled, s.next_run_at_ms, s.last_tick_at_ms,
    s.last_run_status, s.last_error, s.approved_by, s.created_at_ms, s.removed_at_ms
FROM schedules s
LEFT JOIN script_packages p ON p.board_id = s.board_id AND p.name = s.script_name
LEFT JOIN script_revisions r ON r.script_id = p.id AND r.revision = s.script_revision;
DROP TABLE schedules;
ALTER TABLE schedules_v7 RENAME TO schedules;
CREATE UNIQUE INDEX schedules_live_name
    ON schedules(ifnull(board_id, ''), name) WHERE removed_at_ms IS NULL;
CREATE INDEX schedules_due
    ON schedules(next_run_at_ms) WHERE enabled = 1 AND removed_at_ms IS NULL;

CREATE TABLE schedule_runs_v7 (
    id TEXT PRIMARY KEY NOT NULL,
    schedule_id TEXT NOT NULL REFERENCES schedules(id),
    board_id TEXT REFERENCES boards(id),
    tick_slot_ms INTEGER NOT NULL,
    event_seq INTEGER NOT NULL REFERENCES events(seq),
    status TEXT NOT NULL CHECK (status IN ('emitted', 'succeeded', 'failed')),
    error TEXT,
    mutations_applied INTEGER NOT NULL DEFAULT 0 CHECK (mutations_applied >= 0),
    output_json TEXT,
    created_at_ms INTEGER NOT NULL
) STRICT;
INSERT INTO schedule_runs_v7 (id, schedule_id, board_id, tick_slot_ms, event_seq, status, error,
    mutations_applied, created_at_ms)
SELECT r.id, r.schedule_id,
    CASE WHEN s.script_name IS NULL THEN NULL ELSE s.board_id END,
    r.tick_slot_ms, r.event_seq, r.status, r.error, r.mutations_applied, r.created_at_ms
FROM schedule_runs r JOIN schedules s ON s.id = r.schedule_id;
DROP TABLE schedule_runs;
ALTER TABLE schedule_runs_v7 RENAME TO schedule_runs;
CREATE INDEX schedule_runs_failed ON schedule_runs(status) WHERE status = 'failed';
CREATE UNIQUE INDEX schedule_runs_slot_global
    ON schedule_runs(schedule_id, tick_slot_ms) WHERE board_id IS NULL;
CREATE UNIQUE INDEX schedule_runs_slot_board
    ON schedule_runs(schedule_id, tick_slot_ms, board_id) WHERE board_id IS NOT NULL;
",
    // A schedule run can be `skipped`: its schedule was paused or disabled while the run was
    // pending or running, so it neither commits nor counts as a failure. `SQLite` cannot
    // widen a CHECK constraint in place, so the table is rebuilt.
    r"
CREATE TABLE schedule_runs_v8 (
    id TEXT PRIMARY KEY NOT NULL,
    schedule_id TEXT NOT NULL REFERENCES schedules(id),
    board_id TEXT REFERENCES boards(id),
    tick_slot_ms INTEGER NOT NULL,
    event_seq INTEGER NOT NULL REFERENCES events(seq),
    status TEXT NOT NULL CHECK (status IN ('emitted', 'succeeded', 'failed', 'skipped')),
    error TEXT,
    mutations_applied INTEGER NOT NULL DEFAULT 0 CHECK (mutations_applied >= 0),
    output_json TEXT,
    created_at_ms INTEGER NOT NULL
) STRICT;
INSERT INTO schedule_runs_v8 (id, schedule_id, board_id, tick_slot_ms, event_seq, status, error,
    mutations_applied, output_json, created_at_ms)
SELECT id, schedule_id, board_id, tick_slot_ms, event_seq, status, error, mutations_applied,
    output_json, created_at_ms
FROM schedule_runs;
DROP TABLE schedule_runs;
ALTER TABLE schedule_runs_v8 RENAME TO schedule_runs;
CREATE INDEX schedule_runs_failed ON schedule_runs(status) WHERE status = 'failed';
CREATE INDEX schedule_runs_slot_status ON schedule_runs(schedule_id, tick_slot_ms, status);
CREATE UNIQUE INDEX schedule_runs_slot_global
    ON schedule_runs(schedule_id, tick_slot_ms) WHERE board_id IS NULL;
CREATE UNIQUE INDEX schedule_runs_slot_board
    ON schedule_runs(schedule_id, tick_slot_ms, board_id) WHERE board_id IS NOT NULL;
",
];

/// Number of migrations shipped with this build.
pub const SCHEMA_VERSION: usize = MIGRATIONS.len();

/// Apply every pending migration, each in its own `BEGIN IMMEDIATE` transaction.
///
/// Foreign key enforcement is switched off while migrating, as `SQLite` requires for table
/// rebuilds, and every transaction verifies all references with `foreign_key_check` before
/// it commits. The connection's previous setting is restored afterwards.
pub fn migrate(conn: &mut Connection) -> CoreResult<()> {
    let enforced: i64 = conn.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
    if enforced == 0 {
        return migrate_pending(conn);
    }
    conn.pragma_update(None, "foreign_keys", "OFF")?;
    let result = migrate_pending(conn);
    let restored = conn.pragma_update(None, "foreign_keys", "ON");
    result?;
    restored?;
    Ok(())
}

fn migrate_pending(conn: &mut Connection) -> CoreResult<()> {
    loop {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        let current = usize::try_from(current)
            .map_err(|_| CoreError::internal("negative database user_version"))?;
        if current > SCHEMA_VERSION {
            return Err(CoreError::internal(format!(
                "database schema version {current} is newer than this build ({SCHEMA_VERSION})"
            )));
        }
        let Some(script) = MIGRATIONS.get(current) else {
            return Ok(());
        };
        tx.execute_batch(script)?;
        let broken = tx
            .prepare("PRAGMA foreign_key_check")?
            .query([])?
            .next()?
            .is_some();
        if broken {
            return Err(CoreError::internal(format!(
                "schema migration {current} left dangling foreign keys"
            )));
        }
        let next = current
            .checked_add(1)
            .ok_or_else(|| CoreError::internal("schema version overflow"))?;
        tx.pragma_update(
            None,
            "user_version",
            i64::try_from(next).unwrap_or(i64::MAX),
        )?;
        tx.commit()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_one_databases_upgrade_and_keep_their_events() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(MIGRATIONS[0]).unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        conn.execute_batch(
            "INSERT INTO boards (id, name, created_at_ms) VALUES ('b', 'app', 1);
             INSERT INTO events (event_version, kind, board_id, actor, entity_id, payload_json,
                                 created_at_ms)
             VALUES (1, 'board.created', 'b', 'ada', 'b', '{}', 1),
                    (1, 'thread.opened', 'b', 'ada', 't', '{}', 2);",
        )
        .unwrap();

        migrate(&mut conn).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, i64::try_from(SCHEMA_VERSION).unwrap());
        // Hooks only ever see events written after the upgrade.
        let cursor: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'hook_cursor'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cursor, "2");
        let depth: i64 = conn
            .query_row("SELECT causal_depth FROM events WHERE seq = 2", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(depth, 0);
        // Migrating again is a no-op.
        migrate(&mut conn).unwrap();
    }

    #[test]
    fn version_three_databases_accept_the_t3_runner_and_keep_their_attempts() {
        let mut conn = Connection::open_in_memory().unwrap();
        for script in &MIGRATIONS[..3] {
            conn.execute_batch(script).unwrap();
        }
        conn.pragma_update(None, "user_version", 3).unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        conn.execute_batch(
            "INSERT INTO boards (id, name, created_at_ms) VALUES ('b', 'app', 1);
             INSERT INTO card_schemas (id, card_type, revision, schema_json, created_at_ms)
             VALUES ('s', 'note', 1, '{}', 1);
             INSERT INTO channels (id, board_id, name, created_at_ms)
             VALUES ('c', 'b', 'general', 1);
             INSERT INTO threads (id, board_id, channel_id, number, title, state, last_epoch,
                                  created_at_ms, updated_at_ms)
             VALUES ('t', 'b', 'c', 1, 'demo', 'open', 1, 1, 1);
             INSERT INTO lease_attempts (attempt_id, board_id, thread_id, actor, epoch,
                 instance_id, token, clock_id, deadline_ns, ttl_ms, expires_at_ms,
                 disposition, runner, created_at_ms)
             VALUES ('a1', 'b', 't', 'ada', 1, 'i', 'tok', 'clk', 1, 1, 1, 'active', 'tmux', 1);
             UPDATE threads SET current_attempt_id = 'a1' WHERE id = 't';
             INSERT INTO grants (attempt_id, thread_id, scope_json, created_at_ms)
             VALUES ('a1', 't', '{}', 1);",
        )
        .unwrap();

        migrate(&mut conn).unwrap();
        let enforced: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .unwrap();
        assert_eq!(enforced, 1, "foreign key enforcement is restored");
        let runner: String = conn
            .query_row(
                "SELECT runner FROM lease_attempts WHERE attempt_id = 'a1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(runner, "tmux");
        conn.execute_batch(
            "INSERT INTO lease_attempts (attempt_id, board_id, thread_id, actor, epoch,
                 instance_id, token, clock_id, deadline_ns, ttl_ms, expires_at_ms,
                 disposition, runner, from_attempt_id, created_at_ms)
             VALUES ('a2', 'b', 't', 'ada', 2, 'i', 'tok', 'clk', 1, 1, 1, 'active', 't3',
                     'a1', 1);",
        )
        .unwrap();
        // References into the rebuilt table are still enforced.
        assert!(
            conn.execute_batch(
                "INSERT INTO grants (attempt_id, thread_id, scope_json, created_at_ms)
                 VALUES ('missing', 't', '{}', 1);"
            )
            .is_err()
        );
        assert!(
            conn.execute_batch(
                "INSERT INTO lease_attempts (attempt_id, board_id, thread_id, actor, epoch,
                     instance_id, token, clock_id, deadline_ns, ttl_ms, expires_at_ms,
                     disposition, runner, created_at_ms)
                 VALUES ('a3', 'b', 't', 'ada', 3, 'i', 'tok', 'clk', 1, 1, 1, 'active',
                         'bogus', 1);"
            )
            .is_err()
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn version_five_databases_gain_fleet_events_and_schedules() {
        let mut conn = Connection::open_in_memory().unwrap();
        for script in &MIGRATIONS[..5] {
            conn.execute_batch(script).unwrap();
        }
        conn.pragma_update(None, "user_version", 5).unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        conn.execute_batch(
            "INSERT INTO boards (id, name, created_at_ms) VALUES ('b', 'app', 1);
             INSERT INTO events (event_version, kind, board_id, actor, entity_id, payload_json,
                                 created_at_ms)
             VALUES (1, 'board.created', 'b', 'ada', 'b', '{}', 1),
                    (1, 'thread.opened', 'b', 'ada', 't', '{}', 2),
                    (1, 'card.posted', 'b', 'ada', 'c', '{}', 3);
             UPDATE events SET causal_depth = 1, causal_hooks = '[\"h\"]' WHERE seq = 2;
             INSERT INTO script_packages (id, board_id, name, kind, latest_revision,
                                          created_at_ms)
             VALUES ('p', 'b', 'tidy', 'runnable', 1, 1);
             INSERT INTO script_revisions (id, script_id, revision, kind, digest, source,
                                           dependencies_json, author, created_at_ms)
             VALUES ('rv', 'p', 1, 'runnable', 'd', '', '[]', 'ada', 1);
             INSERT INTO hooks (id, board_id, name, script_name, script_revision, script_digest,
                                event_kind, approved_by, created_at_ms)
             VALUES ('h', 'b', 'tidy', 'tidy', 1, 'd', 'thread.opened', 'ada', 1);
             INSERT INTO hook_runs (id, hook_id, event_seq, status, created_at_ms)
             VALUES ('r', 'h', 2, 'succeeded', 2);
             DELETE FROM events WHERE seq = 3;",
        )
        .unwrap();

        migrate(&mut conn).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, i64::try_from(SCHEMA_VERSION).unwrap());
        let enforced: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .unwrap();
        assert_eq!(enforced, 1, "foreign key enforcement is restored");
        // Existing events keep their sequence numbers and causal columns.
        let kept: Vec<(i64, String, i64, Option<String>)> = conn
            .prepare("SELECT seq, kind, causal_depth, causal_hooks FROM events ORDER BY seq")
            .unwrap()
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            kept,
            [
                (1, "board.created".to_owned(), 0, None),
                (2, "thread.opened".to_owned(), 1, Some("[\"h\"]".to_owned())),
            ]
        );
        // Hook runs still reference their events.
        assert!(
            conn.prepare("PRAGMA foreign_key_check")
                .unwrap()
                .query([])
                .unwrap()
                .next()
                .unwrap()
                .is_none()
        );
        assert!(
            conn.execute_batch(
                "INSERT INTO hook_runs (id, hook_id, event_seq, status, created_at_ms)
                 VALUES ('r2', 'h', 99, 'failed', 3);"
            )
            .is_err(),
            "hook runs must reference an existing event"
        );
        // The sequence never reuses the number of the deleted newest event.
        conn.execute_batch(
            "INSERT INTO events (event_version, kind, actor, entity_id, payload_json,
                                 created_at_ms)
             VALUES (1, 'schedule.tick', 'slateyard', 's', '{}', 4);",
        )
        .unwrap();
        let (seq, board): (i64, Option<String>) = conn
            .query_row(
                "SELECT seq, board_id FROM events WHERE kind = 'schedule.tick'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((seq, board), (4, None), "fleet events have no board");
        let index: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name = 'events_board_seq'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(index, 1);

        // Schedules: unique live names per scope, including the fleet scope.
        let schedule = |id: &str, board: Option<&str>, name: &str| {
            conn.execute(
                "INSERT INTO schedules (id, board_id, name, spec_kind, every_secs,
                                        next_run_at_ms, approved_by, created_at_ms)
                 VALUES (?1, ?2, ?3, 'every', 60, 0, 'ada', 1)",
                rusqlite::params![id, board, name],
            )
        };
        schedule("s1", Some("b"), "nightly").unwrap();
        schedule("s2", None, "nightly").unwrap();
        assert!(schedule("s3", Some("b"), "nightly").is_err());
        assert!(schedule("s4", None, "nightly").is_err());
        assert!(schedule("s5", Some("missing"), "other").is_err());
        conn.execute_batch("UPDATE schedules SET removed_at_ms = 5 WHERE id = 's2'")
            .unwrap();
        schedule("s6", None, "nightly").unwrap();
        assert!(
            conn.execute_batch(
                "INSERT INTO schedules (id, name, spec_kind, every_secs, next_run_at_ms,
                                        approved_by, created_at_ms)
                 VALUES ('s7', 'zero', 'every', 0, 0, 'ada', 1);"
            )
            .is_err()
        );
        assert!(
            conn.execute_batch(
                "INSERT INTO schedules (id, name, spec_kind, next_run_at_ms, approved_by,
                                        created_at_ms)
                 VALUES ('s8', 'bogus', 'hourly', 0, 'ada', 1);"
            )
            .is_err()
        );
        // Schedule runs: one per slot, valid statuses, and real events.
        let run = |id: &str, slot: i64, seq: i64, status: &str| {
            conn.execute(
                "INSERT INTO schedule_runs (id, schedule_id, tick_slot_ms, event_seq, status,
                                            created_at_ms)
                 VALUES (?1, 's1', ?2, ?3, ?4, 1)",
                rusqlite::params![id, slot, seq, status],
            )
        };
        run("r1", 60, 4, "emitted").unwrap();
        assert!(run("r2", 60, 4, "emitted").is_err(), "duplicate slot");
        assert!(run("r3", 120, 4, "running").is_err(), "unknown status");
        assert!(run("r4", 180, 999, "emitted").is_err(), "missing event");
        migrate(&mut conn).unwrap();
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn version_six_databases_gain_workspace_scripts_approval_and_fanout_runs() {
        let mut conn = Connection::open_in_memory().unwrap();
        for script in &MIGRATIONS[..6] {
            conn.execute_batch(script).unwrap();
        }
        conn.pragma_update(None, "user_version", 6).unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        conn.execute_batch(
            "INSERT INTO boards (id, name, created_at_ms) VALUES ('b', 'app', 1);
             INSERT INTO events (event_version, kind, board_id, actor, entity_id, payload_json,
                                 created_at_ms)
             VALUES (1, 'board.created', 'b', 'ada', 'b', '{}', 1),
                    (1, 'schedule.tick', 'b', 'ada', 's', '{}', 2);
             INSERT INTO script_packages (id, board_id, name, kind, latest_revision,
                                          created_at_ms)
             VALUES ('p', 'b', 'tidy', 'runnable', 2, 1);
             INSERT INTO script_revisions (id, script_id, revision, kind, digest, source,
                                           dependencies_json, author, created_at_ms)
             VALUES ('rv1', 'p', 1, 'runnable', 'd1', '', '[]', 'ada', 1),
                    ('rv2', 'p', 2, 'runnable', 'd2', '', '[]', 'ada', 1);
             INSERT INTO hooks (id, board_id, name, script_name, script_revision, script_digest,
                                event_kind, approved_by, created_at_ms, activated_at_seq)
             VALUES ('h', 'b', 'tidy', 'tidy', 1, 'd1', 'thread.opened', 'ada', 1, 1);
             INSERT INTO hook_runs (id, hook_id, event_seq, status, created_at_ms)
             VALUES ('hr', 'h', 2, 'failed', 2);
             INSERT INTO schedules (id, board_id, name, spec_kind, every_secs, script_name,
                                    script_revision, script_digest, next_run_at_ms,
                                    approved_by, created_at_ms)
             VALUES ('s1', 'b', 'sweep', 'every', 60, 'tidy', 2, 'd2', 0, 'ada', 1);
             INSERT INTO schedules (id, board_id, name, spec_kind, every_secs, next_run_at_ms,
                                    approved_by, created_at_ms)
             VALUES ('s2', NULL, 'pulse', 'every', 60, 0, 'ada', 1);
             INSERT INTO schedule_runs (id, schedule_id, tick_slot_ms, event_seq, status,
                                        created_at_ms)
             VALUES ('r1', 's1', 60, 2, 'failed', 2), ('r2', 's2', 60, 2, 'emitted', 2);",
        )
        .unwrap();

        migrate(&mut conn).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, i64::try_from(SCHEMA_VERSION).unwrap());
        let enforced: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .unwrap();
        assert_eq!(enforced, 1, "foreign key enforcement is restored");
        assert!(
            conn.prepare("PRAGMA foreign_key_check")
                .unwrap()
                .query([])
                .unwrap()
                .next()
                .unwrap()
                .is_none(),
            "every reference survives the table rebuilds"
        );
        // Existing packages stay project-local; hooks and schedules address them with
        // `local:` and pin the exact revision.
        let hook: (String, String, String, i64, i64) = conn
            .query_row(
                "SELECT script_name, script_revision_id, approval_status, consecutive_failures,
                        activated_at_seq
                 FROM hooks WHERE id = 'h'",
                [],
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
            .unwrap();
        assert_eq!(
            hook,
            (
                "local:tidy".to_owned(),
                "rv1".to_owned(),
                "approved".to_owned(),
                0,
                1
            )
        );
        let schedules: Vec<(String, String, Option<String>, Option<String>)> = conn
            .prepare(
                "SELECT id, schedule_mode, script_name, script_revision_id FROM schedules
                 ORDER BY id",
            )
            .unwrap()
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            schedules,
            [
                (
                    "s1".to_owned(),
                    "project_fanout".to_owned(),
                    Some("local:tidy".to_owned()),
                    Some("rv2".to_owned())
                ),
                ("s2".to_owned(), "event".to_owned(), None, None),
            ]
        );
        let runs: Vec<(String, Option<String>)> = conn
            .prepare("SELECT id, board_id FROM schedule_runs ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            runs,
            [
                ("r1".to_owned(), Some("b".to_owned())),
                ("r2".to_owned(), None)
            ]
        );

        // A workspace package may share a name with a project-local one; two workspace
        // packages may not.
        let package = |id: &str, board: Option<&str>| {
            conn.execute(
                "INSERT INTO script_packages (id, board_id, name, kind, created_at_ms)
                 VALUES (?1, ?2, 'tidy', 'runnable', 1)",
                rusqlite::params![id, board],
            )
        };
        package("w1", None).unwrap();
        assert!(package("w2", None).is_err(), "duplicate workspace name");
        assert!(package("w3", Some("b")).is_err(), "duplicate project name");
        // Fan-out runs: one per project and slot; global runs: one per slot.
        conn.execute_batch("INSERT INTO boards (id, name, created_at_ms) VALUES ('b2', 'web', 1);")
            .unwrap();
        let run = |id: &str, board: Option<&str>| {
            conn.execute(
                "INSERT INTO schedule_runs (id, schedule_id, board_id, tick_slot_ms, event_seq,
                                            status, created_at_ms)
                 VALUES (?1, 's1', ?2, 120, 2, 'emitted', 1)",
                rusqlite::params![id, board],
            )
        };
        run("f1", Some("b")).unwrap();
        run("f2", Some("b2")).unwrap();
        assert!(run("f3", Some("b")).is_err(), "duplicate project slot");
        run("g1", None).unwrap();
        assert!(run("g2", None).is_err(), "duplicate global slot");
        // A pinned script always names its exact revision.
        assert!(
            conn.execute_batch(
                "INSERT INTO schedules (id, name, spec_kind, every_secs, script_name,
                                        next_run_at_ms, approved_by, created_at_ms)
                 VALUES ('s3', 'broken', 'every', 60, 'tidy', 0, 'ada', 1);"
            )
            .is_err()
        );
        assert!(
            conn.execute_batch("UPDATE hooks SET approval_status = 'maybe' WHERE id = 'h';")
                .is_err()
        );
        migrate(&mut conn).unwrap();
    }

    #[test]
    fn version_seven_databases_accept_skipped_schedule_runs() {
        let mut conn = Connection::open_in_memory().unwrap();
        for script in &MIGRATIONS[..7] {
            conn.execute_batch(script).unwrap();
        }
        conn.pragma_update(None, "user_version", 7).unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        conn.execute_batch(
            "INSERT INTO boards (id, name, created_at_ms) VALUES ('b', 'app', 1);
             INSERT INTO events (event_version, kind, board_id, actor, entity_id, payload_json,
                                 created_at_ms)
             VALUES (1, 'schedule.tick', 'b', 'ada', 's', '{}', 2);
             INSERT INTO schedules (id, board_id, name, spec_kind, every_secs, next_run_at_ms,
                                    approved_by, created_at_ms)
             VALUES ('s1', 'b', 'pulse', 'every', 60, 0, 'ada', 1);
             INSERT INTO schedule_runs (id, schedule_id, board_id, tick_slot_ms, event_seq,
                                        status, output_json, created_at_ms)
             VALUES ('r1', 's1', 'b', 60, 1, 'failed', '{\"a\":1}', 2);",
        )
        .unwrap();
        migrate(&mut conn).unwrap();
        let kept: (String, Option<String>) = conn
            .query_row(
                "SELECT status, output_json FROM schedule_runs WHERE id = 'r1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(kept, ("failed".to_owned(), Some("{\"a\":1}".to_owned())));
        let run = |id: &str, slot: i64, board: Option<&str>, status: &str| {
            conn.execute(
                "INSERT INTO schedule_runs (id, schedule_id, board_id, tick_slot_ms, event_seq,
                                            status, created_at_ms)
                 VALUES (?1, 's1', ?2, ?3, 1, ?4, 1)",
                rusqlite::params![id, board, slot, status],
            )
        };
        run("r2", 120, Some("b"), "skipped").unwrap();
        assert!(
            run("r3", 120, Some("b"), "emitted").is_err(),
            "duplicate slot"
        );
        assert!(run("r4", 180, None, "running").is_err(), "unknown status");
        run("r5", 180, None, "emitted").unwrap();
        assert!(
            run("r6", 180, None, "emitted").is_err(),
            "duplicate global slot"
        );
        migrate(&mut conn).unwrap();
    }

    #[test]
    fn version_four_databases_gain_board_scoped_open_external_keys() {
        let mut conn = Connection::open_in_memory().unwrap();
        for script in &MIGRATIONS[..4] {
            conn.execute_batch(script).unwrap();
        }
        conn.pragma_update(None, "user_version", 4).unwrap();
        conn.execute_batch(
            "INSERT INTO boards (id, name, created_at_ms) VALUES ('b', 'app', 1), ('b2', 'web', 1);
             INSERT INTO channels (id, board_id, name, created_at_ms)
             VALUES ('c', 'b', 'general', 1), ('c2', 'b2', 'general', 1);
             INSERT INTO threads (id, board_id, channel_id, number, title, state, last_epoch,
                                  created_at_ms, updated_at_ms)
             VALUES ('t1', 'b', 'c', 1, 'old', 'open', 0, 1, 1);",
        )
        .unwrap();

        migrate(&mut conn).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, i64::try_from(SCHEMA_VERSION).unwrap());
        let key: Option<String> = conn
            .query_row(
                "SELECT external_key FROM threads WHERE id = 't1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(key, None, "existing threads keep no key");

        let insert = |id: &str, board: &str, number: i64, state: &str| {
            let channel = if board == "b" { "c" } else { "c2" };
            conn.execute(
                "INSERT INTO threads (id, board_id, channel_id, number, title, external_key,
                                      state, last_epoch, created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, 'keyed', 'weekly', ?5, 0, 1, 1)",
                rusqlite::params![id, board, channel, number, state],
            )
        };
        insert("t2", "b", 2, "done").unwrap();
        insert("t3", "b", 3, "open").unwrap();
        assert!(
            insert("t4", "b", 4, "open").is_err(),
            "two open threads on one board share a key"
        );
        insert("t5", "b", 5, "cancelled").unwrap();
        insert("t6", "b2", 1, "open").unwrap();
        // Unkeyed open threads never collide.
        conn.execute_batch(
            "INSERT INTO threads (id, board_id, channel_id, number, title, state, last_epoch,
                                  created_at_ms, updated_at_ms)
             VALUES ('t7', 'b', 'c', 7, 'plain', 'open', 0, 1, 1);",
        )
        .unwrap();
        migrate(&mut conn).unwrap();
    }
}
