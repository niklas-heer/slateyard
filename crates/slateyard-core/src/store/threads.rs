//! Threads, labels, and cards.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::json;
use slateyard_model::{
    AttemptId, BoardId, Card, CardId, ClockReading, PROGRESS_CARD_TYPES, SchemaId, Thread,
    ThreadId, ThreadNumber, ThreadState, validate_external_key,
};

use super::BoardStore;
use super::boards::{validate_label, validate_name};
use super::leases::{expire_if_dead, renew_in_tx, verify_live_proof};
use super::rows::{
    NewEvent, THREAD_COLUMNS, THREAD_FROM, ThreadRow, TxEnv, board_by_name, build_thread,
    current_cursor, find_channel, insert_event, query_attempts, resolve_schema, thread_cards,
    thread_from_raw, thread_from_row, thread_row, to_u64,
};
use crate::error::{CoreError, CoreResult};
use crate::schemas::validate_payload;
use crate::types::{
    CancelThread, Cancelled, CardPosted, CreateThread, CreateThreadResult, LabelThread, PostCard,
    ReopenThread, ThreadDetail, ThreadFilter, ThreadList, WriteContext,
};

const MAX_TITLE_BYTES: usize = 512;

/// Trim a one-line text (a thread title or a cancel reason) and check it: 1–512 bytes
/// without control characters.
fn one_line<'a>(what: &str, text: &'a str) -> CoreResult<&'a str> {
    let text = text.trim();
    if text.is_empty() || text.len() > MAX_TITLE_BYTES || text.chars().any(char::is_control) {
        return Err(CoreError::invalid(format!(
            "{what} must be 1-{MAX_TITLE_BYTES} bytes without control characters"
        )));
    }
    Ok(text)
}

fn add_label(
    tx: &Transaction<'_>,
    env: &TxEnv<'_>,
    thread_id: &ThreadId,
    board_id: &str,
    label: &str,
) -> CoreResult<bool> {
    tx.execute(
        "INSERT OR IGNORE INTO labels (board_id, name, created_at_ms) VALUES (?1, ?2, ?3)",
        params![board_id, label, env.now.utc_ms],
    )?;
    let inserted = tx.execute(
        "INSERT OR IGNORE INTO thread_labels (thread_id, label, created_at_ms) VALUES (?1, ?2, ?3)",
        params![thread_id.as_str(), label, env.now.utc_ms],
    )?;
    Ok(inserted > 0)
}

/// Body of [`BoardStore::post_card`] inside the write transaction.
pub(super) fn post_in_tx(
    tx: &Transaction<'_>,
    env: &TxEnv<'_>,
    input: &PostCard,
    pinned: &SchemaId,
) -> CoreResult<CardPosted> {
    let board = board_by_name(tx, &input.board)?;
    let row = thread_row(tx, &board.id, input.thread)?;
    let current = resolve_schema(tx, &board.id, &input.card_type)?;
    if &current.id != pinned {
        return Err(CoreError::Busy(format!(
            "schema for card type `{}` changed while posting; retry",
            input.card_type
        )));
    }
    let renewal = input
        .proof
        .as_ref()
        .map(|proof| {
            if proof.actor != env.actor {
                return Err(CoreError::stale(
                    row.number,
                    "proof actor does not match the posting actor",
                ));
            }
            let attempt = verify_live_proof(tx, &row, proof, &env.now)?;
            let renewed = renew_in_tx(tx, env, &row, &attempt, attempt.ttl_ms, "post_card")?;
            Ok((attempt.model.attempt_id, renewed.remaining_ms))
        })
        .transpose()?;
    let (attempt_id, remaining_ms) = renewal.unzip();
    let card = Card {
        id: CardId::new(env.ids.next_ulid())?,
        board_id: board.id.clone(),
        thread_id: row.id.clone(),
        thread_number: row.number,
        card_type: input.card_type.clone(),
        schema_id: current.id,
        actor: env.actor.to_owned(),
        attempt_id,
        data: input.data.clone(),
        created_at_ms: env.now.utc_ms,
    };
    let data_json = serde_json::to_string(&card.data)?;
    tx.execute(
        "INSERT INTO cards (id, board_id, thread_id, card_type, schema_id, actor, attempt_id,
                            data_json, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            card.id.as_str(),
            board.id.as_str(),
            row.id.as_str(),
            card.card_type,
            card.schema_id.as_str(),
            card.actor,
            card.attempt_id.as_ref().map(AttemptId::as_str),
            data_json,
            card.created_at_ms,
        ],
    )?;
    tx.execute(
        "INSERT INTO card_revisions (card_id, revision, actor, data_json, created_at_ms)
         VALUES (?1, 1, ?2, ?3, ?4)",
        params![card.id.as_str(), card.actor, data_json, card.created_at_ms],
    )?;
    tx.execute(
        "UPDATE threads SET updated_at_ms = ?2 WHERE id = ?1",
        params![row.id.as_str(), env.now.utc_ms],
    )?;
    insert_event(
        tx,
        &env.now,
        &NewEvent::thread(
            "card.posted",
            &row,
            env.actor,
            card.id.as_str(),
            json!({
                "card_id": card.id,
                "card_type": card.card_type,
                "schema_id": card.schema_id,
                "attempt_id": card.attempt_id,
            }),
        ),
    )?;
    Ok(CardPosted {
        card,
        renewed: remaining_ms.is_some(),
        remaining_ms,
    })
}

/// Threads on a board matching `filter`, ordered by number.
pub(super) fn query_threads(
    conn: &Connection,
    board_id: &BoardId,
    filter: &ThreadFilter,
    now: &ClockReading,
) -> CoreResult<Vec<Thread>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {THREAD_COLUMNS} FROM {THREAD_FROM}
         WHERE t.board_id = ?1
           AND (?2 IS NULL OR c.name = ?2)
           AND (?3 IS NULL OR t.state = ?3)
           AND (?4 IS NULL OR EXISTS (
                SELECT 1 FROM thread_labels l WHERE l.thread_id = t.id AND l.label = ?4))
           AND (?5 IS NULL OR t.external_key = ?5)
         ORDER BY t.number"
    ))?;
    let raws = stmt
        .query_map(
            params![
                board_id.as_str(),
                filter.channel,
                filter.state.map(ThreadState::as_str),
                filter.label,
                filter.external_key,
            ],
            thread_from_row,
        )?
        .collect::<Result<Vec<_>, _>>()?;
    raws.into_iter()
        .map(|raw| build_thread(conn, &thread_from_raw(raw)?, now))
        .collect()
}

/// Body of [`BoardStore::label_thread`] inside the write transaction.
pub(super) fn label_in_tx(
    tx: &Transaction<'_>,
    env: &TxEnv<'_>,
    input: &LabelThread,
) -> CoreResult<Thread> {
    let board = board_by_name(tx, &input.board)?;
    let row = thread_row(tx, &board.id, input.thread)?;
    let changed = if input.add {
        add_label(tx, env, &row.id, board.id.as_str(), &input.label)?
    } else {
        tx.execute(
            "DELETE FROM thread_labels WHERE thread_id = ?1 AND label = ?2",
            params![row.id.as_str(), input.label],
        )? > 0
    };
    if changed {
        tx.execute(
            "UPDATE threads SET updated_at_ms = ?2 WHERE id = ?1",
            params![row.id.as_str(), env.now.utc_ms],
        )?;
        insert_event(
            tx,
            &env.now,
            &NewEvent::thread(
                if input.add {
                    "thread.labeled"
                } else {
                    "thread.unlabeled"
                },
                &row,
                env.actor,
                row.id.as_str(),
                json!({ "label": input.label }),
            ),
        )?;
    }
    let row = thread_row(tx, &board.id, input.thread)?;
    build_thread(tx, &row, &env.now)
}

/// The open thread on `board_id` that carries `key`, if any.
fn open_thread_by_key(
    tx: &Transaction<'_>,
    board_id: &BoardId,
    key: &str,
) -> CoreResult<Option<ThreadRow>> {
    tx.query_row(
        &format!(
            "SELECT {THREAD_COLUMNS} FROM {THREAD_FROM}
             WHERE t.board_id = ?1 AND t.external_key = ?2 AND t.state = 'open'"
        ),
        params![board_id.as_str(), key],
        thread_from_row,
    )
    .optional()?
    .map(thread_from_raw)
    .transpose()
}

/// Set a thread's lifecycle state and return the updated thread.
fn set_state(
    tx: &Transaction<'_>,
    env: &TxEnv<'_>,
    row: &ThreadRow,
    state: ThreadState,
) -> CoreResult<Thread> {
    tx.execute(
        "UPDATE threads SET state = ?2, updated_at_ms = ?3 WHERE id = ?1",
        params![row.id.as_str(), state.as_str(), env.now.utc_ms],
    )?;
    build_thread(tx, &thread_row(tx, &row.board_id, row.number)?, &env.now)
}

/// Body of [`BoardStore::cancel_thread`] inside the write transaction.
fn cancel_in_tx(
    tx: &Transaction<'_>,
    env: &TxEnv<'_>,
    input: &CancelThread,
    reason: Option<&str>,
) -> CoreResult<Cancelled> {
    let board = board_by_name(tx, &input.board)?;
    let row = thread_row(tx, &board.id, input.thread)?;
    match row.state {
        ThreadState::Open => {}
        ThreadState::Cancelled => {
            return Ok(Cancelled {
                thread: build_thread(tx, &row, &env.now)?,
                expired: None,
                effects: Vec::new(),
            });
        }
        ThreadState::Done => {
            return Err(CoreError::invalid(format!(
                "thread {} is {}; only open threads can be cancelled",
                row.number,
                row.state.as_str()
            )));
        }
    }
    let (expired, effects) = expire_if_dead(tx, env, &row, "cancel")?.unzip();
    let thread = set_state(tx, env, &row, ThreadState::Cancelled)?;
    insert_event(
        tx,
        &env.now,
        &NewEvent::thread(
            "thread.cancelled",
            &row,
            env.actor,
            row.id.as_str(),
            reason.map_or_else(|| json!({}), |reason| json!({ "reason": reason })),
        ),
    )?;
    Ok(Cancelled {
        thread,
        expired,
        effects: effects.unwrap_or_default(),
    })
}

/// Body of [`BoardStore::reopen_thread`] inside the write transaction.
fn reopen_in_tx(tx: &Transaction<'_>, env: &TxEnv<'_>, input: &ReopenThread) -> CoreResult<Thread> {
    let board = board_by_name(tx, &input.board)?;
    let row = thread_row(tx, &board.id, input.thread)?;
    if row.state == ThreadState::Open {
        return build_thread(tx, &row, &env.now);
    }
    if let Some(key) = &row.external_key
        && let Some(holder) = open_thread_by_key(tx, &board.id, key)?
    {
        return Err(CoreError::ExternalKeyInUse {
            thread: row.number,
            holder: holder.number,
            key: key.clone(),
        });
    }
    let thread = set_state(tx, env, &row, ThreadState::Open)?;
    insert_event(
        tx,
        &env.now,
        &NewEvent::thread(
            "thread.reopened",
            &row,
            env.actor,
            row.id.as_str(),
            json!({ "previous_state": row.state }),
        ),
    )?;
    Ok(thread)
}

impl BoardStore {
    /// Open a new thread in a channel with the next board-local number.
    ///
    /// With an `external_key`, creation is create-or-get: if an open thread on the board
    /// already carries that key, it is returned unchanged with `created = false` (no event,
    /// no new labels). The lookup and the insert share one `BEGIN IMMEDIATE` transaction, so
    /// concurrent callers with the same key end up with exactly one open thread. Once that
    /// thread is done or cancelled, the key opens a new thread again.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board or channel and
    /// [`CoreError::InvalidInput`] for an invalid title, label, or external key.
    pub fn create_thread(
        &mut self,
        ctx: &WriteContext,
        input: &CreateThread,
    ) -> CoreResult<CreateThreadResult> {
        let title = one_line("thread title", &input.title)?;
        for label in &input.labels {
            validate_label(label)?;
        }
        if let Some(key) = &input.external_key {
            validate_external_key(key)?;
        }
        self.write(ctx, "create_thread", input, |tx, env| {
            let board = board_by_name(tx, &input.board)?;
            let channel = find_channel(tx, &board.id, &input.channel)?
                .ok_or_else(|| CoreError::not_found("channel", input.channel.as_str()))?;
            if let Some(key) = &input.external_key
                && let Some(existing) = open_thread_by_key(tx, &board.id, key)?
            {
                return Ok(CreateThreadResult {
                    thread: build_thread(tx, &existing, &env.now)?,
                    created: false,
                });
            }
            let next: i64 = tx.query_row(
                "SELECT next_thread_number FROM boards WHERE id = ?1",
                [board.id.as_str()],
                |row| row.get(0),
            )?;
            let following = next
                .checked_add(1)
                .ok_or_else(|| CoreError::internal("thread number overflow"))?;
            tx.execute(
                "UPDATE boards SET next_thread_number = ?2 WHERE id = ?1",
                params![board.id.as_str(), following],
            )?;
            let number = ThreadNumber::new(to_u64(next, "thread number")?)?;
            let thread_id = ThreadId::new(env.ids.next_ulid())?;
            tx.execute(
                "INSERT INTO threads (id, board_id, channel_id, number, title, external_key,
                                      state, last_epoch, created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'open', 0, ?7, ?7)",
                params![
                    thread_id.as_str(),
                    board.id.as_str(),
                    channel.id.as_str(),
                    next,
                    title,
                    input.external_key,
                    env.now.utc_ms,
                ],
            )?;
            for label in &input.labels {
                add_label(tx, env, &thread_id, board.id.as_str(), label)?;
            }
            let row = thread_row(tx, &board.id, number)?;
            let mut payload =
                json!({ "thread_id": thread_id, "title": title, "labels": input.labels });
            if let (Some(key), Some(fields)) = (&input.external_key, payload.as_object_mut()) {
                fields.insert("external_key".to_owned(), json!(key));
            }
            insert_event(
                tx,
                &env.now,
                &NewEvent::thread(
                    "thread.opened",
                    &row,
                    env.actor,
                    thread_id.as_str(),
                    payload,
                ),
            )?;
            Ok(CreateThreadResult {
                thread: build_thread(tx, &row, &env.now)?,
                created: true,
            })
        })
    }

    /// List threads with optional channel, state, label, and external key filters.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board.
    pub fn list_threads(&self, board: &str, filter: &ThreadFilter) -> CoreResult<ThreadList> {
        self.read(|conn, now| {
            let board = board_by_name(conn, board)?;
            Ok(ThreadList {
                threads: query_threads(conn, &board.id, filter, now)?,
                cursor: current_cursor(conn)?,
            })
        })
    }

    /// Fetch a thread, its cards, its attempt history, and the event cursor from one
    /// read snapshot.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board or thread.
    pub fn get_thread(&self, board: &str, number: ThreadNumber) -> CoreResult<ThreadDetail> {
        self.read(|conn, now| {
            let board = board_by_name(conn, board)?;
            let row = thread_row(conn, &board.id, number)?;
            let attempts =
                query_attempts(conn, "a.thread_id = ?1 ORDER BY a.epoch", [row.id.as_str()])?
                    .into_iter()
                    .map(|attempt| attempt.model)
                    .collect();
            Ok(ThreadDetail {
                thread: build_thread(conn, &row, now)?,
                cards: thread_cards(conn, &row)?,
                attempts,
                cursor: current_cursor(conn)?,
            })
        })
    }

    /// Add or remove a thread label (unguarded).
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board or thread.
    pub fn label_thread(&mut self, ctx: &WriteContext, input: &LabelThread) -> CoreResult<Thread> {
        validate_label(&input.label)?;
        self.write(ctx, "label_thread", input, |tx, env| {
            label_in_tx(tx, env, input)
        })
    }

    /// Close an open thread as cancelled (unguarded).
    ///
    /// If the thread holds a dead attempt, the unified expiry transition runs first in the
    /// same transaction. Emits `thread.cancelled`, with the trimmed reason when one is given.
    /// Cancelling a cancelled thread succeeds without writing anything.
    ///
    /// # Errors
    /// Returns [`CoreError::LeaseHeld`] while an attempt is live, [`CoreError::NotFound`] for
    /// an unknown board or thread, and [`CoreError::InvalidInput`] for a done thread or an
    /// invalid reason.
    pub fn cancel_thread(
        &mut self,
        ctx: &WriteContext,
        input: &CancelThread,
    ) -> CoreResult<Cancelled> {
        let reason = input
            .reason
            .as_deref()
            .map(|reason| one_line("cancel reason", reason))
            .transpose()?;
        self.write(ctx, "cancel_thread", input, |tx, env| {
            cancel_in_tx(tx, env, input, reason)
        })
    }

    /// Open a done or cancelled thread again (unguarded), so it can be claimed.
    ///
    /// Emits `thread.reopened` with the previous state. Reopening an open thread succeeds
    /// without writing anything.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board or thread and
    /// [`CoreError::ExternalKeyInUse`] if another open thread carries the same external key.
    pub fn reopen_thread(
        &mut self,
        ctx: &WriteContext,
        input: &ReopenThread,
    ) -> CoreResult<Thread> {
        self.write(ctx, "reopen_thread", input, |tx, env| {
            reopen_in_tx(tx, env, input)
        })
    }

    /// Post a typed card to a thread.
    ///
    /// The payload is validated against the latest schema revision for its card type before
    /// the write lock is taken; the transaction then re-verifies the pinned revision. Progress
    /// card types (`status`, `result`, `handoff`) require a live lease proof. Any post that
    /// carries a proof checks it under the write lock and renews the lease from `now` in the
    /// same transaction. Posts without a proof never touch a lease deadline.
    ///
    /// # Errors
    /// Returns [`CoreError::SchemaValidation`] for invalid payloads,
    /// [`CoreError::InvalidInput`] when a progress card lacks a proof, and
    /// [`CoreError::LeaseExpired`] / [`CoreError::LeaseStale`] for dead or mismatched proofs.
    pub fn post_card(&mut self, ctx: &WriteContext, input: &PostCard) -> CoreResult<CardPosted> {
        let is_progress = PROGRESS_CARD_TYPES.contains(&input.card_type.as_str());
        if self.has_receipt(ctx)? {
            // An earlier identical request already committed; `write` returns its receipt.
            return self.write(ctx, "post_card", input, |_, _| {
                Err(CoreError::internal("request receipt disappeared"))
            });
        }
        validate_name("card type", &input.card_type)?;
        if is_progress && input.proof.is_none() {
            return Err(CoreError::invalid(format!(
                "card type `{}` reports progress and requires a lease proof",
                input.card_type
            )));
        }
        let pinned = self.read(|conn, _| {
            let board = board_by_name(conn, &input.board)?;
            resolve_schema(conn, &board.id, &input.card_type)
        })?;
        validate_payload(&input.card_type, &pinned.schema, &input.data)?;
        self.write(ctx, "post_card", input, |tx, env| {
            post_in_tx(tx, env, input, &pinned.id)
        })
    }

    fn has_receipt(&self, ctx: &WriteContext) -> CoreResult<bool> {
        let Some(request_id) = ctx.request_id() else {
            return Ok(false);
        };
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM request_receipts WHERE actor = ?1 AND request_id = ?2",
                params![ctx.actor(), request_id.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }
}
