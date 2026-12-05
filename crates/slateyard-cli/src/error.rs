//! CLI failures, expressed in the wire protocol's error shape.

use slateyard_api::ApiError;
use slateyard_client::ClientError;
use slateyard_model::{ErrorCode, ModelError};

/// A failure carrying the stable code, message, and details that are shown to the caller.
#[derive(Debug)]
pub struct CliError(Box<ApiError>);

impl CliError {
    /// Create a failure detected by the CLI itself.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self(Box::new(ApiError::new(code, message)))
    }

    /// A usage or argument error (exit code 2).
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidInput, message)
    }

    /// The structured error.
    pub const fn api(&self) -> &ApiError {
        &self.0
    }
}

impl From<ClientError> for CliError {
    fn from(error: ClientError) -> Self {
        Self(Box::new(error.to_api_error()))
    }
}

impl From<ModelError> for CliError {
    fn from(error: ModelError) -> Self {
        Self::invalid(error.to_string())
    }
}
