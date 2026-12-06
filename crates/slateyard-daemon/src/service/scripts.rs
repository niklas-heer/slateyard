//! Lua script publishing, script runs, and the background hook dispatcher.
//!
//! A run never holds the writer: the confined worker evaluates the script against a
//! read-only snapshot on Tokio's blocking pool, card payloads are checked against the
//! snapshot's schemas, and only then does the store commit the whole plan in one
//! transaction. A dry run stops before the commit and returns the plan.
//!
//! Hooks and schedules load their script by the exact revision ID they pinned, so a later
//! publish under the same address never changes what they run.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Value, json};
use slateyard_api::{ApiError, DoctorCheck, Response};
use slateyard_core::schemas::validate_payload;
use slateyard_core::{
    AddHook, ApplyScriptPlan, BoardStore, CausalAncestry, CoreError, HookEvent, HookTrigger,
    MAX_PLAN_MUTATIONS, PlanApplied, PublishScript, ReadSnapshot, ScriptBundle, ThreadFilter,
    WriteContext,
};
use slateyard_lua::{
    ExecutionContext, ExecutionLimits, LockedGraph, LuaRuntimeError, ModuleRequest, ResolvedModule,
    ScriptContext, SnapshotQuery, SnapshotReader, SnapshotReply, TriggerContext, ValidationError,
    WorkerSupervisor, format_lua, source_digest, validate_package, verify_dependency_graph,
};
use slateyard_model::{
    Clock, ErrorCode, EventSeq, Hook, HookId, LeaseProof, ProposedMutation, STD_SCRIPT_PREFIX,
    SchemaId, ScriptKind, ScriptPlan, ScriptRevisionId,
};

use super::{Service, blocking, check};
use crate::catalog::BUILTIN_SCRIPTS;
use crate::error::{core_error, internal, invalid};

/// Longest chain of hooks triggered by hooks: an event at this depth triggers nothing.
pub const MAX_HOOK_DEPTH: u32 = 3;

/// Most hooks one event may trigger; the rest are recorded as skipped.
const MAX_HOOKS_PER_EVENT: usize = 16;

/// Events the dispatcher reads per store round trip.
const HOOK_EVENT_PAGE: usize = 64;

/// Times a hook re-reads the board and runs again when the board changed while it ran.
pub(super) const HOOK_CONFLICT_ATTEMPTS: u32 = 3;

/// A `RunScript` request after the writer identity was resolved.
#[derive(Debug)]
pub(super) struct RunRequest {
    pub board: String,
    pub name: String,
    pub revision: Option<u32>,
    pub args: Value,
    pub proof: Option<LeaseProof>,
    pub dry_run: bool,
}

/// A `PublishScript` request.
#[derive(Debug)]
pub(super) struct PublishRequest {
    pub board: Option<String>,
    pub name: String,
    pub kind: ScriptKind,
    pub source: String,
    pub format: bool,
}

/// A digest-checked revision ready to run.
#[derive(Debug, Clone)]
pub(super) struct Prepared {
    pub(super) name: String,
    pub(super) revision: u32,
    pub(super) revision_id: ScriptRevisionId,
    pub(super) digest: String,
    source: String,
    libraries: BTreeMap<String, String>,
}

/// What a worker run produced, checked against the snapshot it read.
#[derive(Debug)]
pub(super) struct Executed {
    pub(super) plan: ScriptPlan,
    pub(super) pinned_schemas: BTreeMap<String, SchemaId>,
    pub(super) cursor: EventSeq,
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
                external_key,
            } => self
                .0
                .threads(&ThreadFilter {
                    channel,
                    state,
                    label,
                    external_key,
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
            SnapshotQuery::Projects => self.0.projects().map(SnapshotReply::Projects),
            SnapshotQuery::FleetThreads { state, limit } => self
                .0
                .fleet_threads(state, limit)
                .map(SnapshotReply::FleetThreads),
        };
        match answer {
            Ok(reply) => Ok(reply),
            // An unknown thread, or a project read in a run without a project, is the
            // script's problem: it becomes a Lua error it can handle.
            Err(error @ (CoreError::NotFound { .. } | CoreError::InvalidInput(_))) => {
                Ok(SnapshotReply::Error(error.to_string()))
            }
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
pub(super) fn prepare(bundle: ScriptBundle) -> Result<Prepared, ApiError> {
    if bundle.package.kind != ScriptKind::Runnable {
        return Err(invalid(format!(
            "`{}` is a library; only runnable packages can run",
            bundle.package.name
        )));
    }
    if bundle.libraries.len() != bundle.revision.dependencies.len() {
        return Err(internal(format!(
            "{}@{} locks {} libraries but {} were loaded",
            bundle.revision.name,
            bundle.revision.revision,
            bundle.revision.dependencies.len(),
            bundle.libraries.len()
        )));
    }
    // Each library must be exactly the revision the entry locked: its source must hash to
    // both its own recorded digest and the digest in the entry's lock. The lock names the
    // library as the source's `require` does, which is how the sandbox looks it up.
    let mut libraries = BTreeMap::new();
    for (lock, library) in bundle.revision.dependencies.iter().zip(&bundle.libraries) {
        let actual = source_digest(&library.source);
        let other_revision = lock
            .revision_id
            .as_ref()
            .is_some_and(|id| id != &library.id);
        if other_revision || library.revision != lock.revision || actual != lock.digest {
            return Err(internal(format!(
                "library {}@{} does not match the lock of {}@{}",
                library.name, library.revision, bundle.revision.name, bundle.revision.revision
            ))
            .with_details(json!({
                "name": lock.name,
                "revision": lock.revision,
                "locked": lock.digest,
                "actual": actual,
            })));
        }
        libraries.insert(lock.name.clone(), library.source.clone());
    }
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
    Ok(Prepared {
        name: bundle.revision.name,
        revision: bundle.revision.revision,
        revision_id: bundle.revision.id,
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

/// Find one library a dependency graph names: by its exact revision ID when the lock has
/// one, else by address from the publishing scope. A lock written before workspace packages
/// existed names a project-local package without the `local:` prefix, so the store resolves
/// it inside the owning project first, exactly as it does when it verifies the lock. The
/// import alias stays `lock.name` either way.
fn find_library(
    store: &BoardStore,
    board: Option<&str>,
    request: ModuleRequest<'_>,
) -> Result<slateyard_core::ScriptDetail, CoreError> {
    match request {
        ModuleRequest::Latest(package) => store.get_script_revision(board, package, None),
        ModuleRequest::Locked(lock) => lock.revision_id.as_ref().map_or_else(
            || store.resolve_script_lock(board, lock),
            |id| store.script_revision_by_id(id),
        ),
    }
}

/// Lock the dependencies `requires` names for package `name`, published from `board`
/// (`None` for a workspace package): direct requirements resolve to their latest library
/// revision, and each library contributes exactly the revisions it locked itself. Every
/// lock records the exact revision ID. Runs on the store thread so every lookup reads the
/// store directly.
fn lock_dependencies(
    store: &BoardStore,
    board: Option<&str>,
    name: &str,
    requires: &[String],
) -> Result<LockedGraph, ApiError> {
    let mut failure: Option<ApiError> = None;
    let graph = verify_dependency_graph(name, requires, |request| {
        let package = request.name().to_owned();
        match find_library(store, board, request) {
            Ok(detail) if detail.package.kind == ScriptKind::Library => Some(ResolvedModule {
                name: package,
                revision_id: Some(detail.revision.id),
                revision: detail.revision.revision,
                digest: detail.revision.digest,
                source: detail.revision.source,
                dependencies: detail.revision.dependencies,
            }),
            Ok(_) => {
                failure.get_or_insert_with(|| {
                    invalid(format!(
                        "`{name}` requires `{package}`, which is a runnable package; only \
                         libraries can be required"
                    ))
                });
                None
            }
            Err(CoreError::NotFound { .. }) => None,
            Err(error) => {
                failure.get_or_insert_with(|| core_error(&error));
                None
            }
        }
    });
    match (failure, graph) {
        (Some(failure), _) => Err(failure),
        (None, Ok(graph)) => Ok(graph),
        (None, Err(error)) => Err(validation_error(&error)),
    }
}

impl Service {
    /// Run every publish check on a source without publishing it, after formatting it with
    /// `StyLua` when asked.
    pub(super) async fn check_script(
        &self,
        name: String,
        source: String,
        format: bool,
    ) -> Result<Response, ApiError> {
        not_reserved(&name)?;
        // Formatting and lint checks are CPU work; keep them off the async workers.
        blocking(move || {
            let source = if format {
                format_lua(&source).map_err(|error| validation_error(&error))?
            } else {
                source
            };
            let validated =
                validate_package(&name, &source).map_err(|error| validation_error(&error))?;
            Ok(Response::ScriptChecked {
                name: validated.name,
                digest: validated.digest,
                dependencies: validated.dependencies,
                formatted: format.then_some(source),
            })
        })
        .await?
    }

    /// Validate, lock dependencies, and publish the next revision of a package: a
    /// workspace package (`board: None`) or a project-local one.
    pub(super) async fn publish_script(
        &self,
        ctx: WriteContext,
        request: PublishRequest,
    ) -> Result<Response, ApiError> {
        // Refuse a reserved name before formatting or linting, so the reason is the name.
        not_reserved(&request.name)?;
        let source = if request.format {
            let raw = request.source;
            blocking(move || format_lua(&raw))
                .await?
                .map_err(|error| validation_error(&error))?
        } else {
            request.source
        };
        let mut input = PublishScript {
            board: request.board,
            name: request.name,
            kind: request.kind,
            source,
            digest: String::new(),
            dependencies: Vec::new(),
        };
        // An identical retry returns the first revision without re-resolving libraries,
        // which may have changed since.
        let (receipt_ctx, receipt_input) = (ctx.clone(), input.clone());
        if let Some(revision) = self
            .store
            .run(move |store| store.publish_receipt(&receipt_ctx, &receipt_input))
            .await?
        {
            return Ok(Response::ScriptPublished {
                revision,
                board: input.board,
            });
        }
        let (checked_name, checked_source) = (input.name.clone(), input.source.clone());
        let validated = blocking(move || validate_package(&checked_name, &checked_source))
            .await?
            .map_err(|error| validation_error(&error))?;
        let (board_name, package) = (input.board.clone(), input.name.clone());
        let graph = self
            .store
            .call(move |store| {
                lock_dependencies(
                    store,
                    board_name.as_deref(),
                    &package,
                    &validated.dependencies,
                )
            })
            .await??;
        input.digest = validated.digest;
        input.dependencies = graph.dependencies;
        let board = input.board.clone();
        let revision = self
            .store
            .run(move |store| store.publish_script_revision(&ctx, &input))
            .await?;
        Ok(Response::ScriptPublished { revision, board })
    }

    /// Seed the built-in `std.*` packages into the workspace. Unchanged sources publish
    /// nothing; a changed source publishes the next revision.
    ///
    /// # Errors
    /// Returns an error if a built-in fails its publish checks or cannot be stored.
    pub async fn seed_catalog(&self) -> Result<(), ApiError> {
        for script in BUILTIN_SCRIPTS {
            let validated = blocking(move || validate_package(script.name, script.source))
                .await?
                .map_err(|error| validation_error(&error))?;
            let input = PublishScript {
                board: None,
                name: script.name.to_owned(),
                kind: ScriptKind::Runnable,
                source: script.source.to_owned(),
                digest: validated.digest,
                dependencies: Vec::new(),
            };
            let seeded = self
                .store
                .run(move |store| store.seed_builtin_script(&input))
                .await?;
            if seeded.published {
                tracing::info!(
                    script = script.name,
                    revision = seeded.revision.revision,
                    "seeded built-in script"
                );
            }
        }
        Ok(())
    }

    /// Run a runnable package in the worker and commit its plan atomically. A dry run
    /// returns the plan the script proposes and writes nothing.
    pub(super) async fn run_script(
        &self,
        ctx: WriteContext,
        request: RunRequest,
    ) -> Result<Response, ApiError> {
        if request.dry_run {
            return self.dry_run_script(&ctx, request).await;
        }
        let key = ApplyScriptPlan {
            board: request.board.clone(),
            script_name: request.name.clone(),
            requested_revision: request.revision,
            args: request.args.clone(),
            proof: request.proof.clone(),
            ..ApplyScriptPlan::default()
        };
        // An identical retry returns the first outcome without running the script again.
        let receipt_ctx = ctx.clone();
        if let Some(applied) = self
            .store
            .run(move |store| store.script_run_receipt(&receipt_ctx, &key))
            .await?
        {
            return Ok(ran(
                applied.script_name,
                applied.script_revision,
                applied.plan,
                applied.cards,
            ));
        }
        let prepared = self.load_prepared(&request).await?;
        let executed = self
            .execute(
                Some(&request.board),
                ctx.actor(),
                &prepared,
                request.args.clone(),
                manual_context(&request.board),
            )
            .await?;
        let input = ApplyScriptPlan {
            board: request.board,
            script_name: prepared.name,
            requested_revision: request.revision,
            args: request.args,
            proof: request.proof,
            script_revision: prepared.revision,
            script_revision_id: Some(prepared.revision_id),
            script_digest: prepared.digest,
            result: executed.plan.result,
            mutations: executed.plan.mutations,
            pinned_schemas: executed.pinned_schemas,
            hook: None,
            schedule: None,
            expected_board_seq: Some(executed.cursor),
        };
        let applied = self
            .store
            .run(move |store| store.apply_script_plan(&ctx, &input))
            .await?;
        self.finish_plan(&applied).await;
        Ok(ran(
            applied.script_name,
            applied.script_revision,
            applied.plan,
            applied.cards,
        ))
    }

    /// Load and check the revision a `RunScript` request names.
    async fn load_prepared(&self, request: &RunRequest) -> Result<Prepared, ApiError> {
        let (board, name, revision) = (
            request.board.clone(),
            request.name.clone(),
            request.revision,
        );
        let bundle = self
            .store
            .run(move |store| store.load_script_bundle(Some(&board), &name, revision))
            .await?;
        prepare(bundle)
    }

    /// Evaluate a script against a pinned snapshot and return its plan without committing
    /// it. Proposed cards are still checked against the snapshot's schemas.
    async fn dry_run_script(
        &self,
        ctx: &WriteContext,
        request: RunRequest,
    ) -> Result<Response, ApiError> {
        let prepared = self.load_prepared(&request).await?;
        let executed = self
            .execute(
                Some(&request.board),
                ctx.actor(),
                &prepared,
                request.args,
                manual_context(&request.board),
            )
            .await?;
        if executed.plan.mutations.len() > MAX_PLAN_MUTATIONS {
            return Err(invalid(format!(
                "the plan proposes {} mutations; at most {MAX_PLAN_MUTATIONS} can commit",
                executed.plan.mutations.len()
            )));
        }
        Ok(Response::ScriptRan {
            name: prepared.name,
            revision: prepared.revision,
            plan: executed.plan,
            cards_posted: Vec::new(),
            mutations_applied: 0,
            dry_run: true,
        })
    }

    /// Effects of a committed plan run outside `SQLite`: released leases drop their proof
    /// files and stop their runner sessions.
    pub(super) async fn finish_plan(&self, applied: &PlanApplied) {
        for attempt in &applied.released {
            self.forget_proof(&attempt.attempt_id);
        }
        self.run_stops(&applied.effects).await;
    }

    /// Evaluate a prepared revision in a fresh worker against a pinned read-only snapshot
    /// of one project (or, with `board: None`, the whole workspace), then check its proposed
    /// cards against that snapshot's schemas.
    pub(super) async fn execute(
        &self,
        board: Option<&str>,
        actor: &str,
        prepared: &Prepared,
        input: Value,
        script_context: ScriptContext,
    ) -> Result<Executed, ApiError> {
        let db_path = self.db_path.clone();
        let worker = self.lua_worker.clone();
        let clock = Arc::clone(&self.clock);
        let board = board.map(str::to_owned);
        let actor = actor.to_owned();
        let prepared = prepared.clone();
        blocking(move || {
            let snapshot = ReadSnapshot::open(&db_path, board.as_deref(), clock.now())
                .map_err(|e| core_error(&e))?;
            let context = ExecutionContext {
                actor,
                now_ms: snapshot.now().utc_ms,
                entry_name: prepared.name,
                entry_source: prepared.source,
                libraries: prepared.libraries,
                input,
                limits: ExecutionLimits::default(),
                context: script_context,
            };
            let plan = WorkerSupervisor::execute(&worker, &context, &SnapshotAdapter(&snapshot))
                .map_err(|error| lua_error(&error))?;
            let pinned_schemas = if snapshot.board().is_some() {
                pin_schemas(&snapshot, &plan)?
            } else {
                BTreeMap::new()
            };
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
        // Hooks act on a project's events, so fleet-wide events never trigger one.
        let Some(board_id) = event.event.board_id.clone() else {
            return Ok(());
        };
        let kind = event.event.kind.clone();
        let channel = event.event.channel_name.clone();
        let event_seq = event.event.seq;
        let payload = event.event.payload.clone();
        // Project, card type, and label filters are checked here, before any worker runs.
        let hooks = self
            .store
            .run(move |store| {
                store.list_matching_hooks(&board_id, &kind, channel.as_deref(), event_seq, &payload)
            })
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
                self.record_run(&hook, seq, "skipped", Some(reason)).await?;
                continue;
            }
            if let Err(error) = self.run_hook(&hook, event).await {
                if error.code == ErrorCode::AlreadyExists {
                    continue;
                }
                tracing::warn!(hook = %hook.name, seq = %seq, error = %error.message, "hook failed");
                self.record_run(&hook, seq, "failed", Some(error.message))
                    .await?;
            }
        }
        Ok(())
    }

    /// Durably record a failed or skipped hook run.
    ///
    /// # Errors
    /// Returns the store error unless the run was already recorded, so the dispatcher stops
    /// before advancing its cursor past an event whose runs are not all on disk.
    async fn record_run(
        &self,
        hook: &Hook,
        seq: EventSeq,
        status: &str,
        error: Option<String>,
    ) -> Result<(), ApiError> {
        let hook_id = hook.id.clone();
        let status = status.to_owned();
        let recorded = self
            .store
            .run(move |store| store.record_hook_run(&hook_id, seq, &status, error.as_deref(), 0))
            .await;
        match recorded {
            Ok(_) => Ok(()),
            Err(error) if error.code == ErrorCode::AlreadyExists => Ok(()),
            Err(error) => {
                tracing::warn!(hook = %hook.name, error = %error.message, "cannot record the hook run");
                Err(error)
            }
        }
    }

    /// Run one hook's pinned revision on an event, acting as `hook:<name>` on the
    /// triggering event's project (a workspace hook runs on whichever project triggered it).
    async fn run_hook(&self, hook: &Hook, event: &HookEvent) -> Result<(), ApiError> {
        let ctx = WriteContext::new(format!("hook:{}", hook.name)).map_err(|e| core_error(&e))?;
        let board_id = event
            .event
            .board_id
            .clone()
            .ok_or_else(|| invalid("hooks only run on project events"))?;
        let board = self
            .store
            .run(move |store| store.list_boards())
            .await?
            .into_iter()
            .find(|board| board.id == board_id)
            .ok_or_else(|| invalid(format!("the project of event {} is gone", event.event.seq)))?
            .name;
        let revision_id = hook.script_revision_id.clone();
        let bundle = self
            .store
            .run(move |store| store.load_script_bundle_by_id(&revision_id))
            .await?;
        let prepared = prepare(bundle)?;
        if prepared.digest != hook.script_digest || prepared.revision_id != hook.script_revision_id
        {
            return Err(internal(format!(
                "hook `{}` was approved for a different source of {}@{}",
                hook.name, hook.script_name, hook.script_revision
            )));
        }
        let input =
            serde_json::to_value(&event.event).map_err(|error| internal(error.to_string()))?;
        let mut attempt = 1;
        loop {
            match self
                .run_hook_once(hook, event, &ctx, &board, &prepared, &input)
                .await
            {
                Err(error)
                    if error.code == ErrorCode::RequestConflict
                        && attempt < HOOK_CONFLICT_ATTEMPTS =>
                {
                    tracing::debug!(hook = %hook.name, attempt, "board changed while the hook ran; retrying");
                    attempt = attempt.saturating_add(1);
                }
                outcome => return outcome,
            }
        }
    }

    /// Evaluate a hook against a fresh snapshot and commit its plan.
    async fn run_hook_once(
        &self,
        hook: &Hook,
        event: &HookEvent,
        ctx: &WriteContext,
        board: &str,
        prepared: &Prepared,
        input: &Value,
    ) -> Result<(), ApiError> {
        let context = ScriptContext {
            project: Some(board.to_owned()),
            trigger: TriggerContext {
                kind: "hook".to_owned(),
                name: Some(hook.name.clone()),
                event_kind: Some(event.event.kind.clone()),
                mode: None,
            },
            read_only: false,
        };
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
            hook: Some(HookTrigger {
                hook_id: hook.id.clone(),
                event_seq: event.event.seq,
                ancestry: event.ancestry.clone(),
            }),
            schedule: None,
            expected_board_seq: Some(executed.cursor),
        };
        let ctx = ctx.clone();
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

    /// Register a hook pinned to a runnable revision (pending approval unless an operator
    /// adds it).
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
            context: ScriptContext::default(),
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

/// The response of a committed script run.
fn ran(
    name: String,
    revision: u32,
    plan: ScriptPlan,
    cards_posted: Vec<slateyard_model::Card>,
) -> Response {
    let mutations_applied = u32::try_from(plan.mutations.len()).unwrap_or(u32::MAX);
    Response::ScriptRan {
        name,
        revision,
        plan,
        cards_posted,
        mutations_applied,
        dry_run: false,
    }
}

/// Context of a run started by hand on `board`.
fn manual_context(board: &str) -> ScriptContext {
    ScriptContext {
        project: Some(board.to_owned()),
        trigger: TriggerContext {
            kind: "manual".to_owned(),
            ..TriggerContext::default()
        },
        read_only: false,
    }
}

/// Refuse a `std.*` name: those belong to the starter catalog the daemon seeds.
fn not_reserved(name: &str) -> Result<(), ApiError> {
    if name.starts_with(STD_SCRIPT_PREFIX) {
        return Err(invalid(format!(
            "`{STD_SCRIPT_PREFIX}*` is reserved for the built-in starter packages; choose another \
             name"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hook_id(raw: &str) -> HookId {
        HookId::new(raw).expect("hook id")
    }

    #[test]
    fn legacy_locks_find_the_project_library_before_a_same_named_workspace_one() {
        use slateyard_core::{InitBoard, SystemClock};
        use slateyard_model::{LockedDependency, ScriptKind, SystemIdSource};

        let mut store =
            BoardStore::open_in_memory(Arc::new(SystemClock::new()), Arc::new(SystemIdSource))
                .expect("store");
        let ctx = WriteContext::new("agent").expect("context");
        store
            .init_board(
                &ctx,
                &InitBoard {
                    name: "demo".into(),
                    repo_root: None,
                    git_common_dir: None,
                    default_channel: None,
                },
            )
            .expect("board");
        let mut publish = |board: Option<&str>, source: &str| {
            store
                .publish_script_revision(
                    &ctx,
                    &PublishScript {
                        board: board.map(str::to_owned),
                        name: "lib.shared".into(),
                        kind: ScriptKind::Library,
                        source: source.into(),
                        digest: source_digest(source),
                        dependencies: Vec::new(),
                    },
                )
                .expect("publish")
        };
        let local = publish(Some("demo"), "return { from = \"project\" }\n");
        let shared = publish(None, "return {}\n");
        assert_eq!(shared.revision, local.revision);

        let legacy = LockedDependency {
            name: "lib.shared".into(),
            revision: local.revision,
            digest: local.digest.clone(),
            revision_id: None,
        };
        let found = find_library(&store, Some("demo"), ModuleRequest::Locked(&legacy))
            .expect("legacy lock");
        assert_eq!(found.revision, local);
        // A lock with an exact ID is taken as is, whatever alias it imports under.
        let exact = LockedDependency {
            name: "alias".into(),
            revision_id: Some(shared.id.clone()),
            ..legacy
        };
        let found =
            find_library(&store, Some("demo"), ModuleRequest::Locked(&exact)).expect("exact lock");
        assert_eq!(found.revision, shared);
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
