use crate::state::AppState;
use axum::Json;
use axum::extract::{Path, State};
use moatless_adapter_model::error::AdapterError;
use moatless_api_schemas::adapters::{
    AdapterSendRequest, AdapterSendResponse, OpenTaskRoomRequest, OpenTaskRoomResponse,
};
use moatless_api_schemas::user::{SendDmRequest, SendDmResponse};
use moatless_core::http_auth::AuthUser;
use moatless_types::adapter::AdapterKind;

#[utoipa::path(
    get,
    path = "/api/v1/adapters",
    tag = "adapters",
    responses((status = 200, description = "Configured adapter names", body = Vec<String>))
)]
pub async fn list_adapters(State(state): State<AppState>) -> Json<Vec<String>> {
    let types = state
        .adapters
        .as_ref()
        .map_or_default(|p| p.registered_types());

    let adapters = types
        .into_iter()
        .map(|t| match t {
            AdapterKind::Slack => "slack".to_string(),
            AdapterKind::Github => "github".to_string(),
            AdapterKind::PullRequest => "github".to_string(),
            AdapterKind::Linear => "linear".to_string(),
            AdapterKind::Forgejo => "forgejo".to_string(),
            AdapterKind::Webhook => "webhook".to_string(),
        })
        .collect();

    Json(adapters)
}

#[utoipa::path(
    post,
    path = "/api/v1/adapters/send",
    tag = "adapters",
    request_body = AdapterSendRequest,
    responses(
        (status = 200, description = "Adapter send result", body = AdapterSendResponse),
        (status = 400, description = "Invalid request", body = moatless_api_schemas::error::ErrorBody),
        (status = 404, description = "Connection or task not found", body = moatless_api_schemas::error::ErrorBody),
    )
)]
pub async fn adapter_send(
    State(commands): State<std::sync::Arc<super::operations::AdapterCommands>>,
    caller: Option<axum::Extension<moatless_core::decision_log::SandboxCaller>>,
    auth: AuthUser,
    Json(req): Json<AdapterSendRequest>,
) -> Result<Json<AdapterSendResponse>, AdapterError> {
    let caller = caller.map(|axum::Extension(c)| c);
    commands
        .adapter_send(&auth.scope_context(), caller.as_ref(), req)
        .await
        .map(Json)
}

#[utoipa::path(
    post,
    path = "/api/v1/tasks/{task_id}/room",
    tag = "adapters",
    params(("task_id" = String, Path, description = "Task ID")),
    request_body = OpenTaskRoomRequest,
    responses(
        (status = 200, description = "Room requested", body = OpenTaskRoomResponse),
        (status = 400, description = "Invalid request", body = moatless_api_schemas::error::ErrorBody),
        (status = 404, description = "Task or connection not found", body = moatless_api_schemas::error::ErrorBody),
    )
)]
pub async fn open_task_room(
    State(commands): State<std::sync::Arc<super::operations::AdapterCommands>>,
    auth: AuthUser,
    Path(task_id): Path<String>,
    Json(req): Json<OpenTaskRoomRequest>,
) -> Result<Json<OpenTaskRoomResponse>, AdapterError> {
    commands
        .open_task_room(&auth.scope_context(), &task_id, req)
        .await
        .map(Json)
}

#[utoipa::path(
    post,
    path = "/api/v1/users/{login}/dm",
    tag = "users",
    params(("login" = String, Path, description = "Moatless user login")),
    request_body = SendDmRequest,
    responses(
        (status = 200, description = "DM sent", body = SendDmResponse),
        (status = 400, description = "Invalid request", body = moatless_api_schemas::error::ErrorBody),
        (status = 404, description = "User or provider mapping not found", body = moatless_api_schemas::error::ErrorBody),
    )
)]
pub async fn send_user_dm(
    State(commands): State<std::sync::Arc<super::operations::AdapterCommands>>,
    auth: AuthUser,
    Path(login): Path<String>,
    Json(req): Json<SendDmRequest>,
) -> Result<Json<SendDmResponse>, AdapterError> {
    commands
        .send_user_dm(&auth.scope_context(), login, req)
        .await
        .map(Json)
}
