//! Lua 5.4 package checks, sandboxed evaluation, and the confined worker for Slateyard scripts.
//!
//! - [`validate`] checks package names, formatting (`StyLua`), lints (`selene`), static
//!   `require` dependencies, and dependency graph locking at publish time.
//! - [`sandbox`] evaluates a script in a fresh, limited Lua 5.4 VM and returns a
//!   [`ScriptPlan`](slateyard_model::ScriptPlan) of proposed mutations.
//! - [`worker`] runs the sandbox in the confined `slateyard-lua-worker` subprocess and
//!   supervises it over a newline-delimited JSON stdio protocol.

mod error;
pub mod sandbox;
pub mod validate;
pub mod worker;

pub use error::LuaRuntimeError;
pub use sandbox::{
    ExecutionContext, ExecutionLimits, ScriptContext, SnapshotQuery, SnapshotReader, SnapshotReply,
    TriggerContext, run_script,
};
pub use validate::{
    LOCAL_PREFIX, LockedGraph, ModuleRequest, ResolvedModule, ValidatedPackage, ValidationError,
    format_lua, source_digest, validate_package, validate_package_address, validate_package_name,
    verify_dependency_graph,
};
pub use worker::{WorkerError, WorkerInit, WorkerMessage, WorkerSupervisor};

/// Name of the host API module served by `require("slateyard")`.
pub const HOST_MODULE: &str = "slateyard";

/// Globals removed from the sandbox and from the lint standard library.
pub const REMOVED_GLOBALS: &[&str] = &[
    "os",
    "io",
    "debug",
    "load",
    "loadfile",
    "dofile",
    "collectgarbage",
    "package",
    "coroutine",
    "print",
    "warn",
];
