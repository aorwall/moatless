//! Action HTTP handlers. Answering a request is not here: only a person
//! answers, on T3's card, so no route a Sandbox token reaches can approve.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use uuid::Uuid;

use moatless_core::http_auth::AuthUser;

use super::error::ActionError;
use super::schemas::{
    ActionRequestResponse, ActionRequestStatusResponse, AvailableActionsResponse,
    CreateActionRequest,
};
use super::service::{Actions, NewActionRequest};

/// The Actions this Task may request, with their input schemas.
#[utoipa::path(
    get,
    path = "/api/v1/tasks/{task_id}/actions",
    tag = "actions",
    params(("task_id" = String, Path, description = "The requesting Task")),
    responses(
        (status = 200, description = "Actions the Task may request", body = AvailableActionsResponse),
        (status = 404, description = "Task not found", body = moatless_api_schemas::error::ErrorBody)
    )
)]
pub async fn list_actions(
    State(actions): State<Arc<Actions>>,
    auth: AuthUser,
    Path(task_id): Path<String>,
) -> Result<Json<AvailableActionsResponse>, ActionError> {
    let available = actions.available(&auth.scope_context(), &task_id).await?;
    Ok(Json(AvailableActionsResponse {
        actions: available.into_iter().map(Into::into).collect(),
    }))
}

/// Ask a person to approve a run of an Action. The inputs are checked and
/// the dry run made first; the Task is messaged when it is answered and when
/// the run finishes.
#[utoipa::path(
    post,
    path = "/api/v1/tasks/{task_id}/actions/requests",
    tag = "actions",
    params(("task_id" = String, Path, description = "The requesting Task")),
    request_body = CreateActionRequest,
    responses(
        (status = 200, description = "Request shown in the thread", body = ActionRequestResponse),
        (status = 400, description = "Inputs outside the schema, or the dry run failed", body = moatless_api_schemas::error::ErrorBody),
        (status = 403, description = "The Task may not request it", body = moatless_api_schemas::error::ErrorBody),
        (status = 404, description = "Task or Action not found", body = moatless_api_schemas::error::ErrorBody),
        (status = 502, description = "The dry run could not be invoked", body = moatless_api_schemas::error::ErrorBody)
    )
)]
pub async fn request_action(
    State(actions): State<Arc<Actions>>,
    auth: AuthUser,
    Path(task_id): Path<String>,
    Json(req): Json<CreateActionRequest>,
) -> Result<Json<ActionRequestResponse>, ActionError> {
    let requested = actions
        .request(
            &auth.scope_context(),
            &task_id,
            NewActionRequest {
                action: req.action,
                inputs: req.inputs,
                reason: req.reason,
            },
        )
        .await?;
    Ok(Json(ActionRequestResponse {
        request_id: requested.request_id.to_string(),
        reused: requested.reused,
        preview: requested.preview,
    }))
}

/// Where one of this Task's Action requests stands.
#[utoipa::path(
    get,
    path = "/api/v1/tasks/{task_id}/actions/requests/{request_id}",
    tag = "actions",
    params(
        ("task_id" = String, Path, description = "The requesting Task"),
        ("request_id" = Uuid, Path, description = "The request")
    ),
    responses(
        (status = 200, description = "The request", body = ActionRequestStatusResponse),
        (status = 404, description = "Task or request not found", body = moatless_api_schemas::error::ErrorBody)
    )
)]
pub async fn action_request_status(
    State(actions): State<Arc<Actions>>,
    auth: AuthUser,
    Path((task_id, request_id)): Path<(String, Uuid)>,
) -> Result<Json<ActionRequestStatusResponse>, ActionError> {
    let status = actions
        .status(&auth.scope_context(), &task_id, request_id)
        .await?;
    Ok(Json(status.into()))
}
