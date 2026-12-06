//! Slateyard daemon library and server runtime.
//!
//! The daemon owns the board database through a single-writer actor thread, serves the
//! newline-delimited JSON protocol from `slateyard-api` on a private Unix socket, and runs
//! Git worktree and tmux effects outside every `SQLite` transaction. Lua scripts run in the
//! confined `slateyard-lua-worker` against a read-only snapshot; their plans commit in one
//! transaction, and a background dispatcher runs approved hooks on new events.

mod catalog;
mod config;
mod error;
mod server;
mod service;
mod store;

use std::future::Future;

pub use catalog::{BUILTIN_SCRIPTS, BuiltinScript};
pub use config::{
    DATABASE_FILE, DEFAULT_SWEEP_INTERVAL_MS, DaemonArgs, DaemonConfig, FALLBACK_ACTOR,
    LUA_WORKER_BINARY, WORKTREES_DIR, default_actor, default_lua_worker,
};
pub use error::DaemonError;
pub use server::{Daemon, MAX_REQUEST_BYTES};
pub use service::LatchrunHandle;
pub use slateyard_latchrun::{LatchrunClient, MockLatchrunClient, UnixLatchrunClient};

/// Start a daemon and serve until a `shutdown` request arrives or `stop` completes.
///
/// # Errors
/// Returns an error if the daemon cannot start or shut down cleanly.
pub async fn run(config: DaemonConfig, stop: impl Future<Output = ()>) -> Result<(), DaemonError> {
    Daemon::start(config).await?.serve(stop).await
}
