//! Task request errors.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use moatless_core::error::{error_response, internal_error};
use moatless_types::store::StoreError;

#[derive(Debug, thiserror::Error)]
pub enum TaskRequestError {
    /// Also raised for a Task the caller cannot read, so a stranger learns
    /// nothing from the answer.
    #[error("Task not found: {0}")]
    TaskNotFound(String),

    #[error("Task request not found: {0}")]
    NotFound(String),

    #[error("Invalid task request: {0}")]
    BadRequest(String),

    #[error("{0}")]
    Forbidden(String),

    #[error("This request was already answered")]
    AlreadyAnswered,

    /// The request's link to its Task has ended, or was never opened.
    #[error("{0}")]
    LinkClosed(String),

    #[error("Could not read the Task's access")]
    Access(#[source] StoreError),

    #[error("Database error: {0}")]
    Db(#[from] sqlx::Error),
}

impl IntoResponse for TaskRequestError {
    fn into_response(self) -> Response {
        let (status, message) = match &self {
            Self::TaskNotFound(_) | Self::NotFound(_) => (StatusCode::NOT_FOUND, self.to_string()),
            Self::BadRequest(_) => (StatusCode::BAD_REQUEST, self.to_string()),
            Self::Forbidden(_) => (StatusCode::FORBIDDEN, self.to_string()),
            Self::AlreadyAnswered | Self::LinkClosed(_) => (StatusCode::CONFLICT, self.to_string()),
            Self::Access(_) | Self::Db(_) => {
                tracing::error!(
                    error = %moatless_core::error::causal_chain(&self),
                    "Task request failed"
                );
                internal_error()
            }
        };
        error_response(status, message)
    }
}
