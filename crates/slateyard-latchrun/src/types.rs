//! Secret-free data types shared by every [`LatchrunClient`](crate::LatchrunClient).

use std::{io, path::PathBuf};

use serde::{Deserialize, Serialize};
use slateyard_model::ErrorCode;

/// Metadata Latchrun reports about one session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatchrunSessionSummary {
    /// Operator-chosen session name.
    pub name: String,
    /// Latchrun's status word: `active`, `stopped`, `expired`, or `interrupted`.
    pub state: String,
    /// Whether the operator granted unattended access.
    pub unattended: bool,
    /// `exact`, `any_args`, or `any_command`.
    pub command_scope: String,
    /// Credential cache expiry as decimal Unix seconds, if credentials are cached.
    pub cache_expires_at: Option<String>,
    /// `enabled` or `disabled`, if Latchrun reported it.
    pub sandbox_state: Option<String>,
    /// The unmodified `inspect` payload. It contains no credential values, but it
    /// can contain environment values the profile explicitly exposes.
    pub raw: serde_json::Value,
}

impl LatchrunSessionSummary {
    /// An attended, exact-scope, active session. Handy for configuring mocks.
    #[must_use]
    pub fn active(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            state: "active".to_owned(),
            unattended: false,
            command_scope: "exact".to_owned(),
            cache_expires_at: None,
            sandbox_state: None,
            raw: serde_json::Value::Null,
        }
    }
}

/// A Slateyard name for one exact command in one Latchrun session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatchrunAlias {
    /// Alias name agents invoke.
    pub name: String,
    /// Latchrun session name or ID.
    pub session: String,
    /// Exact argv; the first element is the absolute executable.
    pub argv: Vec<String>,
    /// Registered repository identity: its absolute Git common directory.
    pub repo_common_dir: Option<String>,
    /// Absolute directory that must contain the submitting worktree.
    pub worktree_root_prefix: Option<String>,
}

/// One exact command submission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmitExactRequest {
    /// Latchrun session name or ID.
    pub session: String,
    /// Caller-persisted operation ID: 1–64 ASCII letters, digits, `_`, or `-`.
    pub operation_id: String,
    /// Exact argv; the first element is the absolute executable.
    pub argv: Vec<String>,
    /// Requested working directory. Latchrun's protocol cannot carry one yet, so
    /// [`UnixLatchrunClient`](crate::UnixLatchrunClient) rejects `Some`.
    pub working_dir: Option<PathBuf>,
}

/// Status-only result of a submission. Command output is never part of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum LatchrunExecOutcome {
    /// The command ran to completion.
    Completed {
        /// Submitted operation ID.
        operation_id: String,
        /// Process exit code, 0–255.
        exit_code: i32,
    },
    /// Latchrun's allowlist refused the command.
    PolicyDenied {
        /// Submitted operation ID.
        operation_id: String,
        /// Client-authored explanation without argv or output.
        reason: String,
    },
    /// The session is unknown, stopped, or expired.
    InactiveSession {
        /// Submitted session.
        session: String,
        /// Client-authored explanation.
        reason: String,
    },
    /// Latchrun has already seen this operation ID.
    DuplicateOperation {
        /// Submitted operation ID.
        operation_id: String,
    },
    /// Nothing ran: the service could not be reached or refused all work.
    ServiceUnavailable {
        /// Client-authored explanation.
        reason: String,
    },
    /// The command may or may not have run. Reconcile with
    /// [`operation_status`](crate::LatchrunClient::operation_status); never replay.
    UnknownOutcome {
        /// Submitted operation ID.
        operation_id: String,
        /// Client-authored explanation.
        reason: String,
    },
}

/// What Latchrun's history says about an operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum OperationStatus {
    /// The command finished with this exit code.
    Completed {
        /// Process exit code.
        exit_code: i32,
    },
    /// The command was refused. Latchrun 0.3 keeps no operation record for
    /// refusals, so only other implementations (such as the mock) report this.
    PolicyDenied {
        /// Explanation without argv or output.
        reason: String,
    },
    /// The operation is reserved or running.
    InFlight,
    /// No trustworthy completion record exists. Do not replay.
    Unknown {
        /// Client-authored explanation.
        reason: String,
    },
}

/// Why a client call failed. Messages never contain argv, output, or server text.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum LatchrunError {
    /// The service cannot be reached or is shutting down.
    #[error("Latchrun service is unavailable: {0}")]
    ServiceUnavailable(&'static str),
    /// The runtime directory fails Latchrun's ownership and mode checks.
    #[error(
        "Latchrun runtime directory must be an absolute (at most 80 bytes), non-symlink directory owned by this user with mode 0700"
    )]
    UnsafeRuntime,
    /// The socket path fails Latchrun's ownership and mode checks.
    #[error("Latchrun service socket must be a private socket owned by this user")]
    UnsafeSocket,
    /// The service did not answer in time.
    #[error("timed out waiting for Latchrun")]
    Timeout,
    /// The connection ended before a complete reply.
    #[error("Latchrun closed the connection before replying")]
    Disconnected,
    /// Local socket I/O failed.
    #[error("Latchrun socket I/O failed: {0}")]
    Io(io::ErrorKind),
    /// A frame exceeded [`MAX_FRAME`](crate::MAX_FRAME).
    #[error("Latchrun IPC frame exceeds the size limit")]
    FrameTooLarge,
    /// The reply did not follow the protocol.
    #[error("invalid Latchrun reply: {0}")]
    Protocol(&'static str),
    /// No session with this name or ID exists.
    #[error("unknown Latchrun session `{0}`")]
    UnknownSession(String),
    /// The service returned an error code with no more specific variant.
    #[error("Latchrun refused the request with code `{0}`")]
    Service(String),
    /// The request is malformed and was not accepted.
    #[error("invalid Latchrun request: {0}")]
    InvalidRequest(&'static str),
    /// A working directory was requested but cannot be honored.
    #[error(
        "Latchrun cannot run a command in a requested working directory; it always uses the session profile's project directory"
    )]
    WorkingDirUnsupported,
    /// The worktree does not satisfy the alias binding.
    #[error("worktree is not admitted for this alias: {0}")]
    WorktreeBinding(&'static str),
}

impl LatchrunError {
    /// Slateyard's stable error code for this failure.
    #[must_use]
    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::ServiceUnavailable(_) | Self::UnsafeRuntime | Self::UnsafeSocket => {
                ErrorCode::Unavailable
            }
            Self::Timeout => ErrorCode::Timeout,
            Self::Disconnected | Self::Io(_) => ErrorCode::Io,
            Self::FrameTooLarge | Self::Protocol(_) | Self::Service(_) => ErrorCode::Internal,
            Self::UnknownSession(_) => ErrorCode::NotFound,
            Self::InvalidRequest(_) | Self::WorkingDirUnsupported | Self::WorktreeBinding(_) => {
                ErrorCode::InvalidInput
            }
        }
    }
}
