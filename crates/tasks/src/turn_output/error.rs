//! Turn output errors.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use moatless_core::error::{error_response, internal_error};

#[derive(Debug, thiserror::Error)]
pub enum TurnOutputError {
    /// Also raised for a Task the caller cannot read or change, so a stranger
    /// learns nothing from the answer.
    #[error("Task not found: {0}")]
    TaskNotFound(String),

    #[error("This turn was not asked for a result. Reply in your message instead.")]
    NotAsked,

    #[error("The result of turn {0} was already submitted.")]
    AlreadySubmitted(i32),

    /// The value does not fit; the text names where.
    #[error("{0}")]
    Refused(String),

    #[error("The check of the result did not finish: {0}")]
    Check(#[from] tokio::task::JoinError),

    #[error("Database error: {0}")]
    Db(#[from] sqlx::Error),
}

impl IntoResponse for TurnOutputError {
    fn into_response(self) -> Response {
        let (status, message) = match &self {
            Self::TaskNotFound(_) => (StatusCode::NOT_FOUND, self.to_string()),
            Self::NotAsked | Self::AlreadySubmitted(_) => (StatusCode::CONFLICT, self.to_string()),
            Self::Refused(_) => (StatusCode::BAD_REQUEST, self.to_string()),
            Self::Check(_) | Self::Db(_) => {
                tracing::error!(
                    error = %moatless_core::error::causal_chain(&self),
                    "Turn output request failed"
                );
                internal_error()
            }
        };
        error_response(status, message)
    }
}
