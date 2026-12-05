//! Bridge between the blocking [`SlateyardClient`] and the async UI runtime.
//!
//! Every daemon call runs on Tokio's blocking pool so a slow reply never freezes the window.
//! The event loop long-polls `wait_event` from the last snapshot cursor and reloads the
//! snapshot only when an event arrives.

use std::fmt;
use std::time::Duration;

use slateyard_client::{ClientError, SlateyardClient, WaitParams};
use slateyard_model::{BoardEvent, ErrorCode, EventSeq};

/// How long one `wait_event` long poll may block on the daemon.
pub const WAIT_TIMEOUT_MS: u64 = 15_000;

/// Delay before reconnecting after the daemon became unreachable.
pub const RETRY_DELAY: Duration = Duration::from_secs(3);

/// Interval of the shared countdown tick.
pub const TICK: Duration = Duration::from_secs(1);

/// Failure of a daemon call made from the UI.
#[derive(Debug)]
pub enum FetchError {
    /// The client returned an error.
    Client(ClientError),
    /// The blocking task panicked or was cancelled.
    Task(String),
}

impl FetchError {
    /// Whether this is a long-poll timeout rather than a real failure.
    #[must_use]
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Client(error) if error.code() == ErrorCode::Timeout)
    }
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Client(error) => write!(f, "{error}"),
            Self::Task(message) => write!(f, "background task failed: {message}"),
        }
    }
}

impl From<ClientError> for FetchError {
    fn from(error: ClientError) -> Self {
        Self::Client(error)
    }
}

/// Run one blocking client call on Tokio's blocking pool.
///
/// # Errors
/// Returns [`FetchError::Client`] for daemon errors and [`FetchError::Task`] if the task
/// could not complete.
pub async fn fetch<T, F>(client: SlateyardClient, call: F) -> Result<T, FetchError>
where
    T: Send + 'static,
    F: FnOnce(&SlateyardClient) -> Result<T, ClientError> + Send + 'static,
{
    tokio::task::spawn_blocking(move || call(&client))
        .await
        .map_err(|error| FetchError::Task(error.to_string()))?
        .map_err(FetchError::Client)
}

/// Parameters for the next long poll: every board, strictly after `cursor`.
#[must_use]
pub fn wait_params(cursor: EventSeq) -> WaitParams {
    WaitParams {
        since: Some(cursor),
        timeout_ms: WAIT_TIMEOUT_MS,
        ..WaitParams::default()
    }
}

/// What the event loop should do after one long poll.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitOutcome {
    /// An event arrived; reload the snapshot.
    Changed(EventSeq),
    /// Nothing happened before the timeout; poll again.
    Idle,
    /// The daemon failed; show the error and reconnect.
    Failed(String),
}

/// Classify the result of one `wait_event` long poll.
#[must_use]
pub fn classify_wait(result: &Result<BoardEvent, FetchError>) -> WaitOutcome {
    match result {
        Ok(event) => WaitOutcome::Changed(event.seq),
        Err(error) if error.is_timeout() => WaitOutcome::Idle,
        Err(error) => WaitOutcome::Failed(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use slateyard_api::ApiError;

    use super::*;

    #[test]
    fn timeouts_are_idle_and_other_errors_fail() {
        let timeout = Err(FetchError::Client(ClientError::Api(ApiError::new(
            ErrorCode::Timeout,
            "no event",
        ))));
        assert_eq!(classify_wait(&timeout), WaitOutcome::Idle);
        let reply_timeout = Err(FetchError::Client(ClientError::ResponseTimeout(
            Duration::from_secs(1),
        )));
        assert_eq!(classify_wait(&reply_timeout), WaitOutcome::Idle);
        let failed = Err(FetchError::Client(ClientError::AutoStart(
            "boom".to_owned(),
        )));
        assert!(matches!(classify_wait(&failed), WaitOutcome::Failed(_)));
    }

    #[test]
    fn wait_params_resume_after_cursor() {
        let params = wait_params(EventSeq::new(41));
        assert_eq!(params.since, Some(EventSeq::new(41)));
        assert_eq!(params.timeout_ms, WAIT_TIMEOUT_MS);
        assert!(params.board.is_none());
    }
}
