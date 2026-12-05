//! Core `SQLite` board store and fenced lease state machine.
//!
//! [`BoardStore`] is the single authority for board state and thread ownership. Every
//! mutation, its event records, and any external effect intents it creates commit in one
//! `BEGIN IMMEDIATE` transaction. Time and identifiers come from the injected
//! [`slateyard_model::Clock`] and [`slateyard_model::IdSource`], which keeps the lease
//! state machine deterministic under simulation.

pub mod clock;
pub mod error;
pub mod schemas;
mod store;
pub mod types;

pub use clock::SystemClock;
pub use error::{CoreError, CoreResult};
pub use store::{BoardStore, MAX_HOOK_RUN_PAGE, ReadSnapshot, SCHEMA_VERSION};
pub use types::{
    ActiveLease, AddHook, AddSchema, Admission, ApplyScriptPlan, AttemptRecord, AttentionItem,
    AttentionKind, BoardInit, CardPosted, CausalAncestry, ClaimThread, Claimed, CreateChannel,
    CreateThread, EventQuery, HookEvent, HookList, HookTrigger, InitBoard, LabelThread,
    PlanApplied, PostCard, PublishScript, ReconcileReport, ReleaseLease, Released, RenewLease,
    Renewed, RestoreReport, SYSTEM_ACTOR, ScriptBundle, ScriptDetail, StatusSnapshot, SweepReport,
    ThreadDetail, ThreadFilter, ThreadList, WriteContext,
};
