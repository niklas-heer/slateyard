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
