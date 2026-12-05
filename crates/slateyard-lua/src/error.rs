//! Runtime errors shared by the in-process sandbox, the worker, and its supervisor.

use serde::{Deserialize, Serialize};
use slateyard_model::ErrorCode;
use thiserror::Error;

/// Why a script run produced no plan.
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LuaRuntimeError {
    /// The script raised an error, failed to load, or returned something invalid.
    #[error("script error: {message}")]
    Script {
        /// Readable error message, including the chunk name and line when known.
        message: String,
    },
    /// The script executed more VM instructions than its budget allows.
    #[error("script exceeded its instruction budget of {limit}")]
    InstructionBudget {
        /// Configured instruction budget.
        limit: u64,
    },
    /// The script allocated more Lua heap memory than allowed.
    #[error("script exceeded its memory limit of {limit} bytes")]
    MemoryLimit {
        /// Configured heap limit in bytes.
        limit: usize,
    },
    /// The script proposed more mutations than allowed.
    #[error("script proposed more than {limit} mutations")]
    MutationLimit {
        /// Configured mutation cap.
        limit: u32,
    },
    /// The serialized plan exceeded the output cap.
    #[error("script output exceeded {limit} bytes")]
    OutputTooLarge {
        /// Configured output cap in bytes.
        limit: usize,
    },
    /// The run exceeded its wall-clock timeout.
    #[error("script timed out after {timeout_ms} ms")]
    Timeout {
        /// Configured timeout in milliseconds.
        timeout_ms: u64,
    },
    /// The host could not answer a snapshot read.
    #[error("snapshot read failed: {message}")]
    Snapshot {
        /// Host-side explanation.
        message: String,
    },
    /// The worker and supervisor disagreed on the stdio protocol.
    #[error("worker protocol error: {message}")]
    Protocol {
        /// Protocol violation details.
        message: String,
    },
    /// The worker could not be started or exited without a result.
    #[error("worker failed: {message}")]
    Worker {
        /// Process-level failure details.
        message: String,
    },
}

impl LuaRuntimeError {
    /// Map this error onto the stable cross-crate [`ErrorCode`].
    #[must_use]
    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::Script { .. }
            | Self::InstructionBudget { .. }
            | Self::MemoryLimit { .. }
            | Self::MutationLimit { .. }
            | Self::OutputTooLarge { .. } => ErrorCode::ScriptError,
            Self::Timeout { .. } => ErrorCode::Timeout,
            Self::Snapshot { .. } => ErrorCode::Unavailable,
            Self::Protocol { .. } | Self::Worker { .. } => ErrorCode::Internal,
        }
    }
}
