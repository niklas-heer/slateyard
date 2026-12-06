//! `SQLite`-backed [`BoardStore`].

mod boards;
mod effects;
mod hooks;
mod latchrun;
mod leases;
mod migrations;
mod plan;
mod rows;
mod schedules;
mod scripts;
mod snapshot;
mod stats;
mod status;
mod threads;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::Serialize;
use serde::de::DeserializeOwned;
use slateyard_model::{Clock, ClockReading, EventSeq, IdSource, InstanceId};

use crate::error::{CoreError, CoreResult};
use crate::schemas::builtin_schemas;
use crate::types::{SYSTEM_ACTOR, WriteContext};
use rows::TxEnv;

pub use hooks::MAX_HOOK_RUN_PAGE;
pub use migrations::SCHEMA_VERSION;
pub use plan::MAX_PLAN_MUTATIONS;
pub use schedules::{
    MAX_LISTED_RUN_OUTPUT_BYTES, MAX_SCHEDULE_EVERY_SECS, MAX_SCHEDULE_RUN_PAGE, SCHEDULE_PAUSED,
};
pub use scripts::MAX_BUNDLE_SOURCE_BYTES;
pub use snapshot::ReadSnapshot;
pub use status::{DEFAULT_FLEET_EVENTS, DEFAULT_FLEET_THREADS, MAX_FLEET_THREADS};

/// Busy timeout applied to every connection.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Pages copied per step by [`BoardStore::backup_to`].
const BACKUP_PAGES_PER_STEP: i32 = 256;

/// The `SQLite` authority for boards, threads, cards, leases, events, and effect intents.
///
/// Mutations run in short `BEGIN IMMEDIATE` transactions and sample the injected clock only
/// after the write lock is held. Reads run in one deferred transaction so a result and its
/// event cursor come from the same snapshot.
pub struct BoardStore {
    conn: Connection,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdSource>,
}

impl std::fmt::Debug for BoardStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoardStore")
            .field("path", &self.conn.path())
            .finish_non_exhaustive()
    }
}

impl BoardStore {
    /// Open (or create) a board database file.
    ///
    /// Enables WAL, `synchronous = FULL`, foreign keys, and a 5 s busy timeout, applies
    /// pending migrations, ensures an instance identity exists, and seeds built-in schemas.
    ///
    /// # Errors
    /// Returns a storage error if the file cannot be opened or migrated.
    pub fn open(
        path: impl AsRef<Path>,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdSource>,
    ) -> CoreResult<Self> {
        Self::init(Connection::open(path)?, clock, ids)
    }

    /// Open a private in-memory database (useful for tests).
    ///
    /// # Errors
    /// Returns a storage error if initialization fails.
    pub fn open_in_memory(clock: Arc<dyn Clock>, ids: Arc<dyn IdSource>) -> CoreResult<Self> {
        Self::init(Connection::open_in_memory()?, clock, ids)
    }

    fn init(
        mut conn: Connection,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdSource>,
    ) -> CoreResult<Self> {
        conn.busy_timeout(BUSY_TIMEOUT)?;
        let _mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        migrations::migrate(&mut conn)?;
        let mut store = Self { conn, clock, ids };
        store.system_write(|tx, env| {
            let existing: Option<String> = tx
                .query_row(
                    "SELECT value FROM meta WHERE key = 'instance_id'",
                    [],
                    |row| row.get(0),
                )
                .optional()?;
            if existing.is_none() {
                let id = InstanceId::new(env.ids.next_ulid())?;
                tx.execute(
                    "INSERT INTO meta (key, value) VALUES ('instance_id', ?1)",
                    [id.as_str()],
                )?;
            }
            for schema in builtin_schemas()? {
                let document = serde_json::to_string(&schema.schema)?;
                tx.execute(
                    "INSERT OR IGNORE INTO card_schemas
                         (id, board_id, card_type, revision, schema_json, created_at_ms)
                     VALUES (?1, NULL, ?2, ?3, ?4, ?5)",
                    params![
                        schema.id.as_str(),
                        schema.card_type,
                        schema.revision,
                        document,
                        env.now.utc_ms,
                    ],
                )?;
                // Built-in revisions only ever gain optional, typed fields, so every payload
                // that passed an older copy still passes; refresh the stored copy in place.
                tx.execute(
                    "UPDATE card_schemas SET schema_json = ?2
                     WHERE id = ?1 AND board_id IS NULL AND schema_json != ?2",
                    params![schema.id.as_str(), document],
                )?;
            }
            Ok(())
        })?;
        Ok(store)
    }

    /// Current database instance identity (rotated after a backup restore).
    ///
    /// # Errors
    /// Returns a storage error if the identity cannot be read.
    pub fn instance_id(&self) -> CoreResult<InstanceId> {
        rows::instance_id(&self.conn)
    }

    /// Latest event sequence number (`0` when the log is empty).
    ///
    /// # Errors
    /// Returns a storage error if the cursor cannot be read.
    pub fn cursor(&self) -> CoreResult<EventSeq> {
        rows::current_cursor(&self.conn)
    }

    /// Sample the injected clock.
    #[must_use]
    pub fn now(&self) -> ClockReading {
        self.clock.now()
    }

    /// Write a consistent online backup of the database to `destination`.
    ///
    /// The destination file is created exclusively (mode `0600` on Unix), so a backup never
    /// overwrites another file and never races one created at the same path. The copy is
    /// then made safe to keep: lease proof tokens are scrubbed, saved idempotency receipts
    /// (which hold issued proofs) are dropped, and the copy is flagged so the first
    /// [`BoardStore::reconcile_on_startup`] on it rotates the instance identity. A partial
    /// copy is removed if any step fails.
    ///
    /// # Errors
    /// Returns [`CoreError::AlreadyExists`] if the destination exists, or a storage error.
    pub fn backup_to(&self, destination: impl AsRef<Path>) -> CoreResult<()> {
        let destination = destination.as_ref();
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        match options.open(destination) {
            Ok(file) => drop(file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(CoreError::AlreadyExists {
                    entity: "backup destination",
                    key: destination.display().to_string(),
                });
            }
            Err(error) => return Err(CoreError::Io(error)),
        }
        let result = self.write_backup(destination);
        if result.is_err() {
            for suffix in ["", "-journal", "-wal", "-shm"] {
                let mut path = destination.as_os_str().to_owned();
                path.push(suffix);
                // Best effort: the original error matters more than a failed cleanup.
                let _ = std::fs::remove_file(path);
            }
        }
        result
    }

    fn write_backup(&self, destination: &Path) -> CoreResult<()> {
        let mut target = Connection::open(destination)?;
        {
            let backup = rusqlite::backup::Backup::new(&self.conn, &mut target)?;
            backup.run_to_completion(BACKUP_PAGES_PER_STEP, Duration::ZERO, None)?;
        }
        // Overwrite freed space so scrubbed tokens and receipts do not linger in free pages.
        target.pragma_update(None, "secure_delete", "ON")?;
        let tx = target.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO meta (key, value) VALUES (?1, '1')
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [leases::NEEDS_RESTORE_ROTATION],
        )?;
        tx.execute("UPDATE lease_attempts SET token = ''", [])?;
        tx.execute("DELETE FROM request_receipts", [])?;
        tx.commit()?;
        target.close().map_err(|(_, error)| CoreError::from(error))
    }

    /// Run `body` inside a `BEGIN IMMEDIATE` transaction with idempotency receipts.
    ///
    /// If `ctx` carries a request ID that was already used by the same actor, the saved
    /// response is returned without running `body` (identical fingerprint) or the call fails
    /// with [`CoreError::RequestConflict`] (different fingerprint).
    fn write<T, I, F>(
        &mut self,
        ctx: &WriteContext,
        op: &'static str,
        input: &I,
        body: F,
    ) -> CoreResult<T>
    where
        T: Serialize + DeserializeOwned,
        I: Serialize,
        F: FnOnce(&Transaction<'_>, &TxEnv<'_>) -> CoreResult<T>,
    {
        let fingerprint = fingerprint(op, input)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(saved) = saved_receipt(&tx, ctx, &fingerprint)? {
            return Ok(saved);
        }
        let env = TxEnv {
            now: self.clock.now(),
            ids: self.ids.as_ref(),
            actor: ctx.actor(),
        };
        let output = body(&tx, &env)?;
        if let Some(request_id) = ctx.request_id() {
            tx.execute(
                "INSERT INTO request_receipts
                     (actor, request_id, operation, fingerprint, response_json, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    ctx.actor(),
                    request_id.as_str(),
                    op,
                    fingerprint,
                    serde_json::to_string(&output)?,
                    env.now.utc_ms,
                ],
            )?;
        }
        tx.commit()?;
        Ok(output)
    }

    /// The saved response of an earlier request with the same `(actor, request_id)`.
    ///
    /// Returns `None` when `ctx` has no request ID or the ID was never used, so the caller
    /// can check a receipt before doing expensive or non-repeatable work (such as running a
    /// script) whose result would then be committed through [`BoardStore::write`] with the
    /// same `op` and `input`.
    ///
    /// # Errors
    /// Returns [`CoreError::RequestConflict`] if the request ID was used for a different
    /// request, or a storage error.
    fn lookup_receipt<T, I>(
        &self,
        ctx: &WriteContext,
        op: &'static str,
        input: &I,
    ) -> CoreResult<Option<T>>
    where
        T: DeserializeOwned,
        I: Serialize,
    {
        if ctx.request_id().is_none() {
            return Ok(None);
        }
        let fingerprint = fingerprint(op, input)?;
        self.read(|conn, _| saved_receipt(conn, ctx, &fingerprint))
    }

    /// Run `body` inside a `BEGIN IMMEDIATE` transaction as the system actor.
    fn system_write<T, F>(&mut self, body: F) -> CoreResult<T>
    where
        F: FnOnce(&Transaction<'_>, &TxEnv<'_>) -> CoreResult<T>,
    {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let env = TxEnv {
            now: self.clock.now(),
            ids: self.ids.as_ref(),
            actor: SYSTEM_ACTOR,
        };
        let output = body(&tx, &env)?;
        tx.commit()?;
        Ok(output)
    }

    /// Run `body` in one deferred read transaction (a single WAL snapshot).
    fn read<T, F>(&self, body: F) -> CoreResult<T>
    where
        F: FnOnce(&Connection, &ClockReading) -> CoreResult<T>,
    {
        let tx = self.conn.unchecked_transaction()?;
        let now = self.clock.now();
        let output = body(&tx, &now)?;
        tx.commit()?;
        Ok(output)
    }
}

/// Idempotency fingerprint of one operation's request.
fn fingerprint<I: Serialize>(op: &str, input: &I) -> CoreResult<String> {
    Ok(format!("{op}:{}", serde_json::to_string(input)?))
}

/// The response saved for `ctx`'s request ID, if any.
///
/// # Errors
/// Returns [`CoreError::RequestConflict`] when the saved request has a different
/// fingerprint.
fn saved_receipt<T: DeserializeOwned>(
    conn: &Connection,
    ctx: &WriteContext,
    fingerprint: &str,
) -> CoreResult<Option<T>> {
    let Some(request_id) = ctx.request_id() else {
        return Ok(None);
    };
    let saved: Option<(String, String)> = conn
        .query_row(
            "SELECT fingerprint, response_json FROM request_receipts
             WHERE actor = ?1 AND request_id = ?2",
            params![ctx.actor(), request_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    match saved {
        None => Ok(None),
        Some((saved_fingerprint, _)) if saved_fingerprint != fingerprint => {
            Err(CoreError::RequestConflict {
                actor: ctx.actor().to_owned(),
                request_id: request_id.as_str().to_owned(),
            })
        }
        Some((_, response)) => Ok(Some(serde_json::from_str(&response)?)),
    }
}
