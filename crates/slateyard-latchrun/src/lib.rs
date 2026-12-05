//! Typed local Unix-socket client adapter for Latchrun credential sessions.
//!
//! The client is status-only: [`LatchrunClient::submit_exact`] never returns,
//! stores, or logs command output. Latchrun 0.3 still streams output over the
//! socket, so those bytes pass through this process while being discarded.

mod binding;
mod mock;
mod types;
mod unix;
mod wire;

pub use binding::validate_worktree_binding;
pub use mock::{MockLatchrunClient, MockSubmit};
pub use types::{
    LatchrunAlias, LatchrunError, LatchrunExecOutcome, LatchrunSessionSummary, OperationStatus,
    SubmitExactRequest,
};
pub use unix::{
    Timeouts, UnixLatchrunClient, default_runtime_dir, default_socket_path, resolve_runtime_dir,
};
pub use wire::MAX_FRAME;

/// The narrow set of Latchrun calls Slateyard is allowed to make.
pub trait LatchrunClient {
    /// Check that the service is running and return its version.
    ///
    /// # Errors
    /// Fails if the service cannot be reached safely or replies incorrectly.
    fn ping(&self) -> Result<String, LatchrunError>;

    /// Summaries of every session Latchrun remembers.
    ///
    /// # Errors
    /// Fails if the service cannot be reached safely or replies incorrectly.
    fn list_sessions(&self) -> Result<Vec<LatchrunSessionSummary>, LatchrunError>;

    /// Summary of one session, addressed by name or ID.
    ///
    /// # Errors
    /// [`LatchrunError::UnknownSession`] if it does not exist, or a transport error.
    fn inspect_session(&self, session: &str) -> Result<LatchrunSessionSummary, LatchrunError>;

    /// Submit an exact command and wait for its status.
    ///
    /// # Errors
    /// Errors mean the command was not run: the request was invalid or the
    /// socket was unsafe. Anything uncertain is
    /// [`LatchrunExecOutcome::UnknownOutcome`].
    fn submit_exact(&self, req: &SubmitExactRequest) -> Result<LatchrunExecOutcome, LatchrunError>;

    /// Look up an operation in Latchrun's history without replaying it.
    ///
    /// # Errors
    /// Fails if the history cannot be read; try again later.
    fn operation_status(
        &self,
        session: &str,
        operation_id: &str,
    ) -> Result<OperationStatus, LatchrunError>;
}
