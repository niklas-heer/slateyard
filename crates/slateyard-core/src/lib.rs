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
pub use store::{BoardStore, SCHEMA_VERSION};
pub use types::{
    ActiveLease, AddSchema, Admission, AttemptRecord, AttentionItem, AttentionKind, BoardInit,
    CardPosted, ClaimThread, Claimed, CreateChannel, CreateThread, EventQuery, InitBoard,
    LabelThread, PostCard, ReconcileReport, ReleaseLease, Released, RenewLease, Renewed,
    RestoreReport, SYSTEM_ACTOR, StatusSnapshot, SweepReport, ThreadDetail, ThreadFilter,
    ThreadList, WriteContext,
};
