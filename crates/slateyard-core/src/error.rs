//! Structured errors returned by the core store.

use serde_json::json;
use slateyard_model::{AttemptId, Epoch, ErrorCode, ModelError, ThreadNumber};
use thiserror::Error;

/// Result alias used throughout `slateyard-core`.
pub type CoreResult<T> = Result<T, CoreError>;

/// Structured core error with a stable [`ErrorCode`] and optional JSON details.
#[derive(Debug, Error)]
pub enum CoreError {
    /// A board, channel, thread, schema, attempt, or effect does not exist.
    #[error("{entity} not found: {key}")]
    NotFound {
        /// Kind of entity that was looked up.
        entity: &'static str,
        /// Lookup key supplied by the caller.
        key: String,
    },
    /// Caller passed invalid arguments.
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// A schema document or card payload failed validation.
    #[error("schema validation failed for card type `{card_type}`: {}", .errors.join("; "))]
    SchemaValidation {
        /// Card type being validated.
        card_type: String,
        /// Human-readable validation messages with instance paths.
        errors: Vec<String>,
    },
    /// The thread is held by another live attempt.
    #[error("thread {thread} is held by `{holder}` (epoch {epoch}, {remaining_ms} ms remaining)")]
    LeaseHeld {
        /// Thread number.
        thread: ThreadNumber,
        /// Actor holding the live lease.
        holder: String,
        /// Holder's attempt ID.
        attempt_id: AttemptId,
        /// Holder's epoch.
        epoch: Epoch,
        /// Remaining lease time in milliseconds.
        remaining_ms: u64,
        /// Approximate civil UTC expiry timestamp in milliseconds.
        expires_at_ms: i64,
    },
    /// The proof refers to an attempt whose deadline has passed.
    #[error("lease for thread {thread} expired (attempt {attempt_id}, epoch {epoch})")]
    LeaseExpired {
        /// Thread number.
        thread: ThreadNumber,
        /// Expired attempt ID.
        attempt_id: AttemptId,
        /// Expired attempt epoch.
        epoch: Epoch,
    },
    /// The proof does not match the current attempt, instance, or actor.
    #[error("stale lease proof for thread {thread}: {reason}")]
    LeaseStale {
        /// Thread number.
        thread: ThreadNumber,
        /// Why the proof was rejected.
        reason: String,
    },
    /// A request ID was reused with different parameters.
    #[error("request id `{request_id}` from `{actor}` was already used for a different request")]
    RequestConflict {
        /// Actor that owns the request ID.
        actor: String,
        /// Reused request ID.
        request_id: String,
    },
    /// The board changed underneath an optimistic operation; the caller may retry.
    #[error("conflict: {0}")]
    Conflict(String),
    /// An entity with the same unique key already exists.
    #[error("{entity} already exists: {key}")]
    AlreadyExists {
        /// Kind of entity.
        entity: &'static str,
        /// Conflicting key.
        key: String,
    },
    /// Reopening a thread would leave two open threads with the same external key.
    #[error(
        "cannot reopen thread {thread}: thread {holder} is already open with the external key `{key}`"
    )]
    ExternalKeyInUse {
        /// Thread that was to be reopened.
        thread: ThreadNumber,
        /// Open thread that carries the key now.
        holder: ThreadNumber,
        /// Shared external key.
        key: String,
    },
    /// The database is busy or locked by another writer.
    #[error("database unavailable: {0}")]
    Busy(String),
    /// `SQLite` returned an unexpected error.
    #[error("sqlite error: {0}")]
    Sqlite(rusqlite::Error),
    /// JSON (de)serialization failed.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    /// Filesystem I/O failed.
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    /// The caller may not perform this operation (for example, approving a pending hook
    /// without being an operator).
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    /// An internal invariant was violated.
    #[error("internal error: {0}")]
    Internal(String),
}

impl CoreError {
    /// Stable machine-readable error code.
    #[must_use]
    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::NotFound { .. } => ErrorCode::NotFound,
            Self::InvalidInput(_) => ErrorCode::InvalidInput,
            Self::SchemaValidation { .. } => ErrorCode::SchemaValidation,
            Self::LeaseHeld { .. } => ErrorCode::LeaseHeld,
            Self::LeaseExpired { .. } => ErrorCode::LeaseExpired,
            Self::LeaseStale { .. } => ErrorCode::LeaseStale,
            Self::RequestConflict { .. } | Self::Conflict(_) => ErrorCode::RequestConflict,
            Self::AlreadyExists { .. } | Self::ExternalKeyInUse { .. } => ErrorCode::AlreadyExists,
            Self::Busy(_) => ErrorCode::Unavailable,
            Self::PermissionDenied(_) => ErrorCode::PermissionDenied,
            Self::Io(_) => ErrorCode::Io,
            Self::Sqlite(_) | Self::Json(_) | Self::Internal(_) => ErrorCode::Internal,
        }
    }

    /// Optional structured context for wire error envelopes.
    #[must_use]
    pub fn details(&self) -> Option<serde_json::Value> {
        match self {
            Self::NotFound { entity, key } | Self::AlreadyExists { entity, key } => {
                Some(json!({ "entity": entity, "key": key }))
            }
            Self::ExternalKeyInUse {
                thread,
                holder,
                key,
            } => Some(json!({ "thread": thread, "holder": holder, "external_key": key })),
            Self::SchemaValidation { card_type, errors } => {
                Some(json!({ "card_type": card_type, "errors": errors }))
            }
            Self::LeaseHeld {
                thread,
                holder,
                attempt_id,
                epoch,
                remaining_ms,
                expires_at_ms,
            } => Some(json!({
                "thread": thread,
                "holder": holder,
                "attempt_id": attempt_id,
                "epoch": epoch,
                "remaining_ms": remaining_ms,
                "expires_at_ms": expires_at_ms,
            })),
            Self::LeaseExpired {
                thread,
                attempt_id,
                epoch,
            } => Some(json!({ "thread": thread, "attempt_id": attempt_id, "epoch": epoch })),
            Self::LeaseStale { thread, reason } => {
                Some(json!({ "thread": thread, "reason": reason }))
            }
            Self::RequestConflict { actor, request_id } => {
                Some(json!({ "actor": actor, "request_id": request_id }))
            }
            Self::InvalidInput(_)
            | Self::PermissionDenied(_)
            | Self::Conflict(_)
            | Self::Busy(_)
            | Self::Sqlite(_)
            | Self::Json(_)
            | Self::Io(_)
            | Self::Internal(_) => None,
        }
    }

    pub(crate) fn invalid(message: impl Into<String>) -> Self {
        Self::InvalidInput(message.into())
    }

    pub(crate) fn not_found(entity: &'static str, key: impl Into<String>) -> Self {
        Self::NotFound {
            entity,
            key: key.into(),
        }
    }

    pub(crate) fn internal(message: impl Into<String>) -> Self {
        Self::Internal(message.into())
    }

    pub(crate) fn stale(thread: ThreadNumber, reason: impl Into<String>) -> Self {
        Self::LeaseStale {
            thread,
            reason: reason.into(),
        }
    }
}

impl From<rusqlite::Error> for CoreError {
    fn from(error: rusqlite::Error) -> Self {
        match error.sqlite_error_code() {
            Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
                Self::Busy(error.to_string())
            }
            _ => Self::Sqlite(error),
        }
    }
}

impl From<ModelError> for CoreError {
    fn from(error: ModelError) -> Self {
        Self::InvalidInput(error.to_string())
    }
}

impl From<CoreError> for ErrorCode {
    fn from(error: CoreError) -> Self {
        error.code()
    }
}

impl From<&CoreError> for ErrorCode {
    fn from(error: &CoreError) -> Self {
        error.code()
    }
}
