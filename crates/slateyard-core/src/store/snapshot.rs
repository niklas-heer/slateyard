//! Read-only, pinned board snapshots for script runs.

use std::path::Path;

use rusqlite::{Connection, OpenFlags};
use slateyard_model::{Board, Card, CardSchema, ClockReading, EventSeq, Thread, ThreadNumber};

use super::BUSY_TIMEOUT;
use super::rows::{
    board_by_name, build_thread, current_cursor, resolve_schema, thread_cards, thread_row,
};
use super::threads::query_threads;
use crate::error::{CoreError, CoreResult};
use crate::types::ThreadFilter;

/// A dedicated read-only connection holding one open read transaction, so every read sees the
/// board exactly as it was at [`ReadSnapshot::cursor`].
///
/// Opening it never blocks the writer: the snapshot is a `SQLite` WAL read transaction, and
/// dropping it ends that transaction.
pub struct ReadSnapshot {
    conn: Connection,
    board: Board,
    cursor: EventSeq,
    now: ClockReading,
}

impl std::fmt::Debug for ReadSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadSnapshot")
            .field("board", &self.board.name)
            .field("cursor", &self.cursor)
            .finish_non_exhaustive()
    }
}

impl ReadSnapshot {
    /// Open the database read-only, begin a deferred read transaction, and pin it with a
    /// first read of the event cursor. `now` is the civil and monotonic time the snapshot
    /// reports, which decides whether leases count as live.
    ///
    /// # Errors
    /// Returns a storage error if the database cannot be opened, and
    /// [`CoreError::NotFound`] for an unknown board.
    pub fn open(path: impl AsRef<Path>, board: &str, now: ClockReading) -> CoreResult<Self> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.pragma_update(None, "query_only", "ON")?;
        conn.execute_batch("BEGIN DEFERRED")?;
        // The first read starts the WAL snapshot; every later read sees the same state.
        let cursor = current_cursor(&conn)?;
        let board = board_by_name(&conn, board)?;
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

    /// Board the snapshot reads.
    #[must_use]
    pub const fn board(&self) -> &Board {
        &self.board
    }

    /// One thread by number, or `None` if it does not exist.
    ///
    /// # Errors
    /// Returns a storage error.
    pub fn thread(&self, number: ThreadNumber) -> CoreResult<Option<Thread>> {
        match thread_row(&self.conn, &self.board.id, number) {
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
        query_threads(&self.conn, &self.board.id, filter, &self.now)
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
        let row = thread_row(&self.conn, &self.board.id, number)?;
        let mut cards: Vec<Card> = thread_cards(&self.conn, &row)?
            .into_iter()
            .filter(|card| card_type.is_none_or(|wanted| card.card_type == wanted))
            .collect();
        if newest_first {
            cards.reverse();
        }
        if let Some(limit) = limit {
            cards.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        }
        Ok(cards)
    }

    /// The schema revision a card of `card_type` is validated against.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown card type.
    pub fn card_schema(&self, card_type: &str) -> CoreResult<CardSchema> {
        resolve_schema(&self.conn, &self.board.id, card_type)
    }
}
