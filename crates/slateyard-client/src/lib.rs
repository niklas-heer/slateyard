//! Typed local Unix-socket client shared by the Slateyard CLI and desktop UI.
//!
//! The wire format is one newline-terminated JSON
//! [`RequestEnvelope`](slateyard_api::RequestEnvelope) per connection, answered by one
//! newline-terminated JSON [`ResponseEnvelope`](slateyard_api::ResponseEnvelope).

mod client;
pub mod paths;
mod types;

pub use client::{ClientError, MAX_RESPONSE_BYTES, SlateyardClient};
pub use paths::{
    default_data_dir, default_socket_path, discover_lease_proof, find_repo_config,
    parse_lease_proof, read_lease_proof,
};
pub use types::{
    AddHookParams, AddLatchrunAliasParams, AddScheduleParams, AttachInfo, BoardInit, CardPosted,
    ClaimParams, Claimed, CreateThreadParams, ExecLatchrunParams, FleetEventList, FleetThreadList,
    HookList, InitBoardParams, LatchrunExec, ListEventsParams, Pong, PostCardParams, Released,
    Renewed, RunScriptParams, ScheduleList, ScriptCheck, ScriptDetail, ScriptRun,
    SessionMessageSent, StatusSnapshot, ThreadCreated, ThreadDetail, ThreadFilter, ThreadList,
    WaitParams,
};
