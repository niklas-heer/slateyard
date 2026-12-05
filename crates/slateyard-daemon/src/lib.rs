//! Slateyard daemon library and server runtime.
//!
//! The daemon owns the board database through a single-writer actor thread, serves the
//! newline-delimited JSON protocol from `slateyard-api` on a private Unix socket, and runs
//! Git worktree and tmux effects outside every `SQLite` transaction.

mod config;
mod error;
mod server;
mod service;
mod store;

use std::future::Future;

pub use config::{
    DATABASE_FILE, DEFAULT_SWEEP_INTERVAL_MS, DaemonArgs, DaemonConfig, FALLBACK_ACTOR,
    WORKTREES_DIR, default_actor,
};
pub use error::DaemonError;
pub use server::{Daemon, MAX_REQUEST_BYTES};

/// Start a daemon and serve until a `shutdown` request arrives or `stop` completes.
///
/// # Errors
/// Returns an error if the daemon cannot start or shut down cleanly.
pub async fn run(config: DaemonConfig, stop: impl Future<Output = ()>) -> Result<(), DaemonError> {
    Daemon::start(config).await?.serve(stop).await
}
