//! Fenced lease state machine: claim, renew, release, unified expiry, and recovery.

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::json;
use slateyard_model::{
    AttemptDisposition, AttemptId, Board, ClockReading, DEFAULT_LEASE_TTL_SECS, EffectIntent,
    EffectKind, EffectStatus, Epoch, InstanceId, LeaseAttempt, LeaseProof, MAX_LEASE_TTL_SECS,
    MIN_LEASE_TTL_SECS, RunnerKind, ThreadState,
};

use super::BoardStore;
use super::boards::{validate_label, validate_name};
use super::effects::fail_pending_in_tx;
use super::rows::{
    self, Attempt, NewEvent, THREAD_COLUMNS, THREAD_FROM, ThreadRow, TxEnv, attempt_by_id,
    board_by_name, board_name_by_id, insert_effect, insert_event, ms_to_ns, query_attempts,
    query_effects, secs_to_ms, thread_from_raw, thread_from_row, thread_row, thread_row_by_id,
    to_i64,
};
use crate::error::{CoreError, CoreResult};
use crate::types::{
    ClaimThread, Claimed, ReconcileReport, ReleaseLease, Released, RenewLease, Renewed,
    RestoreReport, SweepReport, WriteContext, validate_actor,
};

/// Open effect statuses that still need dispatch or reconciliation.
const OPEN_EFFECTS_WHERE: &str = "status IN ('pending', 'admitted', 'unresolved')";

/// `meta` key set in backup copies so the first startup on a restored copy rotates the
/// instance identity before serving anything.
pub const NEEDS_RESTORE_ROTATION: &str = "needs_restore_rotation";

/// Validate an optional TTL in seconds and return it in milliseconds.
pub fn ttl_ms(ttl_secs: Option<u64>) -> CoreResult<u64> {
    let secs = ttl_secs.unwrap_or(DEFAULT_LEASE_TTL_SECS);
    if !(MIN_LEASE_TTL_SECS..=MAX_LEASE_TTL_SECS).contains(&secs) {
        return Err(CoreError::invalid(format!(
            "lease ttl must be between {MIN_LEASE_TTL_SECS} and {MAX_LEASE_TTL_SECS} seconds (got {secs})"
        )));
    }
    secs_to_ms(secs)
}

/// Deadline and civil expiry for a lease of `ttl_ms` starting at `now`.
fn deadline(now: &ClockReading, ttl_ms: u64) -> CoreResult<(u64, i64)> {
    let deadline_ns = now
        .monotonic_ns
        .checked_add(ms_to_ns(ttl_ms)?)
        .ok_or_else(|| CoreError::internal("lease deadline overflow"))?;
    let expires_at_ms = now
        .utc_ms
        .checked_add(to_i64(ttl_ms, "ttl")?)
        .ok_or_else(|| CoreError::internal("lease expiry overflow"))?;
    Ok((deadline_ns, expires_at_ms))
}

/// Check a lease proof against the thread's current attempt under the write lock.
pub fn verify_live_proof(
    conn: &Connection,
    thread: &ThreadRow,
    proof: &LeaseProof,
    now: &ClockReading,
) -> CoreResult<Attempt> {
    let number = thread.number;
    if proof.instance_id != rows::instance_id(conn)? {
        return Err(CoreError::stale(
            number,
            "proof was issued by a different database instance",
        ));
    }
    if (&proof.board_id, &proof.thread_id, proof.thread_number)
        != (&thread.board_id, &thread.id, thread.number)
    {
        return Err(CoreError::stale(
            number,
            "proof belongs to a different thread",
        ));
    }
    let attempt = attempt_by_id(conn, &proof.attempt_id)?
        .ok_or_else(|| CoreError::stale(number, "proof names an unknown attempt"))?;
    if attempt.model.thread_id != thread.id
        || attempt.model.epoch != proof.epoch
        || attempt.model.actor != proof.actor
        || attempt.token != proof.token
        || attempt.instance_id != proof.instance_id.as_str()
    {
        return Err(CoreError::stale(number, "proof does not match the attempt"));
    }
    let expired = || CoreError::LeaseExpired {
        thread: number,
        attempt_id: attempt.model.attempt_id.clone(),
        epoch: attempt.model.epoch,
    };
    match attempt.model.disposition {
        AttemptDisposition::Active => {}
        AttemptDisposition::Expired => return Err(expired()),
        AttemptDisposition::Released | AttemptDisposition::Completed => {
            return Err(CoreError::stale(number, "attempt was already released"));
        }
        AttemptDisposition::Invalidated => {
            return Err(CoreError::stale(
                number,
                "attempt was invalidated by a reboot or restore",
            ));
        }
    }
    if thread.current_attempt_id.as_ref() != Some(&attempt.model.attempt_id) {
        return Err(CoreError::stale(number, "attempt is no longer current"));
    }
    if !attempt.is_live(now) {
        return Err(expired());
    }
    Ok(attempt)
}

/// Deadline after a renewal.
pub struct RenewOutcome {
    pub remaining_ms: u64,
    pub expires_at_ms: i64,
}

/// Extend a verified live attempt's deadline from `now`.
pub fn renew_in_tx(
    conn: &Connection,
    env: &TxEnv<'_>,
    thread: &ThreadRow,
    attempt: &Attempt,
    ttl_ms: u64,
    via: &str,
) -> CoreResult<RenewOutcome> {
    let (deadline_ns, expires_at_ms) = deadline(&env.now, ttl_ms)?;
    let changed = conn.execute(
        "UPDATE lease_attempts SET deadline_ns = ?2, ttl_ms = ?3, expires_at_ms = ?4
         WHERE attempt_id = ?1 AND disposition = 'active'",
        params![
            attempt.model.attempt_id.as_str(),
            to_i64(deadline_ns, "deadline")?,
            to_i64(ttl_ms, "ttl")?,
            expires_at_ms,
        ],
    )?;
    if changed != 1 {
        return Err(CoreError::internal("renewed attempt is not active"));
    }
    insert_event(
        conn,
        &env.now,
        &NewEvent::thread(
            "lease.renewed",
            thread,
            env.actor,
            attempt.model.attempt_id.as_str(),
            json!({
                "attempt_id": attempt.model.attempt_id,
                "epoch": attempt.model.epoch,
                "via": via,
                "remaining_ms": ttl_ms,
                "expires_at_ms": expires_at_ms,
            }),
        ),
    )?;
    Ok(RenewOutcome {
        remaining_ms: ttl_ms,
        expires_at_ms,
    })
}

/// Shared closing step: mark the attempt, revoke its grant, clear the thread's current
/// attempt, fail its never-admitted worktree and runner intents, and enqueue a runner stop
/// when a runner is bound and `stop_runner` is set.
///
/// The stop intent names the board, thread, and attempt, so the daemon can derive the
/// deterministic runner session name even when no session handle was ever attached.
fn close_attempt(
    conn: &Connection,
    env: &TxEnv<'_>,
    thread: &ThreadRow,
    attempt: &Attempt,
    disposition: AttemptDisposition,
    stop_runner: bool,
    reason: &str,
) -> CoreResult<(LeaseAttempt, Vec<EffectIntent>)> {
    let id = attempt.model.attempt_id.as_str();
    let changed = conn.execute(
        "UPDATE lease_attempts SET disposition = ?2, closed_at_ms = ?3, grant_revoked_at_ms = ?3
         WHERE attempt_id = ?1 AND disposition = 'active'",
        params![id, disposition.as_str(), env.now.utc_ms],
    )?;
    if changed != 1 {
        return Err(CoreError::internal(format!("attempt {id} is not active")));
    }
    conn.execute(
        "UPDATE grants SET revoked_at_ms = ?2 WHERE attempt_id = ?1 AND revoked_at_ms IS NULL",
        params![id, env.now.utc_ms],
    )?;
    conn.execute(
        "UPDATE threads SET current_attempt_id = NULL, updated_at_ms = ?3
         WHERE id = ?1 AND current_attempt_id = ?2",
        params![thread.id.as_str(), id, env.now.utc_ms],
    )?;
    fail_pending_in_tx(
        conn,
        env,
        &attempt.model.attempt_id,
        &[EffectKind::WorktreeProvision, EffectKind::RunnerStart],
        "the attempt closed before this effect was admitted",
    )?;
    let mut effects = Vec::new();
    if stop_runner && attempt.runner_bound() {
        effects.push(insert_effect(
            conn,
            env,
            thread,
            &attempt.model.attempt_id,
            EffectKind::RunnerStop,
            json!({
                "board": board_name_by_id(conn, &thread.board_id)?,
                "thread": thread.number,
                "attempt_id": attempt.model.attempt_id,
                "runner": attempt.runner,
                "session": attempt.model.session,
                "reason": reason,
            }),
        )?);
    }
    let closed = attempt_by_id(conn, &attempt.model.attempt_id)?
        .ok_or_else(|| CoreError::internal("closed attempt vanished"))?;
    Ok((closed.model, effects))
}

/// The unified expiry transition used by the sweep and by the inline expiry in `claim` and
/// `cancel`.
///
/// Marks the attempt `expired`, revokes its grant, clears the thread's current attempt,
/// enqueues a runner stop when a runner is bound, and emits `lease.expired`.
pub fn expire_attempt_in_tx(
    conn: &Connection,
    env: &TxEnv<'_>,
    thread: &ThreadRow,
    attempt: &Attempt,
    cause: &str,
) -> CoreResult<(LeaseAttempt, Vec<EffectIntent>)> {
    let reason = if attempt.model.clock_id == env.now.clock_id {
        "deadline_passed"
    } else {
        "clock_changed"
    };
    let (expired, effects) = close_attempt(
        conn,
        env,
        thread,
        attempt,
        AttemptDisposition::Expired,
        true,
        "lease_expired",
    )?;
    insert_event(
        conn,
        &env.now,
        &NewEvent::thread(
            "lease.expired",
            thread,
            env.actor,
            expired.attempt_id.as_str(),
            json!({
                "attempt_id": expired.attempt_id,
                "epoch": expired.epoch,
                "holder": expired.actor,
                "cause": cause,
                "reason": reason,
                "effects": effects.iter().map(|e| &e.id).collect::<Vec<_>>(),
            }),
        ),
    )?;
    Ok((expired, effects))
}

/// Invalidate an attempt from a previous boot or a restored backup.
fn invalidate_attempt_in_tx(
    conn: &Connection,
    env: &TxEnv<'_>,
    thread: &ThreadRow,
    attempt: &Attempt,
    reason: &str,
) -> CoreResult<(LeaseAttempt, Vec<EffectIntent>)> {
    let (invalidated, effects) = close_attempt(
        conn,
        env,
        thread,
        attempt,
        AttemptDisposition::Invalidated,
        true,
        reason,
    )?;
    insert_event(
        conn,
        &env.now,
        &NewEvent::thread(
            "lease.invalidated",
            thread,
            env.actor,
            invalidated.attempt_id.as_str(),
            json!({
                "attempt_id": invalidated.attempt_id,
                "epoch": invalidated.epoch,
                "holder": invalidated.actor,
                "reason": reason,
                "effects": effects.iter().map(|e| &e.id).collect::<Vec<_>>(),
            }),
        ),
    )?;
    Ok((invalidated, effects))
}

fn active_attempts(conn: &Connection) -> CoreResult<Vec<Attempt>> {
    query_attempts(conn, "a.disposition = 'active' ORDER BY a.rowid", [])
}

/// Oldest open thread without a live lease matching the optional filters.
fn next_claimable(
    conn: &Connection,
    board: &Board,
    input: &ClaimThread,
    now: &ClockReading,
) -> CoreResult<ThreadRow> {
    let raw = conn
        .query_row(
            &format!(
                "SELECT {THREAD_COLUMNS} FROM {THREAD_FROM}
                 LEFT JOIN lease_attempts a ON a.attempt_id = t.current_attempt_id
                 WHERE t.board_id = ?1 AND t.state = 'open'
                   AND (?2 IS NULL OR c.name = ?2)
                   AND (?3 IS NULL OR EXISTS (
                        SELECT 1 FROM thread_labels l WHERE l.thread_id = t.id AND l.label = ?3))
                   AND (a.attempt_id IS NULL OR a.disposition != 'active'
                        OR a.clock_id != ?4 OR a.deadline_ns <= ?5)
                 ORDER BY t.number LIMIT 1"
            ),
            params![
                board.id.as_str(),
                input.channel,
                input.label,
                now.clock_id,
                to_i64(now.monotonic_ns, "monotonic clock")?,
            ],
            thread_from_row,
        )
        .map_err(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => {
                CoreError::not_found("claimable thread", board.name.as_str())
            }
            other => CoreError::from(other),
        })?;
    thread_from_raw(raw)
}

/// Resolve the prior attempt referenced by `resume` or `from_attempt`.
fn prior_attempt(
    conn: &Connection,
    thread: &ThreadRow,
    input: &ClaimThread,
    actor: &str,
) -> CoreResult<Option<Attempt>> {
    if input.resume {
        let latest = query_attempts(
            conn,
            "a.thread_id = ?1 ORDER BY a.epoch DESC LIMIT 1",
            [thread.id.as_str()],
        )?
        .into_iter()
        .next()
        .ok_or_else(|| {
            CoreError::invalid(format!(
                "thread {} has no prior attempt to resume",
                thread.number
            ))
        })?;
        if latest.model.actor != actor {
            return Err(CoreError::invalid(format!(
                "cannot resume thread {}: the latest attempt belongs to `{}`",
                thread.number, latest.model.actor
            )));
        }
        if !matches!(
            latest.model.disposition,
            AttemptDisposition::Expired | AttemptDisposition::Invalidated
        ) {
            return Err(CoreError::invalid(format!(
                "cannot resume thread {}: the latest attempt was {}",
                thread.number,
                latest.model.disposition.as_str()
            )));
        }
        if input
            .from_attempt
            .as_ref()
            .is_some_and(|from| from != &latest.model.attempt_id)
        {
            return Err(CoreError::invalid(
                "`resume` and `from_attempt` name different attempts",
            ));
        }
        return Ok(Some(latest));
    }
    input
        .from_attempt
        .as_ref()
        .map(|from| {
            attempt_by_id(conn, from)?
                .filter(|a| a.model.thread_id == thread.id)
                .ok_or_else(|| CoreError::not_found("attempt", from.as_str()))
        })
        .transpose()
}

/// Expire the target's current attempt inline if it is dead, or fail with `LeaseHeld`.
/// `cause` is recorded in the `lease.expired` event.
pub fn expire_if_dead(
    conn: &Connection,
    env: &TxEnv<'_>,
    target: &ThreadRow,
    cause: &str,
) -> CoreResult<Option<(LeaseAttempt, Vec<EffectIntent>)>> {
    let Some(current_id) = &target.current_attempt_id else {
        return Ok(None);
    };
    let current = attempt_by_id(conn, current_id)?
        .ok_or_else(|| CoreError::internal("current attempt missing"))?;
    if current.is_live(&env.now) {
        return Err(CoreError::LeaseHeld {
            thread: target.number,
            holder: current.model.actor.clone(),
            attempt_id: current.model.attempt_id.clone(),
            epoch: current.model.epoch,
            remaining_ms: current.remaining_ms(&env.now),
            expires_at_ms: current.model.expires_at_ms,
        });
    }
    expire_attempt_in_tx(conn, env, target, &current, cause).map(Some)
}

/// Insert the attempt's grant and make it the thread's current attempt at `epoch`.
fn grant_and_link(
    conn: &Connection,
    env: &TxEnv<'_>,
    thread: &ThreadRow,
    attempt_id: &AttemptId,
    epoch: Epoch,
) -> CoreResult<()> {
    conn.execute(
        "INSERT INTO grants (attempt_id, thread_id, scope_json, created_at_ms)
         VALUES (?1, ?2, ?3, ?4)",
        params![
            attempt_id.as_str(),
            thread.id.as_str(),
            serde_json::to_string(&json!({
                "board_writes": ["post_progress", "renew", "release"],
                "effects": ["worktree_provision", "runner_start"],
            }))?,
            env.now.utc_ms,
        ],
    )?;
    conn.execute(
        "UPDATE threads SET last_epoch = ?2, current_attempt_id = ?3, updated_at_ms = ?4
         WHERE id = ?1",
        params![
            thread.id.as_str(),
            to_i64(epoch.get(), "epoch")?,
            attempt_id.as_str(),
            env.now.utc_ms,
        ],
    )?;
    Ok(())
}

/// Body of [`BoardStore::claim_thread`] inside the write transaction.
fn claim_in_tx(
    conn: &Connection,
    env: &TxEnv<'_>,
    input: &ClaimThread,
    ttl_ms: u64,
) -> CoreResult<Claimed> {
    let board = board_by_name(conn, &input.board)?;
    let target = match input.thread {
        Some(number) => thread_row(conn, &board.id, number)?,
        None => next_claimable(conn, &board, input, &env.now)?,
    };
    if target.state != ThreadState::Open {
        return Err(CoreError::invalid(format!(
            "thread {} is {}; only open threads can be claimed",
            target.number,
            target.state.as_str()
        )));
    }
    let (took_over, mut effects) = expire_if_dead(conn, env, &target, "takeover")?
        .map_or((None, Vec::new()), |(expired, stop)| (Some(expired), stop));
    let thread = thread_row_by_id(conn, target.id.as_str())?;
    let prior = prior_attempt(conn, &thread, input, env.actor)?;
    let epoch = thread.last_epoch.checked_next()?;
    let attempt_id = AttemptId::new(env.ids.next_ulid())?;
    let token = env.ids.next_token();
    let instance_id: InstanceId = rows::instance_id(conn)?;
    let (deadline_ns, expires_at_ms) = deadline(&env.now, ttl_ms)?;
    conn.execute(
        "INSERT INTO lease_attempts
             (attempt_id, board_id, thread_id, actor, epoch, instance_id, token, clock_id,
              deadline_ns, ttl_ms, expires_at_ms, disposition, runner, from_attempt_id,
              created_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'active', ?12, ?13, ?14)",
        params![
            attempt_id.as_str(),
            board.id.as_str(),
            thread.id.as_str(),
            env.actor,
            to_i64(epoch.get(), "epoch")?,
            instance_id.as_str(),
            token,
            env.now.clock_id,
            to_i64(deadline_ns, "deadline")?,
            to_i64(ttl_ms, "ttl")?,
            expires_at_ms,
            input.runner.as_str(),
            prior.as_ref().map(|p| p.model.attempt_id.as_str()),
            env.now.utc_ms,
        ],
    )?;
    grant_and_link(conn, env, &thread, &attempt_id, epoch)?;
    insert_event(
        conn,
        &env.now,
        &NewEvent::thread(
            "lease.claimed",
            &thread,
            env.actor,
            attempt_id.as_str(),
            json!({
                "attempt_id": attempt_id,
                "epoch": epoch,
                "holder": env.actor,
                "ttl_ms": ttl_ms,
                "expires_at_ms": expires_at_ms,
                "resumed": input.resume,
                "from_attempt": prior.as_ref().map(|p| &p.model.attempt_id),
                "took_over": took_over.as_ref().map(|a| &a.attempt_id),
            }),
        ),
    )?;
    let attempt = attempt_by_id(conn, &attempt_id)?
        .ok_or_else(|| CoreError::internal("claimed attempt vanished"))?;
    effects.extend(enqueue_claim_effects(
        conn,
        env,
        &board,
        &thread,
        &attempt,
        input,
        prior.as_ref(),
    )?);
    Ok(Claimed {
        thread: thread.number,
        actor: env.actor.to_owned(),
        proof: LeaseProof {
            instance_id,
            board_id: board.id,
            thread_id: thread.id,
            thread_number: thread.number,
            attempt_id,
            epoch,
            actor: env.actor.to_owned(),
            token,
        },
        remaining_ms: ttl_ms,
        expires_at_ms,
        attempt: attempt.model,
        effects,
        took_over,
        prior_attempt: prior.map(|p| p.model),
    })
}

/// Persist worktree and runner intents for a new attempt.
fn enqueue_claim_effects(
    conn: &Connection,
    env: &TxEnv<'_>,
    board: &Board,
    thread: &ThreadRow,
    attempt: &Attempt,
    input: &ClaimThread,
    prior: Option<&Attempt>,
) -> CoreResult<Vec<EffectIntent>> {
    let attempt_id = &attempt.model.attempt_id;
    let mut effects = Vec::new();
    let git_backed = board.repo_root.is_some() && board.git_common_dir.is_some();
    if input.worktree && git_backed {
        effects.push(insert_effect(
            conn,
            env,
            thread,
            attempt_id,
            EffectKind::WorktreeProvision,
            json!({
                "board": board.name,
                "thread": thread.number,
                "attempt_id": attempt_id,
                "epoch": attempt.model.epoch,
                "repo_root": board.repo_root,
                "git_common_dir": board.git_common_dir,
                "branch": format!("slateyard/{}-{}", thread.number, attempt_id),
                "base_commit": input.base_commit,
                "resolved_base_commit": input.resolved_base_commit.as_ref().or(input.base_commit.as_ref()),
                "from_attempt": prior.map(|p| &p.model.attempt_id),
                "prior_worktree": prior.and_then(|p| p.model.worktree.as_ref()),
            }),
        )?);
    }
    if !matches!(input.runner, RunnerKind::None) {
        effects.push(insert_effect(
            conn,
            env,
            thread,
            attempt_id,
            EffectKind::RunnerStart,
            json!({
                "board": board.name,
                "thread": thread.number,
                "attempt_id": attempt_id,
                "runner": input.runner,
                "command": input.command,
                "runner_options": input.runner_options,
                "title": thread.title,
            }),
        )?);
    }
    Ok(effects)
}

/// Body of [`BoardStore::release_lease`] inside the write transaction.
pub fn release_in_tx(
    tx: &Connection,
    env: &TxEnv<'_>,
    input: &ReleaseLease,
) -> CoreResult<Released> {
    let board = board_by_name(tx, &input.board)?;
    let thread = thread_row(tx, &board.id, input.thread)?;
    if input.proof.actor != env.actor {
        return Err(CoreError::stale(
            thread.number,
            "proof actor does not match the releasing actor",
        ));
    }
    let attempt = verify_live_proof(tx, &thread, &input.proof, &env.now)?;
    let disposition = if input.done {
        AttemptDisposition::Completed
    } else {
        AttemptDisposition::Released
    };
    // A voluntary release proves the holder itself is letting go, so a T3 Code agent has
    // already ended or is ending its turn; a stop notice would only wake it for a wasted
    // turn. Expiry, invalidation, and takeover still notify it. tmux sessions are stopped
    // unless `--keep-session` is set.
    let stop_runner = !input.keep_session && attempt.runner != RunnerKind::T3;
    let (closed, effects) = close_attempt(
        tx,
        env,
        &thread,
        &attempt,
        disposition,
        stop_runner,
        disposition.as_str(),
    )?;
    let state = if input.done {
        tx.execute(
            "UPDATE threads SET state = 'done', updated_at_ms = ?2 WHERE id = ?1",
            params![thread.id.as_str(), env.now.utc_ms],
        )?;
        ThreadState::Done
    } else {
        thread.state
    };
    insert_event(
        tx,
        &env.now,
        &NewEvent::thread(
            if input.done {
                "lease.completed"
            } else {
                "lease.released"
            },
            &thread,
            env.actor,
            closed.attempt_id.as_str(),
            json!({
                "attempt_id": closed.attempt_id,
                "epoch": closed.epoch,
                "keep_session": input.keep_session,
                "effects": effects.iter().map(|e| &e.id).collect::<Vec<_>>(),
            }),
        ),
    )?;
    if input.done {
        insert_event(
            tx,
            &env.now,
            &NewEvent::thread(
                "thread.done",
                &thread,
                env.actor,
                thread.id.as_str(),
                json!({ "attempt_id": closed.attempt_id }),
            ),
        )?;
    }
    Ok(Released {
        thread: thread.number,
        state,
        attempt: closed,
        effects,
    })
}

impl BoardStore {
    /// Claim a specific thread, or the oldest open unclaimed thread matching the filters.
    ///
    /// If the target holds a dead attempt, the unified expiry transition runs first in the
    /// same transaction. The claim then increments the thread's epoch, creates a new attempt
    /// and grant, issues a lease proof, and persists worktree/runner intents.
    ///
    /// # Errors
    /// Returns [`CoreError::LeaseHeld`] if another attempt is live, [`CoreError::NotFound`]
    /// if nothing matches, and [`CoreError::InvalidInput`] for bad TTLs, closed threads, or
    /// impossible resumes.
    pub fn claim_thread(&mut self, ctx: &WriteContext, input: &ClaimThread) -> CoreResult<Claimed> {
        validate_actor(ctx.actor())?;
        let ttl_ms = ttl_ms(input.ttl_secs)?;
        if input.thread.is_none() && input.resume {
            return Err(CoreError::invalid("`resume` requires a specific thread"));
        }
        if matches!(input.runner, RunnerKind::None) && !input.command.is_empty() {
            return Err(CoreError::invalid(
                "a runner command requires a runner backend",
            ));
        }
        if !matches!(input.runner, RunnerKind::T3) && !input.runner_options.is_empty() {
            return Err(CoreError::invalid(
                "provider, model, and model options require the t3 runner",
            ));
        }
        if let Some(channel) = &input.channel {
            validate_name("channel", channel)?;
        }
        if let Some(label) = &input.label {
            validate_label(label)?;
        }
        self.write(ctx, "claim_thread", input, |tx, env| {
            claim_in_tx(tx, env, input, ttl_ms)
        })
    }

    /// Extend a live lease from `now`.
    ///
    /// # Errors
    /// Returns [`CoreError::LeaseExpired`] or [`CoreError::LeaseStale`] for dead or
    /// mismatched proofs.
    pub fn renew_lease(&mut self, ctx: &WriteContext, input: &RenewLease) -> CoreResult<Renewed> {
        let requested_ttl = input.ttl_secs.map(|secs| ttl_ms(Some(secs))).transpose()?;
        self.write(ctx, "renew_lease", input, |tx, env| {
            let board = board_by_name(tx, &input.board)?;
            let thread = thread_row(tx, &board.id, input.thread)?;
            if input.proof.actor != env.actor {
                return Err(CoreError::stale(
                    thread.number,
                    "proof actor does not match the renewing actor",
                ));
            }
            let attempt = verify_live_proof(tx, &thread, &input.proof, &env.now)?;
            let ttl = requested_ttl.unwrap_or(attempt.ttl_ms);
            let outcome = renew_in_tx(tx, env, &thread, &attempt, ttl, "renew")?;
            Ok(Renewed {
                thread: thread.number,
                epoch: attempt.model.epoch,
                remaining_ms: outcome.remaining_ms,
                expires_at_ms: outcome.expires_at_ms,
            })
        })
    }

    /// Release (or complete, with `done`) a live lease.
    ///
    /// # Errors
    /// Returns [`CoreError::LeaseExpired`] or [`CoreError::LeaseStale`] for dead or
    /// mismatched proofs.
    pub fn release_lease(
        &mut self,
        ctx: &WriteContext,
        input: &ReleaseLease,
    ) -> CoreResult<Released> {
        self.write(ctx, "release_lease", input, |tx, env| {
            release_in_tx(tx, env, input)
        })
    }

    /// Expire every active attempt whose deadline passed or whose clock identity changed,
    /// using the same transition as an inline takeover.
    ///
    /// # Errors
    /// Returns a storage error.
    pub fn sweep_expired(&mut self) -> CoreResult<SweepReport> {
        self.system_write(|tx, env| {
            let mut report = SweepReport::default();
            for attempt in active_attempts(tx)? {
                if attempt.is_live(&env.now) {
                    continue;
                }
                let thread = thread_row_by_id(tx, attempt.model.thread_id.as_str())?;
                let (expired, effects) = expire_attempt_in_tx(tx, env, &thread, &attempt, "sweep")?;
                report.expired.push(expired);
                report.effects.extend(effects);
            }
            Ok(report)
        })
    }

    /// Invalidate attempts from a previous boot and list intents needing reconciliation.
    ///
    /// Attempts whose clock identity matches the current boot stay live, so a daemon
    /// restart within one boot preserves leases. A database restored from a
    /// [`BoardStore::backup_to`] copy is rotated first, exactly as
    /// [`BoardStore::rotate_instance_after_restore`] would, so serving a restored copy never
    /// honours proofs issued before the backup.
    ///
    /// # Errors
    /// Returns a storage error.
    pub fn reconcile_on_startup(&mut self) -> CoreResult<ReconcileReport> {
        self.system_write(|tx, env| {
            let mut report = ReconcileReport::default();
            if restore_rotation_pending(tx)? {
                let restored = rotate_in_tx(tx, env)?;
                report
                    .invalidated
                    .extend(restored.invalidated.iter().cloned());
                report.effects.extend(restored.effects.iter().cloned());
                report.restored = Some(restored);
            }
            for attempt in active_attempts(tx)? {
                if attempt.model.clock_id == env.now.clock_id {
                    continue;
                }
                let thread = thread_row_by_id(tx, attempt.model.thread_id.as_str())?;
                let (invalidated, effects) =
                    invalidate_attempt_in_tx(tx, env, &thread, &attempt, "clock_changed")?;
                report.invalidated.push(invalidated);
                report.effects.extend(effects);
            }
            report.open_effects = query_effects(tx, OPEN_EFFECTS_WHERE, [])?;
            Ok(report)
        })
    }

    /// Rotate the instance identity after restoring a backup.
    ///
    /// Pending and admitted intents become `unresolved` (their outcome is unknown to the
    /// restored database), every active attempt is invalidated, saved idempotency receipts
    /// are dropped, and proofs issued under the previous identity are rejected from then on.
    /// [`BoardStore::reconcile_on_startup`] does this automatically for backup copies.
    ///
    /// # Errors
    /// Returns a storage error.
    pub fn rotate_instance_after_restore(&mut self) -> CoreResult<RestoreReport> {
        self.system_write(|tx, env| rotate_in_tx(tx, env))
    }
}

/// Whether the database is a backup copy that has not been rotated yet.
fn restore_rotation_pending(conn: &Connection) -> CoreResult<bool> {
    let flag: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [NEEDS_RESTORE_ROTATION],
            |row| row.get(0),
        )
        .optional()?;
    Ok(flag.as_deref() == Some("1"))
}

/// Body of [`BoardStore::rotate_instance_after_restore`] inside the write transaction.
fn rotate_in_tx(tx: &Connection, env: &TxEnv<'_>) -> CoreResult<RestoreReport> {
    let previous_instance_id = rows::instance_id(tx)?;
    let instance_id = InstanceId::new(env.ids.next_ulid())?;
    tx.execute(
        "UPDATE meta SET value = ?1 WHERE key = 'instance_id'",
        [instance_id.as_str()],
    )?;
    tx.execute("DELETE FROM meta WHERE key = ?1", [NEEDS_RESTORE_ROTATION])?;
    // A saved claim response would replay a proof the restored database no longer honours.
    tx.execute("DELETE FROM request_receipts", [])?;
    let to_unresolve = query_effects(tx, "status IN ('pending', 'admitted')", [])?;
    tx.execute(
        "UPDATE effect_intents SET status = 'unresolved', updated_at_ms = ?1
         WHERE status IN ('pending', 'admitted')",
        [env.now.utc_ms],
    )?;
    let unresolved = to_unresolve
        .into_iter()
        .map(|mut intent| {
            intent.status = EffectStatus::Unresolved;
            intent.updated_at_ms = env.now.utc_ms;
            intent
        })
        .collect();
    let mut invalidated = Vec::new();
    let mut effects = Vec::new();
    for attempt in active_attempts(tx)? {
        let thread = thread_row_by_id(tx, attempt.model.thread_id.as_str())?;
        let (closed, stop) = invalidate_attempt_in_tx(tx, env, &thread, &attempt, "restore")?;
        invalidated.push(closed);
        effects.extend(stop);
    }
    for board in rows::list_boards(tx)? {
        insert_event(
            tx,
            &env.now,
            &NewEvent {
                kind: "instance.rotated",
                board_id: Some(&board.id),
                channel_name: None,
                thread_number: None,
                actor: env.actor,
                entity_id: instance_id.as_str(),
                causal_id: None,
                payload: json!({
                    "previous_instance_id": previous_instance_id,
                    "instance_id": instance_id,
                }),
            },
        )?;
    }
    Ok(RestoreReport {
        previous_instance_id,
        instance_id,
        invalidated,
        unresolved,
        effects,
    })
}
