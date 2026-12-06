//! Read-only, pinned snapshots for script runs: one project, or the whole workspace.

use std::path::Path;

use rusqlite::{Connection, OpenFlags};
use slateyard_model::{
    Board, Card, CardSchema, ClockReading, EventSeq, FleetThread, Thread, ThreadNumber, ThreadState,
};

use super::BUSY_TIMEOUT;
use super::rows::{
    CardQuery, board_by_name, build_thread, current_cursor, list_boards, query_thread_cards,
    resolve_schema, thread_row,
};
use super::status::{DEFAULT_FLEET_THREADS, MAX_FLEET_THREADS, fleet_threads};
use super::threads::query_threads;
use crate::error::{CoreError, CoreResult};
use crate::types::ThreadFilter;

/// A dedicated read-only connection holding one open read transaction, so every read sees the
/// database exactly as it was at [`ReadSnapshot::cursor`].
///
/// A project snapshot answers thread and card reads for its project. A workspace snapshot
/// (a workspace digest) has no project: it only answers project and fleet thread reads.
///
/// Opening it never blocks the writer: the snapshot is a `SQLite` WAL read transaction, and
/// dropping it ends that transaction.
pub struct ReadSnapshot {
    conn: Connection,
    board: Option<Board>,
    cursor: EventSeq,
    now: ClockReading,
}

impl std::fmt::Debug for ReadSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadSnapshot")
            .field("board", &self.board.as_ref().map(|board| &board.name))
            .field("cursor", &self.cursor)
            .finish_non_exhaustive()
    }
}

impl ReadSnapshot {
    /// Open the database read-only, begin a deferred read transaction, and pin it with a
    /// first read of the event cursor. `now` is the civil and monotonic time the snapshot
    /// reports, which decides whether leases count as live. `board: None` opens a workspace
    /// snapshot.
    ///
    /// # Errors
    /// Returns a storage error if the database cannot be opened, and
    /// [`CoreError::NotFound`] for an unknown board.
    pub fn open(
        path: impl AsRef<Path>,
        board: Option<&str>,
        now: ClockReading,
    ) -> CoreResult<Self> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.pragma_update(None, "query_only", "ON")?;
        conn.execute_batch("BEGIN DEFERRED")?;
        // The first read starts the WAL snapshot; every later read sees the same state.
        let cursor = current_cursor(&conn)?;
        let board = board.map(|name| board_by_name(&conn, name)).transpose()?;
        Ok(Self {
            conn,
            board,
            cursor,
            now,
        })
    }

    /// Event cursor the snapshot is pinned at.
    #[must_use]
    pub const fn cursor(&self) -> EventSeq {
        self.cursor
    }

    /// Time the snapshot reports.
    #[must_use]
    pub const fn now(&self) -> &ClockReading {
        &self.now
    }

    /// Project the snapshot reads, or `None` for a workspace snapshot.
    #[must_use]
    pub const fn board(&self) -> Option<&Board> {
        self.board.as_ref()
    }

    fn project(&self) -> CoreResult<&Board> {
        self.board.as_ref().ok_or_else(|| {
            CoreError::invalid(
                "this run has no project; read threads across projects with \
                 slateyard.fleet_threads()",
            )
        })
    }

    /// Every registered project, oldest first.
    ///
    /// # Errors
    /// Returns a storage error.
    pub fn projects(&self) -> CoreResult<Vec<Board>> {
        list_boards(&self.conn)
    }

    /// Threads across every project, most recently updated first, optionally filtered by
    /// state. `limit` defaults to 200 and is clamped to `1..=1000`.
    ///
    /// # Errors
    /// Returns a storage error.
    pub fn fleet_threads(
        &self,
        state: Option<ThreadState>,
        limit: Option<u32>,
    ) -> CoreResult<Vec<FleetThread>> {
        let limit = i64::from(
            limit
                .unwrap_or(DEFAULT_FLEET_THREADS)
                .clamp(1, MAX_FLEET_THREADS),
        );
        fleet_threads(&self.conn, &self.now, state, None, limit)
    }

    /// One thread by number, or `None` if it does not exist.
    ///
    /// # Errors
    /// Returns a storage error.
    pub fn thread(&self, number: ThreadNumber) -> CoreResult<Option<Thread>> {
        match thread_row(&self.conn, &self.project()?.id, number) {
            Ok(row) => build_thread(&self.conn, &row, &self.now).map(Some),
            Err(CoreError::NotFound { .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Threads matching every filter, ordered by number.
    ///
    /// # Errors
    /// Returns a storage error.
    pub fn threads(&self, filter: &ThreadFilter) -> CoreResult<Vec<Thread>> {
        query_threads(&self.conn, &self.project()?.id, filter, &self.now)
    }

    /// Cards on a thread, oldest first unless `newest_first`, optionally filtered by type and
    /// truncated to `limit`.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown thread.
    pub fn cards(
        &self,
        number: ThreadNumber,
        card_type: Option<&str>,
        newest_first: bool,
        limit: Option<u32>,
    ) -> CoreResult<Vec<Card>> {
        let row = thread_row(&self.conn, &self.project()?.id, number)?;
        query_thread_cards(
            &self.conn,
            &row,
            &CardQuery {
                card_type,
                newest_first,
                limit,
            },
        )
    }

    /// The schema revision a card of `card_type` is validated against.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown card type.
    pub fn card_schema(&self, card_type: &str) -> CoreResult<CardSchema> {
        resolve_schema(&self.conn, &self.project()?.id, card_type)
    }
}
