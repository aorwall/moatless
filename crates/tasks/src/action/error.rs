//! Action request errors.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use moatless_core::error::{error_response, internal_error};
use moatless_types::store::StoreError;

use super::ports::ExecutorError;

#[derive(Debug, thiserror::Error)]
pub enum ActionError {
    /// Also raised for a Task the caller cannot read, so a stranger learns
    /// nothing from the answer.
    #[error("Task not found: {0}")]
    TaskNotFound(String),

    #[error("{0}")]
    NotFound(String),

    #[error("Action request not found: {0}")]
    RequestNotFound(String),

    #[error("Invalid Action request: {0}")]
    BadRequest(String),

    #[error("{0}")]
    Forbidden(String),

    #[error("This request was already answered, or it expired")]
    AlreadyAnswered,

    /// The Action has `concurrency` runs in flight.
    #[error("{0}")]
    Busy(String),

    #[error("{0}")]
    Conflict(String),

    /// The dry run ran and reported a failure, so nobody is asked.
    #[error("The dry run failed, so nobody was asked: {0}")]
    DryRunFailed(String),

    #[error("The Action's executor could not be invoked")]
    Executor(#[from] ExecutorError),

    #[error("Could not read the Task's Loop")]
    Store(#[source] StoreError),

    #[error("Database error: {0}")]
    Db(#[from] sqlx::Error),
}

impl IntoResponse for ActionError {
    fn into_response(self) -> Response {
        let (status, message) = match &self {
            Self::TaskNotFound(_) | Self::NotFound(_) | Self::RequestNotFound(_) => {
                (StatusCode::NOT_FOUND, self.to_string())
            }
            Self::BadRequest(_) | Self::DryRunFailed(_) => {
                (StatusCode::BAD_REQUEST, self.to_string())
            }
            Self::Forbidden(_) => (StatusCode::FORBIDDEN, self.to_string()),
            Self::AlreadyAnswered | Self::Busy(_) | Self::Conflict(_) => {
                (StatusCode::CONFLICT, self.to_string())
            }
            Self::Executor(error) => {
                tracing::warn!(error = %moatless_core::error::causal_chain(error), "Action dry run could not be invoked");
                (StatusCode::BAD_GATEWAY, self.to_string())
            }
            Self::Store(_) | Self::Db(_) => {
                tracing::error!(
                    error = %moatless_core::error::causal_chain(&self),
                    "Action request failed"
                );
                internal_error()
            }
        };
        error_response(status, message)
    }
}
