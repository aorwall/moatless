//! Turn output HTTP handlers.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};

use moatless_api_schemas::task::TurnOutput;
use moatless_core::http_auth::AuthUser;

use super::error::TurnOutputError;
use super::schemas::SubmitTurnOutputRequest;
use super::service::TurnOutputs;

/// Submit the result a Turn was asked for. The value is checked against that
/// Turn's output schema; a refusal names each place that does not fit.
#[utoipa::path(
    post,
    path = "/api/v1/tasks/{task_id}/output",
    tag = "turn-output",
    params(("task_id" = String, Path, description = "Task identifier")),
    request_body = SubmitTurnOutputRequest,
    responses(
        (status = 200, description = "Result stored", body = TurnOutput),
        (status = 400, description = "The value does not fit the schema", body = moatless_api_schemas::error::ErrorBody),
        (status = 404, description = "Task not found", body = moatless_api_schemas::error::ErrorBody),
        (status = 409, description = "No turn is waiting for a result", body = moatless_api_schemas::error::ErrorBody)
    )
)]
pub async fn submit_turn_output(
    State(outputs): State<Arc<TurnOutputs>>,
    auth: AuthUser,
    Path(task_id): Path<String>,
    Json(req): Json<SubmitTurnOutputRequest>,
) -> Result<Json<TurnOutput>, TurnOutputError> {
    let output = outputs
        .submit(&auth.scope_context(), &task_id, &req.value)
        .await?;
    Ok(Json(output))
}

/// Where the newest result asked of a Task stands; `null` when none was asked.
#[utoipa::path(
    get,
    path = "/api/v1/tasks/{task_id}/output",
    tag = "turn-output",
    params(("task_id" = String, Path, description = "Task identifier")),
    responses(
        (status = 200, description = "The newest asked result", body = Option<TurnOutput>),
        (status = 404, description = "Task not found", body = moatless_api_schemas::error::ErrorBody)
    )
)]
pub async fn get_turn_output(
    State(outputs): State<Arc<TurnOutputs>>,
    auth: AuthUser,
    Path(task_id): Path<String>,
) -> Result<Json<Option<TurnOutput>>, TurnOutputError> {
    let output = outputs.latest_for(&auth.scope_context(), &task_id).await?;
    Ok(Json(output))
}
