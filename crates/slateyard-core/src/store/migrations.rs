//! Idempotent, ordered schema migrations tracked with `PRAGMA user_version`.

use rusqlite::{Connection, TransactionBehavior};

use crate::error::{CoreError, CoreResult};

/// Ordered migration scripts. Index `n` upgrades `user_version` from `n` to `n + 1`.
const MIGRATIONS: &[&str] = &[r"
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
"];

/// Number of migrations shipped with this build.
pub const SCHEMA_VERSION: usize = MIGRATIONS.len();

/// Apply every pending migration, each in its own `BEGIN IMMEDIATE` transaction.
pub fn migrate(conn: &mut Connection) -> CoreResult<()> {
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
