//! Schedule requests, fleet-wide reads, and the background scheduler.
//!
//! The scheduler fires due schedules in one store transaction, then runs each pinned script
//! through the same confined worker and read-only snapshot as hooks. A scheduled script is a
//! non-holder identity (`schedule:<name>`): it can post and label, but never renew or
//! release a lease. Its run is marked `succeeded` in the plan's own transaction, or
//! `failed` right after, which surfaces it as a `schedule_failed` attention item.

use serde_json::Value;
use slateyard_api::{ApiError, FleetEvent, FleetThread, Response};
use slateyard_core::{
    AddSchedule, ApplyScriptPlan, BoardStore, DEFAULT_FLEET_EVENTS, DueScheduleTick, EventQuery,
    ScheduleTrigger, WriteContext,
};
use slateyard_model::{ErrorCode, ThreadState};

use super::Service;
use super::scripts::{HOOK_CONFLICT_ATTEMPTS, Prepared, prepare};
use crate::error::{core_error, internal};

impl Service {
    /// Approve a schedule.
    pub(super) async fn add_schedule(
        &self,
        ctx: WriteContext,
        input: AddSchedule,
    ) -> Result<Response, ApiError> {
        let schedule = self
            .store
            .run(move |store| store.add_schedule(&ctx, &input))
            .await?;
        Ok(Response::Schedule { schedule })
    }

    /// Schedules and their recent runs.
    pub(super) async fn list_schedules(
        &self,
        board: Option<String>,
        all: bool,
    ) -> Result<Response, ApiError> {
        let list = self
            .store
            .run(move |store| store.list_schedules(board.as_deref(), all))
            .await?;
        Ok(Response::Schedules {
            schedules: list.schedules,
            recent_runs: list.recent_runs,
        })
    }

    /// Pause or resume a schedule.
    pub(super) async fn set_schedule_enabled(
        &self,
        ctx: WriteContext,
        board: Option<String>,
        name: String,
        enabled: bool,
    ) -> Result<Response, ApiError> {
        let schedule = self
            .store
            .run(move |store| store.set_schedule_enabled(&ctx, board.as_deref(), &name, enabled))
            .await?;
        Ok(Response::Schedule { schedule })
    }

    /// Remove a schedule.
    pub(super) async fn remove_schedule(
        &self,
        ctx: WriteContext,
        board: Option<String>,
        name: String,
    ) -> Result<Response, ApiError> {
        let schedule = self
            .store
            .run(move |store| store.remove_schedule(&ctx, board.as_deref(), &name))
            .await?;
        Ok(Response::Schedule { schedule })
    }

    /// Threads across every board.
    pub(super) async fn list_fleet_threads(
        &self,
        state: Option<ThreadState>,
        limit: Option<u32>,
    ) -> Result<Response, ApiError> {
        let list = self
            .store
            .run(move |store| store.list_fleet_threads(state, limit))
            .await?;
        Ok(Response::FleetThreads {
            threads: list
                .threads
                .into_iter()
                .map(|item| FleetThread {
                    board: item.board,
                    thread: item.thread,
                })
                .collect(),
            cursor: list.cursor,
        })
    }

    /// Recent events across the fleet.
    pub(super) async fn list_events(&self, query: EventQuery) -> Result<Response, ApiError> {
        let list = self
            .store
            .run(move |store| store.list_fleet_events(&query))
            .await?;
        Ok(Response::Events {
            events: list
                .events
                .into_iter()
                .map(|item| FleetEvent {
                    board: item.board,
                    event: item.event,
                })
                .collect(),
            cursor: list.cursor,
        })
    }

    /// Fire every due schedule, then run the pinned scripts of every unfinished tick
    /// (including ticks whose script never ran because the daemon stopped in between).
    ///
    /// # Errors
    /// Returns an error if the store cannot be read or a failed run cannot be recorded.
    pub async fn tick_schedules(&self) -> Result<(), ApiError> {
        let ticks = self.store.run(BoardStore::tick_due_schedules).await?;
        for tick in &ticks {
            tracing::info!(
                schedule = %tick.schedule.name,
                board = tick.schedule.board.as_deref().unwrap_or("*"),
                slot = tick.run.tick_slot_ms,
                seq = %tick.event.seq,
                "schedule ticked"
            );
        }
        let pending = self
            .store
            .run(|store| store.pending_schedule_runs())
            .await?;
        for tick in &pending {
            if *self.shutdown.borrow() {
                return Ok(());
            }
            match self.run_scheduled_script(tick).await {
                Ok(()) => {}
                // Another pass already finished the run.
                Err(error) if error.code == ErrorCode::AlreadyExists => {}
                Err(error) => {
                    tracing::warn!(
                        schedule = %tick.schedule.name,
                        error = %error.message,
                        "scheduled script failed"
                    );
                    let run_id = tick.run.id.clone();
                    let message = error.message;
                    let recorded = self
                        .store
                        .run(move |store| {
                            store.finish_schedule_run(&run_id, "failed", Some(&message), 0)
                        })
                        .await;
                    match recorded {
                        Ok(_) => {}
                        Err(error) if error.code == ErrorCode::AlreadyExists => {}
                        Err(error) => return Err(error),
                    }
                }
            }
        }
        Ok(())
    }

    /// Run a tick's pinned script as `schedule:<name>` and commit its plan, retrying when
    /// the board changed while the script ran.
    async fn run_scheduled_script(&self, tick: &DueScheduleTick) -> Result<(), ApiError> {
        let schedule = &tick.schedule;
        let (Some(board), Some(script), Some(revision), Some(digest)) = (
            schedule.board.clone(),
            schedule.script_name.clone(),
            schedule.script_revision,
            schedule.script_digest.clone(),
        ) else {
            return Err(internal(format!(
                "schedule `{}` has no pinned board script",
                schedule.name
            )));
        };
        let ctx = WriteContext::new(format!("schedule:{}", schedule.name))
            .map_err(|error| core_error(&error))?;
        let (bundle_board, bundle_script) = (board.clone(), script.clone());
        let bundle = self
            .store
            .run(move |store| {
                store.load_script_bundle(&bundle_board, &bundle_script, Some(revision))
            })
            .await?;
        let prepared = prepare(bundle)?;
        if prepared.digest != digest {
            return Err(internal(format!(
                "schedule `{}` was approved for a different source of {script}@{revision}",
                schedule.name
            )));
        }
        let input =
            serde_json::to_value(&tick.event).map_err(|error| internal(error.to_string()))?;
        let mut attempt = 1;
        loop {
            match self
                .run_scheduled_once(tick, &ctx, &board, &prepared, &input)
                .await
            {
                Err(error)
                    if error.code == ErrorCode::RequestConflict
                        && attempt < HOOK_CONFLICT_ATTEMPTS =>
                {
                    tracing::debug!(schedule = %schedule.name, attempt, "board changed while the scheduled script ran; retrying");
                    attempt = attempt.saturating_add(1);
                }
                outcome => return outcome,
            }
        }
    }

    async fn run_scheduled_once(
        &self,
        tick: &DueScheduleTick,
        ctx: &WriteContext,
        board: &str,
        prepared: &Prepared,
        input: &Value,
    ) -> Result<(), ApiError> {
        let executed = self
            .execute(board, ctx.actor(), prepared, input.clone())
            .await?;
        let plan = ApplyScriptPlan {
            board: board.to_owned(),
            script_name: prepared.name.clone(),
            requested_revision: Some(prepared.revision),
            args: input.clone(),
            proof: None,
            script_revision: prepared.revision,
            script_digest: prepared.digest.clone(),
            result: executed.plan.result,
            mutations: executed.plan.mutations,
            pinned_schemas: executed.pinned_schemas,
            hook: None,
            schedule: Some(ScheduleTrigger {
                schedule_id: tick.schedule.id.clone(),
                run_id: tick.run.id.clone(),
            }),
            expected_board_seq: Some(executed.cursor),
        };
        let ctx = ctx.clone();
        let applied = self
            .store
            .run(move |store| store.apply_script_plan(&ctx, &plan))
            .await?;
        tracing::info!(
            schedule = %tick.schedule.name,
            seq = %tick.event.seq,
            cards = applied.cards.len(),
            "scheduled script ran"
        );
        self.finish_plan(&applied).await;
        Ok(())
    }
}

/// The fleet event query of a `list_events` request.
pub(super) fn fleet_event_query(
    board: Option<String>,
    channel: Option<String>,
    kinds: Vec<String>,
    since: Option<slateyard_model::EventSeq>,
    limit: Option<u32>,
) -> EventQuery {
    EventQuery {
        board,
        channel,
        kinds,
        since,
        limit: limit.map_or(DEFAULT_FLEET_EVENTS, |limit| {
            usize::try_from(limit).unwrap_or(usize::MAX)
        }),
    }
}
