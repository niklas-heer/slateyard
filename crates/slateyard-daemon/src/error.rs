//! Startup errors and conversions into wire errors.

use std::io;
use std::path::PathBuf;

use slateyard_api::ApiError;
use slateyard_core::CoreError;
use slateyard_model::ErrorCode;
use slateyard_workbench::WorkbenchError;
use thiserror::Error;

/// Errors that stop the daemon from starting or serving.
#[derive(Debug, Error)]
pub enum DaemonError {
    /// Another daemon already answers on the socket.
    #[error("a slateyard daemon is already running on {}", path.display())]
    AlreadyRunning {
        /// Socket path that answered.
        path: PathBuf,
    },
    /// Another daemon holds the database lock.
    #[error(
        "another slateyard daemon is using {} (lock file {} is held)",
        db.display(),
        lock.display()
    )]
    DatabaseLocked {
        /// Database file.
        db: PathBuf,
        /// Lock file that is held.
        lock: PathBuf,
    },
    /// The socket path exists but is not a Unix socket, so it is left alone.
    #[error("{} exists and is not a Unix socket; refusing to replace it", path.display())]
    NotASocket {
        /// Offending path.
        path: PathBuf,
    },
    /// A file system or socket operation failed.
    #[error("could not {action} {}: {source}", path.display())]
    Io {
        /// What was being attempted.
        action: &'static str,
        /// Path involved.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: io::Error,
    },
    /// The board database could not be opened or recovered.
    #[error("database {}: {source}", path.display())]
    Store {
        /// Database file.
        path: PathBuf,
        /// Underlying store error.
        #[source]
        source: CoreError,
    },
    /// The configuration is unusable.
    #[error("invalid configuration: {0}")]
    Config(String),
    /// An internal invariant failed.
    #[error("internal error: {0}")]
    Internal(String),
}

impl DaemonError {
    pub(crate) fn io(action: &'static str, path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            action,
            path: path.into(),
            source,
        }
    }
}

/// Convert a store error into a wire error, keeping its structured details.
pub fn core_error(error: &CoreError) -> ApiError {
    let api = ApiError::new(error.code(), error.to_string());
    match error.details() {
        Some(details) => api.with_details(details),
        None => api,
    }
}

/// Convert a worktree or runner error into a wire error.
pub fn workbench_error(error: &WorkbenchError) -> ApiError {
    ApiError::new(error.code(), error.to_string())
}

/// The store actor or a blocking task went away.
pub fn unavailable(what: &str) -> ApiError {
    ApiError::new(
        ErrorCode::Unavailable,
        format!("{what} is unavailable; the daemon may be shutting down"),
    )
}

pub fn invalid(message: impl Into<String>) -> ApiError {
    ApiError::new(ErrorCode::InvalidInput, message)
}

pub fn internal(message: impl Into<String>) -> ApiError {
    ApiError::new(ErrorCode::Internal, message)
}
