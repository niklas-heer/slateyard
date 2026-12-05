//! Lua script publishing, script runs, and the background hook dispatcher.
//!
//! A run never holds the writer: the confined worker evaluates the script against a
//! read-only snapshot on Tokio's blocking pool, card payloads are checked against the
//! snapshot's schemas, and only then does the store commit the whole plan in one
//! transaction.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Value, json};
use slateyard_api::{ApiError, DoctorCheck, Response};
use slateyard_core::schemas::validate_payload;
use slateyard_core::{
    AddHook, ApplyScriptPlan, CausalAncestry, CoreError, HookEvent, HookTrigger, PlanApplied,
    PublishScript, ReadSnapshot, ScriptBundle, ThreadFilter, WriteContext,
};
use slateyard_lua::{
    ExecutionContext, ExecutionLimits, LuaRuntimeError, ResolvedModule, SnapshotQuery,
    SnapshotReader, SnapshotReply, ValidationError, WorkerSupervisor, source_digest,
    validate_package, verify_dependency_graph,
};
use slateyard_model::{
    Clock, EventSeq, Hook, HookId, LeaseProof, ProposedMutation, SchemaId, ScriptKind, ScriptPlan,
    ScriptRevision,
};

use super::{Service, blocking, check};
use crate::error::{core_error, internal, invalid};

/// Longest chain of hooks triggered by hooks: an event at this depth triggers nothing.
pub const MAX_HOOK_DEPTH: u32 = 3;

/// Most hooks one event may trigger; the rest are recorded as skipped.
const MAX_HOOKS_PER_EVENT: usize = 16;

/// Events the dispatcher reads per store round trip.
const HOOK_EVENT_PAGE: usize = 64;

/// A `RunScript` request after the writer identity was resolved.
#[derive(Debug)]
pub(super) struct RunRequest {
    pub board: String,
    pub name: String,
    pub revision: Option<u32>,
    pub args: Value,
    pub proof: Option<LeaseProof>,
}

/// A digest-checked revision ready to run.
#[derive(Debug, Clone)]
struct Prepared {
    name: String,
    revision: u32,
    digest: String,
    source: String,
    libraries: BTreeMap<String, String>,
}

/// What a worker run produced, checked against the snapshot it read.
#[derive(Debug)]
struct Executed {
    plan: ScriptPlan,
    pinned_schemas: BTreeMap<String, SchemaId>,
    cursor: EventSeq,
}

/// Serves worker snapshot reads from a pinned [`ReadSnapshot`].
struct SnapshotAdapter<'a>(&'a ReadSnapshot);

impl SnapshotReader for SnapshotAdapter<'_> {
    fn query(&self, query: SnapshotQuery) -> Result<SnapshotReply, LuaRuntimeError> {
        let answer = match query {
            SnapshotQuery::Thread { id } => self
                .0
                .thread(id)
                .map(|thread| SnapshotReply::Thread(thread.map(Box::new))),
            SnapshotQuery::Threads {
                channel,
                state,
                label,
            } => self
                .0
                .threads(&ThreadFilter {
                    channel,
                    state,
                    label,
                })
                .map(SnapshotReply::Threads),
            SnapshotQuery::Cards {
                thread,
                card_type,
                order_newest,
                limit,
            } => self
                .0
                .cards(thread, card_type.as_deref(), order_newest, limit)
                .map(SnapshotReply::Cards),
        };
        match answer {
            Ok(reply) => Ok(reply),
            // An unknown thread is the script's problem: it becomes a Lua error it can handle.
            Err(error @ CoreError::NotFound { .. }) => Ok(SnapshotReply::Error(error.to_string())),
            Err(error) => Err(LuaRuntimeError::Snapshot {
                message: error.to_string(),
            }),
        }
    }
}

/// Answers every read with an error; used by the doctor probe, which reads nothing.
struct NoSnapshot;

impl SnapshotReader for NoSnapshot {
    fn query(&self, _query: SnapshotQuery) -> Result<SnapshotReply, LuaRuntimeError> {
        Ok(SnapshotReply::Error(
            "the doctor probe has no board snapshot".to_owned(),
        ))
    }
}

/// Why a hook must not run for an event, or `None` if it may.
///
/// A hook never runs twice in one causal chain (which stops a hook from triggering
/// itself, directly or through other hooks), and chains stop at [`MAX_HOOK_DEPTH`].
#[must_use]
pub fn hook_gate(ancestry: &CausalAncestry, hook: &HookId) -> Option<String> {
    if ancestry.hooks.contains(hook) {
        return Some("the hook already ran earlier in this event's causal chain".to_owned());
    }
    if ancestry.depth >= MAX_HOOK_DEPTH {
        return Some(format!(
            "the hook chain reached its depth limit of {MAX_HOOK_DEPTH}"
        ));
    }
    None
}

fn validation_error(error: &ValidationError) -> ApiError {
    let api = ApiError::new(error.code(), error.to_string());
    match serde_json::to_value(error) {
        Ok(details) => api.with_details(details),
        Err(_) => api,
    }
}

fn lua_error(error: &LuaRuntimeError) -> ApiError {
    let api = ApiError::new(error.code(), error.to_string());
    match serde_json::to_value(error) {
        Ok(details) => api.with_details(details),
        Err(_) => api,
    }
}

/// Check the kind and every digest of a loaded bundle before it runs.
fn prepare(bundle: ScriptBundle) -> Result<Prepared, ApiError> {
    if bundle.package.kind != ScriptKind::Runnable {
        return Err(invalid(format!(
            "`{}` is a library; only runnable packages can run",
            bundle.package.name
        )));
    }
    let mut libraries = BTreeMap::new();
    for revision in std::iter::once(&bundle.revision).chain(&bundle.libraries) {
        let actual = source_digest(&revision.source);
        if actual != revision.digest {
            return Err(internal(format!(
                "stored source of {}@{} does not match its digest",
                revision.name, revision.revision
            ))
            .with_details(json!({
                "name": revision.name,
                "revision": revision.revision,
                "expected": revision.digest,
                "actual": actual,
            })));
        }
    }
    for library in bundle.libraries {
        libraries.insert(library.name, library.source);
    }
    Ok(Prepared {
        name: bundle.revision.name,
        revision: bundle.revision.revision,
        digest: bundle.revision.digest,
        source: bundle.revision.source,
        libraries,
    })
}

/// Validate every proposed card against the snapshot's schema and remember the schema
/// revision, so the commit can detect a schema that changed in between.
fn pin_schemas(
    snapshot: &ReadSnapshot,
    plan: &ScriptPlan,
) -> Result<BTreeMap<String, SchemaId>, ApiError> {
    let mut pinned = BTreeMap::new();
    for (index, mutation) in plan.mutations.iter().enumerate() {
        let ProposedMutation::PostCard {
            card_type, data, ..
        } = mutation
        else {
            continue;
        };
        let checked = snapshot
            .card_schema(card_type)
            .and_then(|schema| validate_payload(card_type, &schema.schema, data).map(|()| schema));
        match checked {
            Ok(schema) => {
                pinned.insert(card_type.clone(), schema.id);
            }
            Err(error) => {
                let api = core_error(&error);
                return Err(ApiError {
                    message: format!(
                        "mutation {} of {}: {}",
                        index.saturating_add(1),
                        plan.mutations.len(),
                        api.message
                    ),
                    ..api
                });
            }
        }
    }
    Ok(pinned)
}

impl Service {
    /// Validate, lock dependencies, and publish the next revision of a package.
    pub(super) async fn publish_script(
        &self,
        ctx: WriteContext,
        board: String,
        name: String,
        kind: ScriptKind,
        source: String,
    ) -> Result<Response, ApiError> {
        let checked_name = name.clone();
        let checked_source = source.clone();
        // Formatting and lint checks are CPU work; keep them off the async workers.
        let validated = blocking(move || validate_package(&checked_name, &checked_source))
            .await?
            .map_err(|error| validation_error(&error))?;
        let board_name = board.clone();
        let published: BTreeMap<String, ScriptRevision> = self
            .store
            .run(move |store| store.latest_script_revisions(&board_name))
            .await?
            .into_iter()
            .map(|revision| (revision.name.clone(), revision))
            .collect();
        if let Some(runnable) = validated.dependencies.iter().find(|dependency| {
            published
                .get(dependency.as_str())
                .is_some_and(|revision| revision.kind == ScriptKind::Runnable)
        }) {
            return Err(invalid(format!(
                "`{name}` requires `{runnable}`, which is a runnable package; only libraries \
                 can be required"
            )));
        }
        let graph = verify_dependency_graph(&name, &validated.dependencies, |dependency| {
            let library = published
                .get(dependency)
                .filter(|revision| revision.kind == ScriptKind::Library)?;
            Some(ResolvedModule {
                name: library.name.clone(),
                revision: library.revision,
                digest: library.digest.clone(),
                source: library.source.clone(),
                dependencies: library
                    .dependencies
                    .iter()
                    .map(|locked| locked.name.clone())
                    .collect(),
            })
        })
        .map_err(|error| validation_error(&error))?;
        let input = PublishScript {
            board,
            name,
            kind,
            source,
            digest: validated.digest,
            dependencies: graph.dependencies,
        };
        let revision = self
            .store
            .run(move |store| store.publish_script_revision(&ctx, &input))
            .await?;
        Ok(Response::ScriptPublished { revision })
    }

    /// Run a runnable package in the worker and commit its plan atomically.
    pub(super) async fn run_script(
        &self,
        ctx: WriteContext,
        request: RunRequest,
    ) -> Result<Response, ApiError> {
        let (board, name, revision) = (
            request.board.clone(),
            request.name.clone(),
            request.revision,
        );
        let bundle = self
            .store
            .run(move |store| store.load_script_bundle(&board, &name, revision))
            .await?;
        let prepared = prepare(bundle)?;
        let executed = self
            .execute(&request.board, ctx.actor(), &prepared, request.args.clone())
            .await?;
        let input = ApplyScriptPlan {
            board: request.board,
            script_name: prepared.name,
            requested_revision: request.revision,
            args: request.args,
            proof: request.proof,
            script_revision: prepared.revision,
            script_digest: prepared.digest,
            result: executed.plan.result,
            mutations: executed.plan.mutations,
            pinned_schemas: executed.pinned_schemas,
            hook: None,
            snapshot_cursor: Some(executed.cursor),
        };
        let applied = self
            .store
            .run(move |store| store.apply_script_plan(&ctx, &input))
            .await?;
        self.finish_plan(&applied).await;
        Ok(Response::ScriptRan {
            name: applied.script_name,
            revision: applied.script_revision,
            plan: applied.plan,
            cards_posted: applied.cards,
        })
    }

    /// Effects of a committed plan run outside `SQLite`: released leases drop their proof
    /// files and stop their runner sessions.
    async fn finish_plan(&self, applied: &PlanApplied) {
        for attempt in &applied.released {
            self.forget_proof(&attempt.attempt_id);
        }
        self.run_stops(&applied.effects).await;
    }

    /// Evaluate a prepared revision in a fresh worker against a pinned read-only snapshot,
    /// then check its proposed cards against that snapshot's schemas.
    async fn execute(
        &self,
        board: &str,
        actor: &str,
        prepared: &Prepared,
        input: Value,
    ) -> Result<Executed, ApiError> {
        let db_path = self.db_path.clone();
        let worker = self.lua_worker.clone();
        let clock = Arc::clone(&self.clock);
        let board = board.to_owned();
        let actor = actor.to_owned();
        let prepared = prepared.clone();
        blocking(move || {
            let snapshot =
                ReadSnapshot::open(&db_path, &board, clock.now()).map_err(|e| core_error(&e))?;
            let context = ExecutionContext {
                actor,
                now_ms: snapshot.now().utc_ms,
                entry_name: prepared.name,
                entry_source: prepared.source,
                libraries: prepared.libraries,
                input,
                limits: ExecutionLimits::default(),
            };
            let plan = WorkerSupervisor::execute(&worker, &context, &SnapshotAdapter(&snapshot))
                .map_err(|error| lua_error(&error))?;
            let pinned_schemas = pin_schemas(&snapshot, &plan)?;
            Ok(Executed {
                plan,
                pinned_schemas,
                cursor: snapshot.cursor(),
            })
        })
        .await?
    }

    /// Run approved hooks for every event after the dispatcher cursor, then advance it.
    ///
    /// Each hook runs at most once per event: successful runs are recorded in the plan's
    /// own transaction, and failed or skipped runs right after.
    ///
    /// # Errors
    /// Returns an error if the store cannot be read or the cursor cannot be advanced.
    pub async fn dispatch_hooks(&self) -> Result<(), ApiError> {
        loop {
            let after = self.store.run(|store| store.hook_cursor()).await?;
            let events = self
                .store
                .run(move |store| store.hook_events_since(after, HOOK_EVENT_PAGE))
                .await?;
            if events.is_empty() {
                return Ok(());
            }
            for event in &events {
                if *self.shutdown.borrow() {
                    return Ok(());
                }
                self.dispatch_event(event).await?;
                let seq = event.event.seq;
                self.store
                    .run(move |store| store.advance_hook_cursor(seq))
                    .await?;
            }
        }
    }

    async fn dispatch_event(&self, event: &HookEvent) -> Result<(), ApiError> {
        let board_id = event.event.board_id.clone();
        let kind = event.event.kind.clone();
        let channel = event.event.channel_name.clone();
        let hooks = self
            .store
            .run(move |store| store.list_matching_hooks(&board_id, &kind, channel.as_deref()))
            .await?;
        for (index, hook) in hooks.into_iter().enumerate() {
            let (hook_id, seq) = (hook.id.clone(), event.event.seq);
            if self
                .store
                .run(move |store| store.hook_run_recorded(&hook_id, seq))
                .await?
            {
                continue;
            }
            let blocked = if index >= MAX_HOOKS_PER_EVENT {
                Some(format!(
                    "one event may trigger at most {MAX_HOOKS_PER_EVENT} hooks"
                ))
            } else {
                hook_gate(&event.ancestry, &hook.id)
            };
            if let Some(reason) = blocked {
                tracing::info!(hook = %hook.name, seq = %seq, %reason, "hook skipped");
                self.record_run(&hook, seq, "skipped", Some(reason)).await;
                continue;
            }
            if let Err(error) = self.run_hook(&hook, event).await {
                if error.code == slateyard_model::ErrorCode::AlreadyExists {
                    continue;
                }
                tracing::warn!(hook = %hook.name, seq = %seq, error = %error.message, "hook failed");
                self.record_run(&hook, seq, "failed", Some(error.message))
                    .await;
            }
        }
        Ok(())
    }

    async fn record_run(&self, hook: &Hook, seq: EventSeq, status: &str, error: Option<String>) {
        let hook_id = hook.id.clone();
        let status = status.to_owned();
        let recorded = self
            .store
            .run(move |store| store.record_hook_run(&hook_id, seq, &status, error.as_deref(), 0))
            .await;
        if let Err(error) = recorded
            && error.code != slateyard_model::ErrorCode::AlreadyExists
        {
            tracing::warn!(hook = %hook.name, error = %error.message, "cannot record the hook run");
        }
    }

    /// Run one hook's pinned revision on an event, acting as `hook:<name>`.
    async fn run_hook(&self, hook: &Hook, event: &HookEvent) -> Result<(), ApiError> {
        let ctx = WriteContext::new(format!("hook:{}", hook.name)).map_err(|e| core_error(&e))?;
        let board_id = hook.board_id.clone();
        let board = self
            .store
            .run(move |store| store.list_boards())
            .await?
            .into_iter()
            .find(|board| board.id == board_id)
            .ok_or_else(|| invalid(format!("the board of hook `{}` is gone", hook.name)))?
            .name;
        let (bundle_board, script, revision) = (
            board.clone(),
            hook.script_name.clone(),
            hook.script_revision,
        );
        let bundle = self
            .store
            .run(move |store| store.load_script_bundle(&bundle_board, &script, Some(revision)))
            .await?;
        let prepared = prepare(bundle)?;
        if prepared.digest != hook.script_digest {
            return Err(internal(format!(
                "hook `{}` was approved for a different source of {}@{}",
                hook.name, hook.script_name, hook.script_revision
            )));
        }
        let input =
            serde_json::to_value(&event.event).map_err(|error| internal(error.to_string()))?;
        let executed = self
            .execute(&board, ctx.actor(), &prepared, input.clone())
            .await?;
        let plan = ApplyScriptPlan {
            board,
            script_name: prepared.name,
            requested_revision: Some(prepared.revision),
            args: input,
            proof: None,
            script_revision: prepared.revision,
            script_digest: prepared.digest,
            result: executed.plan.result,
            mutations: executed.plan.mutations,
            pinned_schemas: executed.pinned_schemas,
            hook: Some(HookTrigger {
                hook_id: hook.id.clone(),
                event_seq: event.event.seq,
                ancestry: event.ancestry.clone(),
            }),
            snapshot_cursor: Some(executed.cursor),
        };
        let applied = self
            .store
            .run(move |store| store.apply_script_plan(&ctx, &plan))
            .await?;
        tracing::info!(
            hook = %hook.name,
            seq = %event.event.seq,
            cards = applied.cards.len(),
            "hook ran"
        );
        self.finish_plan(&applied).await;
        Ok(())
    }

    /// Register a hook pinned to a runnable revision.
    pub(super) async fn add_hook(
        &self,
        ctx: WriteContext,
        input: AddHook,
    ) -> Result<Response, ApiError> {
        let hook = self
            .store
            .run(move |store| store.add_hook(&ctx, &input))
            .await?;
        Ok(Response::Hook { hook })
    }

    /// Doctor probe: run a trivial script in a fresh worker.
    pub(super) async fn lua_worker_check(&self) -> DoctorCheck {
        let worker: PathBuf = self.lua_worker.clone();
        let display = worker.display().to_string();
        let context = ExecutionContext {
            actor: "doctor".to_owned(),
            now_ms: self.clock.now().utc_ms,
            entry_name: "doctor.probe".to_owned(),
            entry_source: "return function(input)\n\treturn { ok = input.ping }\nend\n".to_owned(),
            libraries: BTreeMap::new(),
            input: json!({ "ping": true }),
            limits: ExecutionLimits::default(),
        };
        let outcome =
            blocking(move || WorkerSupervisor::execute(&worker, &context, &NoSnapshot)).await;
        check(
            "lua_worker",
            match outcome {
                Ok(Ok(plan)) if plan.result == json!({ "ok": true }) => {
                    Ok(format!("{display} ran a probe script"))
                }
                Ok(Ok(plan)) => Err(format!(
                    "{display} returned an unexpected probe result: {}",
                    plan.result
                )),
                Ok(Err(error)) => Err(format!("{display}: {error}")),
                Err(error) => Err(error.message),
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hook_id(raw: &str) -> HookId {
        HookId::new(raw).expect("hook id")
    }

    #[test]
    fn hooks_never_rerun_in_their_own_chain_and_chains_stop_at_the_depth_limit() {
        let a = hook_id("01J0000000000000000000000A");
        let b = hook_id("01J0000000000000000000000B");
        assert_eq!(hook_gate(&CausalAncestry::default(), &a), None);

        let after_a = CausalAncestry {
            depth: 1,
            hooks: vec![a.clone()],
        };
        assert!(hook_gate(&after_a, &a).is_some_and(|reason| reason.contains("causal chain")));
        assert_eq!(hook_gate(&after_a, &b), None);

        let deep = CausalAncestry {
            depth: MAX_HOOK_DEPTH,
            hooks: vec![
                hook_id("01J0000000000000000000000C"),
                hook_id("01J0000000000000000000000D"),
                hook_id("01J0000000000000000000000E"),
            ],
        };
        assert!(hook_gate(&deep, &b).is_some_and(|reason| reason.contains("depth limit")));
        let below = CausalAncestry {
            depth: MAX_HOOK_DEPTH.saturating_sub(1),
            ..deep
        };
        assert_eq!(hook_gate(&below, &b), None);
    }
}
