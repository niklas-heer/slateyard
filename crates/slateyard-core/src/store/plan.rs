//! Atomic commit of Lua script plans.

use rusqlite::{OptionalExtension, Transaction};
use slateyard_model::{
    Board, Card, EffectIntent, Hook, HookRunId, LeaseAttempt, LeaseProof, PROGRESS_CARD_TYPES,
    ProposedMutation, ScheduleRun, ScriptPlan, ThreadNumber,
};

use super::BoardStore;
use super::boards::{validate_label, validate_name};
use super::hooks::{
    HOOK_DISABLED_WHILE_RUNNING, NewHookRun, extend_ancestry, insert_hook_run, live_hook,
    stamp_events,
};
use super::leases::{release_in_tx, renew_in_tx, ttl_ms, verify_live_proof};
use super::rows::{
    ThreadRow, TxEnv, board_by_name, board_cursor, current_cursor, resolve_schema, thread_row,
};
use super::schedules::{finish_run_in_tx, live_schedule, schedule_run_board, schedule_skip_reason};
use super::threads::{label_in_tx, post_in_tx};
use crate::error::{CoreError, CoreResult};
use crate::schemas::validate_payload;
use crate::types::{
    ApplyScriptPlan, CausalAncestry, HookTrigger, LabelThread, PlanApplied, PostCard, ReleaseLease,
    ScheduleTrigger, WriteContext,
};

/// Most mutations one plan may propose.
pub const MAX_PLAN_MUTATIONS: usize = 256;

/// Mutable outcome collected while applying a plan.
#[derive(Default)]
struct Applied {
    cards: Vec<Card>,
    released: Vec<LeaseAttempt>,
    effects: Vec<EffectIntent>,
}

/// The caller's proof, if it guards exactly this thread: same board, thread ID, and number.
/// A proof for thread #1 of another project never guards thread #1 here. Hooks never carry
/// one.
fn proof_for<'a>(input: &'a ApplyScriptPlan, row: &ThreadRow) -> Option<&'a LeaseProof> {
    if input.is_hook() {
        return None;
    }
    input.proof.as_ref().filter(|proof| {
        (&proof.board_id, &proof.thread_id, proof.thread_number)
            == (&row.board_id, &row.id, row.number)
    })
}

fn needs_proof(input: &ApplyScriptPlan, thread: ThreadNumber, what: &str) -> CoreError {
    if input.schedule.is_some() {
        CoreError::invalid(format!(
            "schedules run as a non-holder identity and cannot {what} on thread {thread}"
        ))
    } else if input.is_hook() {
        CoreError::invalid(format!(
            "hooks run as a non-holder identity and cannot {what} on thread {thread}"
        ))
    } else {
        CoreError::invalid(format!(
            "the script needs the caller's lease proof for thread {thread} to {what}"
        ))
    }
}

fn apply_mutation(
    tx: &Transaction<'_>,
    env: &TxEnv<'_>,
    board: &Board,
    input: &ApplyScriptPlan,
    mutation: &ProposedMutation,
    applied: &mut Applied,
) -> CoreResult<()> {
    match mutation {
        ProposedMutation::PostCard {
            thread,
            card_type,
            data,
        } => {
            validate_name("card type", card_type)?;
            let schema = resolve_schema(tx, &board.id, card_type)?;
            if input
                .pinned_schemas
                .get(card_type)
                .is_some_and(|pinned| pinned != &schema.id)
            {
                return Err(CoreError::Busy(format!(
                    "schema for card type `{card_type}` changed while the script ran; retry"
                )));
            }
            validate_payload(card_type, &schema.schema, data)?;
            let row = thread_row(tx, &board.id, *thread)?;
            let proof = proof_for(input, &row);
            if PROGRESS_CARD_TYPES.contains(&card_type.as_str()) && proof.is_none() {
                return Err(needs_proof(
                    input,
                    *thread,
                    &format!("post a `{card_type}` progress card"),
                ));
            }
            let post = PostCard {
                board: board.name.clone(),
                thread: *thread,
                card_type: card_type.clone(),
                data: data.clone(),
                proof: proof.cloned(),
            };
            applied
                .cards
                .push(post_in_tx(tx, env, &post, &schema.id)?.card);
        }
        ProposedMutation::AddLabel { thread, label }
        | ProposedMutation::RemoveLabel { thread, label } => {
            validate_label(label)?;
            let add = matches!(mutation, ProposedMutation::AddLabel { .. });
            label_in_tx(
                tx,
                env,
                &LabelThread {
                    board: board.name.clone(),
                    thread: *thread,
                    label: label.clone(),
                    add,
                },
            )?;
        }
        ProposedMutation::RenewLease { thread, ttl_secs } => {
            let row = thread_row(tx, &board.id, *thread)?;
            let proof = proof_for(input, &row)
                .ok_or_else(|| needs_proof(input, *thread, "renew the lease"))?;
            let requested = ttl_secs.map(|secs| ttl_ms(Some(secs))).transpose()?;
            if proof.actor != env.actor {
                return Err(CoreError::stale(
                    row.number,
                    "proof actor does not match the script's actor",
                ));
            }
            let attempt = verify_live_proof(tx, &row, proof, &env.now)?;
            let ttl = requested.unwrap_or(attempt.ttl_ms);
            renew_in_tx(tx, env, &row, &attempt, ttl, "script")?;
        }
        ProposedMutation::ReleaseLease {
            thread,
            done,
            keep_session,
        } => {
            let row = thread_row(tx, &board.id, *thread)?;
            let proof = proof_for(input, &row)
                .ok_or_else(|| needs_proof(input, *thread, "release the lease"))?;
            let released = release_in_tx(
                tx,
                env,
                &ReleaseLease {
                    board: board.name.clone(),
                    thread: *thread,
                    proof: proof.clone(),
                    done: *done,
                    keep_session: *keep_session,
                },
            )?;
            applied.released.push(released.attempt);
            applied.effects.extend(released.effects);
        }
    }
    Ok(())
}

/// Check that a schedule's plan ran its pinned revision on the run's project, then mark the
/// run `succeeded` and keep the script's result as its output.
fn finish_scheduled_run(
    tx: &Transaction<'_>,
    env: &TxEnv<'_>,
    board: &Board,
    input: &ApplyScriptPlan,
    trigger: &ScheduleTrigger,
    mutations_applied: u32,
) -> CoreResult<ScheduleRun> {
    let schedule = live_schedule(tx, &trigger.schedule_id)?
        .ok_or_else(|| CoreError::not_found("schedule", trigger.schedule_id.as_str()))?;
    let run_board = schedule_run_board(tx, &trigger.run_id)?;
    let pinned = (
        run_board.as_ref(),
        schedule.script_name.as_deref(),
        schedule.script_revision,
        schedule.script_digest.as_deref(),
    );
    let ran = (
        Some(&board.id),
        Some(input.script_name.as_str()),
        Some(input.script_revision),
        Some(input.script_digest.as_str()),
    );
    let same_revision = input
        .script_revision_id
        .as_ref()
        .is_none_or(|id| schedule.script_revision_id.as_ref() == Some(id));
    if pinned != ran || !same_revision {
        return Err(CoreError::invalid(format!(
            "schedule `{}` is not pinned to {}@{} on board `{}`",
            schedule.name, input.script_name, input.script_revision, board.name
        )));
    }
    finish_run_in_tx(
        tx,
        env,
        &trigger.run_id,
        "succeeded",
        None,
        mutations_applied,
        Some(&input.result),
    )
}

/// Whether a hook may commit a plan on `board` for the event `trigger_seq`: a project hook
/// only on its own project, a workspace hook only on the triggering event's project.
fn hook_runs_on(
    tx: &Transaction<'_>,
    hook: &slateyard_model::Hook,
    board: &Board,
    trigger_seq: slateyard_model::EventSeq,
) -> CoreResult<bool> {
    if let Some(owner) = &hook.board_id {
        return Ok(owner == &board.id);
    }
    let event_board: Option<Option<String>> = tx
        .query_row(
            "SELECT board_id FROM events WHERE seq = ?1",
            [super::rows::to_i64(trigger_seq.get(), "event seq")?],
            |row| row.get(0),
        )
        .optional()?;
    Ok(event_board.flatten().as_deref() == Some(board.id.as_str()))
}

/// Record a hook or schedule run whose trigger was disabled, paused, or removed while the
/// script ran as `skipped`, committing none of its mutations.
fn skip_disabled_trigger(
    tx: &Transaction<'_>,
    env: &TxEnv<'_>,
    input: &ApplyScriptPlan,
) -> CoreResult<Option<PlanApplied>> {
    let skipped = |hook_run, schedule_run| PlanApplied {
        script_name: input.script_name.clone(),
        script_revision: input.script_revision,
        plan: ScriptPlan {
            result: input.result.clone(),
            mutations: Vec::new(),
        },
        cards: Vec::new(),
        released: Vec::new(),
        effects: Vec::new(),
        causal_id: String::new(),
        hook_run,
        schedule_run,
    };
    if let Some(trigger) = &input.schedule
        && let Some(reason) = schedule_skip_reason(tx, &trigger.schedule_id)?
    {
        let run = finish_run_in_tx(tx, env, &trigger.run_id, "skipped", Some(&reason), 0, None)?;
        return Ok(Some(skipped(None, Some(run))));
    }
    if let Some(trigger) = &input.hook {
        let hook = live_hook(tx, &trigger.hook_id)?;
        if hook.as_ref().is_none_or(|hook| !hook.enabled) {
            let Some(hook) = hook else {
                return Err(CoreError::not_found("hook", trigger.hook_id.as_str()));
            };
            let run_id = HookRunId::new(env.ids.next_ulid())?;
            let run = insert_hook_run(
                tx,
                env,
                &NewHookRun {
                    id: &run_id,
                    hook: &hook,
                    event_seq: trigger.event_seq,
                    status: "skipped",
                    error: Some(HOOK_DISABLED_WHILE_RUNNING),
                    mutations_applied: 0,
                },
            )?;
            return Ok(Some(skipped(Some(run), None)));
        }
    }
    Ok(None)
}

/// Refuse a hook run that does not belong to `board` for its trigger event, or that ran a
/// revision other than the one the hook pins.
fn check_hook_run(
    tx: &Transaction<'_>,
    hook: &Hook,
    board: &Board,
    input: &ApplyScriptPlan,
    trigger: &HookTrigger,
) -> CoreResult<()> {
    if !hook_runs_on(tx, hook, board, trigger.event_seq)? {
        return Err(CoreError::invalid(format!(
            "hook `{}` does not run on board `{}` for event {}",
            hook.name, board.name, trigger.event_seq
        )));
    }
    let pinned = (&hook.script_name, hook.script_revision, &hook.script_digest);
    let ran = (
        &input.script_name,
        input.script_revision,
        &input.script_digest,
    );
    let same_revision = input
        .script_revision_id
        .as_ref()
        .is_none_or(|id| id == &hook.script_revision_id);
    if pinned != ran || !same_revision {
        return Err(CoreError::invalid(format!(
            "hook `{}` is pinned to {}@{}, not {}@{}",
            hook.name,
            hook.script_name,
            hook.script_revision,
            input.script_name,
            input.script_revision
        )));
    }
    Ok(())
}

fn apply_in_tx(
    tx: &Transaction<'_>,
    env: &TxEnv<'_>,
    input: &ApplyScriptPlan,
) -> CoreResult<PlanApplied> {
    let board = board_by_name(tx, &input.board)?;
    // Recheck the trigger under the write lock: a run whose hook or schedule was turned off
    // while the script ran commits nothing and does not count as a failure.
    if let Some(skipped) = skip_disabled_trigger(tx, env, input)? {
        return Ok(skipped);
    }
    let start = current_cursor(tx)?;
    if !input.mutations.is_empty()
        && let Some(expected) = input.expected_board_seq
        && board_cursor(tx, &board.id)? > expected
    {
        return Err(CoreError::Conflict(
            "board changed while script ran; retry".to_owned(),
        ));
    }
    let run_id = HookRunId::new(env.ids.next_ulid())?;
    // Events of a scheduled run carry the schedule run as their cause.
    let causal_id = input.schedule.as_ref().map_or_else(
        || run_id.as_str().to_owned(),
        |t| t.run_id.as_str().to_owned(),
    );
    let ancestry = match &input.hook {
        Some(trigger) => extend_ancestry(&trigger.ancestry, &trigger.hook_id)?,
        None => CausalAncestry::default(),
    };
    let mut applied = Applied::default();
    for (index, mutation) in input.mutations.iter().enumerate() {
        apply_mutation(tx, env, &board, input, mutation, &mut applied).map_err(
            |error| match error {
                CoreError::InvalidInput(message) => CoreError::InvalidInput(format!(
                    "mutation {} of {}: {message}",
                    index.saturating_add(1),
                    input.mutations.len()
                )),
                other => other,
            },
        )?;
    }
    let mutations_applied = u32::try_from(input.mutations.len())
        .map_err(|_| CoreError::internal("plan mutation count out of range"))?;
    let hook_run = match &input.hook {
        Some(trigger) => {
            let hook = live_hook(tx, &trigger.hook_id)?
                .ok_or_else(|| CoreError::not_found("hook", trigger.hook_id.as_str()))?;
            check_hook_run(tx, &hook, &board, input, trigger)?;
            Some(insert_hook_run(
                tx,
                env,
                &NewHookRun {
                    id: &run_id,
                    hook: &hook,
                    event_seq: trigger.event_seq,
                    status: "succeeded",
                    error: None,
                    mutations_applied,
                },
            )?)
        }
        None => None,
    };
    let schedule_run = input
        .schedule
        .as_ref()
        .map(|trigger| finish_scheduled_run(tx, env, &board, input, trigger, mutations_applied))
        .transpose()?;
    stamp_events(tx, start, &causal_id, &ancestry)?;
    Ok(PlanApplied {
        script_name: input.script_name.clone(),
        script_revision: input.script_revision,
        plan: ScriptPlan {
            result: input.result.clone(),
            mutations: input.mutations.clone(),
        },
        cards: applied.cards,
        released: applied.released,
        effects: applied.effects,
        causal_id,
        hook_run,
        schedule_run,
    })
}

impl BoardStore {
    /// The saved outcome of an earlier `apply_script_plan` with `ctx`'s request ID.
    ///
    /// The daemon checks this before running a script again, so an identical retry returns
    /// the first outcome without re-evaluating Lua. Only the request fields of `input`
    /// (board, script name, requested revision, arguments, and proof) are compared.
    ///
    /// # Errors
    /// Returns [`CoreError::RequestConflict`] if the request ID was used for a different
    /// request, or a storage error.
    pub fn script_run_receipt(
        &self,
        ctx: &WriteContext,
        input: &ApplyScriptPlan,
    ) -> CoreResult<Option<PlanApplied>> {
        self.lookup_receipt(ctx, "apply_script_plan", input)
    }

    /// Validate and commit every mutation of a script plan in one `BEGIN IMMEDIATE`
    /// transaction.
    ///
    /// Cards are validated against their current schema (and the pinned revision, when
    /// given). Mutations on the thread named by the caller's lease proof use that proof:
    /// progress cards and explicit renewals renew the lease, and `ReleaseLease` closes it.
    /// A hook (`input.hook`) runs as a non-holder identity: its posts never renew a lease
    /// and it can neither post progress cards nor renew or release a lease. If any mutation
    /// fails, nothing is committed. Every event the plan emits carries the run's causal ID
    /// and ancestry; a hook's successful run is recorded in the same transaction.
    ///
    /// A plan with mutations commits only if no event on the board committed after
    /// `input.expected_board_seq` (the snapshot the script read), checked under the write
    /// lock. A plan that read a stale board fails with a retryable conflict instead.
    ///
    /// # Errors
    /// Returns the first failing mutation's error (schema, lease, not-found, or invalid
    /// input), [`CoreError::AlreadyExists`] if the hook already ran for the event,
    /// [`CoreError::Conflict`] if the board changed after the snapshot, and
    /// [`CoreError::Busy`] if a pinned schema changed.
    pub fn apply_script_plan(
        &mut self,
        ctx: &WriteContext,
        input: &ApplyScriptPlan,
    ) -> CoreResult<PlanApplied> {
        if input.mutations.len() > MAX_PLAN_MUTATIONS {
            return Err(CoreError::invalid(format!(
                "a plan may propose at most {MAX_PLAN_MUTATIONS} mutations"
            )));
        }
        if let Some(mutation) = input.mutations.iter().find(|mutation| {
            matches!(
                mutation,
                ProposedMutation::RenewLease { .. } | ProposedMutation::ReleaseLease { .. }
            )
        }) && input.is_hook()
        {
            let thread = match mutation {
                ProposedMutation::RenewLease { thread, .. }
                | ProposedMutation::ReleaseLease { thread, .. }
                | ProposedMutation::PostCard { thread, .. }
                | ProposedMutation::AddLabel { thread, .. }
                | ProposedMutation::RemoveLabel { thread, .. } => *thread,
            };
            return Err(needs_proof(input, thread, "renew or release a lease"));
        }
        self.write(ctx, "apply_script_plan", input, |tx, env| {
            apply_in_tx(tx, env, input)
        })
    }
}
