//! The Unix socket `docker/playwright-cli.sh` asks for the shared browser on.

use std::path::Path;

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use super::lifecycle::{BrowserError, SharedBrowser};
use crate::credentials::broker;
use crate::state::SandboxState;

/// The socket's name in `RUNTIME_DIR`, which the wrapper repeats.
const SOCKET_FILE: &str = "browser.sock";
/// The caller's `TASK_ID`, naming which Member's CLI is asking.
const TASK_HEADER: &str = "x-task-id";

#[derive(Clone)]
struct SocketState {
    browser: SharedBrowser,
    sandbox: SandboxState,
}

pub(crate) fn spawn(
    browser: SharedBrowser,
    sandbox: SandboxState,
    runtime_dir: &Path,
    cancel: CancellationToken,
) -> Result<tokio::task::JoinHandle<()>, String> {
    let router = Router::new()
        .route("/endpoint", post(endpoint))
        .with_state(SocketState { browser, sandbox });
    broker::serve_on_socket(
        router,
        &runtime_dir.join(SOCKET_FILE),
        cancel,
        "Shared browser",
    )
}

/// The endpoint to connect to, as plain text. Any other status tells the
/// wrapper to let the CLI launch a browser of its own.
async fn endpoint(State(state): State<SocketState>, headers: HeaderMap) -> Response {
    let task_id = headers
        .get(TASK_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if state.sandbox.task_context(Some(task_id)).await.is_err() {
        return (StatusCode::NOT_FOUND, "unknown task").into_response();
    }
    match state.browser.endpoint(task_id).await {
        Ok(endpoint) => endpoint.into_response(),
        Err(error) => {
            let status = match error {
                BrowserError::InUse => StatusCode::CONFLICT,
                _ => StatusCode::SERVICE_UNAVAILABLE,
            };
            if matches!(error, BrowserError::NotInstalled | BrowserError::InUse) {
                debug!(%error, task_id, "No shared browser for this session");
            } else {
                warn!(%error, task_id, "The shared browser is unavailable");
            }
            (status, error.to_string()).into_response()
        }
    }
}
