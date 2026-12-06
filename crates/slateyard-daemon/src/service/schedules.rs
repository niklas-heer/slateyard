//! Schedule requests, fleet-wide reads, and the background scheduler.
//!
//! The scheduler fires due schedules in one store transaction, then runs each pinned script
//! through the same confined worker and read-only snapshot as hooks. A scheduled script is a
//! non-holder identity (`schedule:<name>`): it can post and label, but never renew or
//! release a lease. A project fan-out run acts on its own project; its run is marked
//! `succeeded` in the plan's own transaction, or `failed` right after, which surfaces it as
//! a `schedule_failed` attention item. A workspace digest reads every project, may not
//! propose any mutation, and keeps the script's JSON result as the run output.

use serde_json::Value;
use slateyard_api::{ApiError, FleetEvent, Response};
use slateyard_core::{
    AddSchedule, ApplyScriptPlan, BoardStore, DEFAULT_FLEET_EVENTS, DueScheduleTick, EventQuery,
    ScheduleTrigger, WriteContext,
};
use slateyard_lua::{ScriptContext, TriggerContext};
use slateyard_model::{DEFAULT_STATS_DAYS, ErrorCode, ScheduleMode, ThreadState};

use super::Service;
use super::scripts::{HOOK_CONFLICT_ATTEMPTS, Prepared, prepare};
use crate::error::{core_error, internal, invalid};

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

    /// Pause or resume a schedule. Resuming a schedule that waits for approval approves it,
    /// which only an operator may do.
    pub(super) async fn set_schedule_enabled(
        &self,
        ctx: WriteContext,
        board: Option<String>,
        name: String,
        enabled: bool,
    ) -> Result<Response, ApiError> {
        let allow_approval = self.is_operator(ctx.actor());
        let schedule = self
            .store
            .run(move |store| {
                store.set_schedule_enabled(&ctx, board.as_deref(), &name, enabled, allow_approval)
            })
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
        boards: Vec<String>,
        limit: Option<u32>,
    ) -> Result<Response, ApiError> {
        let list = self
            .store
            .run(move |store| store.list_fleet_threads(state, &boards, limit))
            .await?;
        Ok(Response::FleetThreads {
            threads: list.threads,
            total: list.total,
            cursor: list.cursor,
        })
    }

    /// Workspace statistics of the named projects (every project when empty).
    pub(super) async fn workspace_stats(
        &self,
        boards: Vec<String>,
        days: Option<u32>,
    ) -> Result<Response, ApiError> {
        let days = days.unwrap_or(DEFAULT_STATS_DAYS);
        let stats = self
            .store
            .run(move |store| store.workspace_stats(&boards, days))
            .await?;
        Ok(Response::WorkspaceStats { stats })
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
                board = tick.run.board.as_deref().unwrap_or("(workspace)"),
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
                            store.finish_schedule_run(&run_id, "failed", Some(&message), 0, None)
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

    /// Run a tick's pinned script as `schedule:<name>`: on the run's project for a fan-out,
    /// retrying when the project changed while the script ran, or once across the workspace
    /// for a digest.
    async fn run_scheduled_script(&self, tick: &DueScheduleTick) -> Result<(), ApiError> {
        let schedule = &tick.schedule;
        let (Some(revision_id), Some(digest)) = (
            schedule.script_revision_id.clone(),
            schedule.script_digest.clone(),
        ) else {
            return Err(internal(format!(
                "schedule `{}` has no pinned script",
                schedule.name
            )));
        };
        let ctx = WriteContext::new(format!("schedule:{}", schedule.name))
            .map_err(|error| core_error(&error))?;
        let bundle_id = revision_id.clone();
        let bundle = self
            .store
            .run(move |store| store.load_script_bundle_by_id(&bundle_id))
            .await?;
        let prepared = prepare(bundle)?;
        if prepared.digest != digest || prepared.revision_id != revision_id {
            return Err(internal(format!(
                "schedule `{}` was approved for a different source of {}@{}",
                schedule.name, prepared.name, prepared.revision
            )));
        }
        let input =
            serde_json::to_value(&tick.event).map_err(|error| internal(error.to_string()))?;
        if schedule.mode == ScheduleMode::WorkspaceDigest {
            return self.run_digest(tick, &ctx, &prepared, &input).await;
        }
        let board = tick.run.board.clone().ok_or_else(|| {
            internal(format!(
                "a run of schedule `{}` has no project to act on",
                schedule.name
            ))
        })?;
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

    /// Run a workspace digest: read-only across every project, keeping its result.
    async fn run_digest(
        &self,
        tick: &DueScheduleTick,
        ctx: &WriteContext,
        prepared: &Prepared,
        input: &Value,
    ) -> Result<(), ApiError> {
        let context = schedule_context(tick, None, true);
        let executed = self
            .execute(None, ctx.actor(), prepared, input.clone(), context)
            .await?;
        if !executed.plan.mutations.is_empty() {
            return Err(invalid(format!(
                "a workspace digest is read-only, but the script proposed {} mutations",
                executed.plan.mutations.len()
            )));
        }
        let run_id = tick.run.id.clone();
        let output = executed.plan.result;
        self.store
            .run(move |store| {
                store.finish_schedule_run(&run_id, "succeeded", None, 0, Some(&output))
            })
            .await?;
        tracing::info!(schedule = %tick.schedule.name, seq = %tick.event.seq, "workspace digest ran");
        Ok(())
    }

    async fn run_scheduled_once(
        &self,
        tick: &DueScheduleTick,
        ctx: &WriteContext,
        board: &str,
        prepared: &Prepared,
        input: &Value,
    ) -> Result<(), ApiError> {
        let context = schedule_context(tick, Some(board), false);
        let executed = self
            .execute(Some(board), ctx.actor(), prepared, input.clone(), context)
            .await?;
        let plan = ApplyScriptPlan {
            board: board.to_owned(),
            script_name: prepared.name.clone(),
            requested_revision: Some(prepared.revision),
            args: input.clone(),
            proof: None,
            script_revision: prepared.revision,
            script_revision_id: Some(prepared.revision_id.clone()),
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
            board,
            seq = %tick.event.seq,
            cards = applied.cards.len(),
            "scheduled script ran"
        );
        self.finish_plan(&applied).await;
        Ok(())
    }
}

/// What `slateyard.context()` reports to a scheduled script.
fn schedule_context(
    tick: &DueScheduleTick,
    project: Option<&str>,
    read_only: bool,
) -> ScriptContext {
    ScriptContext {
        project: project.map(str::to_owned),
        trigger: TriggerContext {
            kind: "schedule".to_owned(),
            name: Some(tick.schedule.name.clone()),
            event_kind: Some(tick.event.kind.clone()),
            mode: Some(tick.schedule.mode.as_str().to_owned()),
        },
        read_only,
    }
}

/// The fleet event query of a `list_events` request.
pub(super) fn fleet_event_query(
    board: Option<String>,
    channel: Option<String>,
    kinds: Vec<String>,
    exclude_kinds: Vec<String>,
    since: Option<slateyard_model::EventSeq>,
    limit: Option<u32>,
) -> EventQuery {
    EventQuery {
        board,
        channel,
        kinds,
        exclude_kinds,
        since,
        limit: limit.map_or(DEFAULT_FLEET_EVENTS, |limit| {
            usize::try_from(limit).unwrap_or(usize::MAX)
        }),
    }
}
