//! Task request HTTP handlers.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use uuid::Uuid;

use moatless_core::http_auth::AuthUser;

use super::error::TaskRequestError;
use super::schemas::{
    CreateTaskRequestRequest, TaskRequestFollowUpRequest, TaskRequestFollowUpResponse,
    TaskRequestResponse,
};
use super::service::{NewTaskRequest, TaskRequests};

/// Ask a person for a Task in another Workspace. Answered in T3's card on
/// this Task's thread; the Task is messaged when it is.
#[utoipa::path(
    post,
    path = "/api/v1/tasks/{task_id}/task-requests",
    tag = "task-requests",
    params(("task_id" = String, Path, description = "The requesting Task")),
    request_body = CreateTaskRequestRequest,
    responses(
        (status = 200, description = "Request shown in the thread", body = TaskRequestResponse),
        (status = 400, description = "Invalid request", body = moatless_api_schemas::error::ErrorBody),
        (status = 403, description = "The Task may not request one", body = moatless_api_schemas::error::ErrorBody),
        (status = 404, description = "Task not found", body = moatless_api_schemas::error::ErrorBody)
    )
)]
pub async fn create_task_request(
    State(requests): State<Arc<TaskRequests>>,
    auth: AuthUser,
    Path(task_id): Path<String>,
    Json(req): Json<CreateTaskRequestRequest>,
) -> Result<Json<TaskRequestResponse>, TaskRequestError> {
    let asked = requests
        .request(
            &auth.scope_context(),
            &task_id,
            NewTaskRequest {
                workspace: req.workspace,
                message: req.message,
                reason: req.reason,
            },
        )
        .await?;
    Ok(Json(TaskRequestResponse {
        request_id: asked.request_id,
        workspace: asked.workspace,
    }))
}

/// Send a follow-up to the Task an approved request created, while its link
/// is open.
#[utoipa::path(
    post,
    path = "/api/v1/tasks/{task_id}/task-requests/{request_id}/messages",
    tag = "task-requests",
    params(
        ("task_id" = String, Path, description = "The requesting Task"),
        ("request_id" = Uuid, Path, description = "The request")
    ),
    request_body = TaskRequestFollowUpRequest,
    responses(
        (status = 200, description = "Follow-up sent", body = TaskRequestFollowUpResponse),
        (status = 400, description = "Invalid message", body = moatless_api_schemas::error::ErrorBody),
        (status = 404, description = "Task or request not found", body = moatless_api_schemas::error::ErrorBody),
        (status = 409, description = "The link is closed", body = moatless_api_schemas::error::ErrorBody)
    )
)]
pub async fn follow_up_task_request(
    State(requests): State<Arc<TaskRequests>>,
    auth: AuthUser,
    Path((task_id, request_id)): Path<(String, Uuid)>,
    Json(req): Json<TaskRequestFollowUpRequest>,
) -> Result<Json<TaskRequestFollowUpResponse>, TaskRequestError> {
    let target = requests
        .follow_up(&auth.scope_context(), &task_id, request_id, &req.message)
        .await?;
    Ok(Json(TaskRequestFollowUpResponse { task_id: target }))
}
