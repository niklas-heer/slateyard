//! Core `SQLite` board store and fenced lease state machine.
//!
//! [`BoardStore`] is the single authority for board state and thread ownership. Every
//! mutation, its event records, and any external effect intents it creates commit in one
//! `BEGIN IMMEDIATE` transaction. Time and identifiers come from the injected
//! [`slateyard_model::Clock`] and [`slateyard_model::IdSource`], which keeps the lease
//! state machine deterministic under simulation.

pub mod clock;
pub mod cron;
pub mod error;
pub mod schemas;
mod store;
pub mod types;

pub use clock::SystemClock;
pub use error::{CoreError, CoreResult};
pub use store::{
    BoardStore, DEFAULT_FLEET_EVENTS, DEFAULT_FLEET_THREADS, MAX_BUNDLE_SOURCE_BYTES,
    MAX_FLEET_THREADS, MAX_HOOK_RUN_PAGE, MAX_LISTED_RUN_OUTPUT_BYTES, MAX_PLAN_MUTATIONS,
    MAX_SCHEDULE_EVERY_SECS, MAX_SCHEDULE_RUN_PAGE, ReadSnapshot, SCHEDULE_PAUSED, SCHEMA_VERSION,
};
pub use types::{
    ActiveLease, AddHook, AddLatchrunAlias, AddSchedule, AddSchema, Admission, AdmitLatchrunExec,
    ApplyScriptPlan, AttemptRecord, AttentionItem, AttentionKind, BoardInit,
    CIRCUIT_BREAKER_THRESHOLD, CancelThread, Cancelled, CardPosted, CausalAncestry, ClaimThread,
    Claimed, CompleteLatchrunExec, CreateChannel, CreateThread, CreateThreadResult,
    DueScheduleTick, EventQuery, FleetEvent, FleetEventList, FleetThread, FleetThreadList,
    HookEvent, HookList, HookTrigger, InitBoard, LabelThread, LatchrunAdmission, LatchrunCompleted,
    LatchrunCompletion, PlanApplied, PostCard, PublishScript, ReconcileReport, ReleaseLease,
    Released, RenewLease, Renewed, ReopenThread, RestoreReport, SYSTEM_ACTOR, ScheduleList,
    ScheduleTrigger, ScriptBundle, ScriptDetail, SeededScript, StatusSnapshot, SweepReport,
    ThreadDetail, ThreadFilter, ThreadList, WriteContext,
};
