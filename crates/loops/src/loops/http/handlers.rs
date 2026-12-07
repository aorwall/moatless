use std::sync::Arc;

use moatless_types::adapter::AdapterKind;

use axum::Json;
use axum::extract::{Path, Query, State};
use moatless_api_schemas::bindings::TaskBindingResponse;
use moatless_api_schemas::enums::TaskStatus;
use moatless_api_schemas::loops::{
    Loop, LoopRecentTaskItem, LoopRecentTaskSummary, RunLoopRequest, RunLoopResponse,
};
use serde::Deserialize;
use utoipa::ToSchema;

use crate::bindings::dao::LoopRecentTaskRow;
use crate::bindings::operations::Bindings;
use crate::loops::firing::loop_firing::FiringPorts;
use crate::loops::http::projection::LoopFilter;
use crate::loops::http::projection::loop_response;
use crate::loops::models::LoopListFilter;
use crate::loops::operations::Loops;
use moatless_adapter_model::error::AdapterError;
use moatless_adapter_model::registry::Adapters;
use moatless_core::http_auth::AuthUser;
use moatless_ports::sandbox::SandboxWaker;
use moatless_ports::task::{MessageAcceptor, TaskOpener, TaskReader};

#[derive(Debug, Deserialize, ToSchema)]
pub struct RecentTasksQuery {
    pub limit: Option<u32>,
}

fn map_recent_task_item(row: &LoopRecentTaskRow) -> LoopRecentTaskItem {
    let status = TaskStatus::try_from(row.status.as_str()).unwrap_or(TaskStatus::Open);
    let binding = match (
        row.binding_id.as_ref(),
        row.adapter_kind.as_ref(),
        row.connection_id.as_ref(),
        row.subject_kind.as_ref(),
        row.subject_key.as_ref(),
        row.destination_config.as_ref(),
        row.metadata.as_ref(),
        row.origin.as_ref(),
        row.binding_created_at,
        row.last_event_at,
    ) {
        (
            Some(id),
            Some(provider),
            Some(connection_id),
            Some(subject_kind),
            Some(subject_key),
            Some(destination_config),
            Some(metadata),
            Some(origin),
            Some(binding_created_at),
            Some(last_event_at),
        ) => Some(TaskBindingResponse {
            id: id.clone(),
            task_id: row.task_id.clone(),
            adapter_kind: (AdapterKind::parse_or_webhook(provider)),
            connection_id: connection_id.clone(),
            loop_id: row.loop_id.clone(),
            subject_kind: subject_kind.clone(),
            subject_key: subject_key.clone(),
            destination_config: destination_config.clone(),
            metadata: metadata.clone(),
            last_external_event_id: row.last_external_event_id.clone(),
            origin: origin.clone(),
            created_at: binding_created_at.to_rfc3339(),
            last_event_at: last_event_at.to_rfc3339(),
        }),
        _ => None,
    };
    LoopRecentTaskItem {
        task: LoopRecentTaskSummary {
            task_id: row.task_id.clone(),
            short_id: row.short_id.clone(),
            title: row.title.clone().unwrap_or_default(),
            status,
            created_at: row.task_created_at.clone(),
        },
        binding,
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/loops",
    tag = "loops",
    responses((status = 200, description = "Loops", body = Vec<Loop>))
)]
pub async fn list_loops(
    State(loops): State<Arc<Loops>>,
    auth: AuthUser,
    Query(query): Query<LoopFilter>,
) -> Result<Json<Vec<Loop>>, AdapterError> {
    let ctx = auth.scope_context();
    let kind = query.kind.map(|kind| kind.as_str().to_string());
    let adapter_kind = query
        .adapter_kind
        .map(|adapter_kind| adapter_kind.as_str().to_string());
    let records = loops
        .list(
            &ctx,
            LoopListFilter {
                kind: kind.as_deref(),
                adapter_kind: adapter_kind.as_deref(),
            },
        )
        .await?;
    Ok(Json(records.iter().map(loop_response).collect()))
}

#[utoipa::path(
    get,
    path = "/api/v1/loops/{id}",
    tag = "loops",
    params(("id" = String, Path, description = "Loop id")),
    responses(
        (status = 200, description = "Loop", body = Loop),
        (status = 404, description = "Not found", body = moatless_api_schemas::error::ErrorBody),
    )
)]
pub async fn get_loop(
    State(loops): State<Arc<Loops>>,
    auth: AuthUser,
    Path(id): Path<String>,
) -> Result<Json<Loop>, AdapterError> {
    let record = loops.load_for_auth(&auth.scope_context(), &id).await?;
    Ok(Json(loop_response(&record)))
}

#[utoipa::path(
    get,
    path = "/api/v1/loops/{id}/tasks",
    tag = "loops",
    params(
        ("id" = String, Path, description = "Loop id"),
        ("limit" = Option<u32>, Query, description = "Max items, default 10, cap 50"),
    ),
    responses((status = 200, body = Vec<LoopRecentTaskItem>))
)]
pub async fn list_loop_recent_tasks(
    State(loops): State<Arc<Loops>>,
    State(task_bindings): State<Arc<Bindings>>,
    auth: AuthUser,
    Path(id): Path<String>,
    Query(query): Query<RecentTasksQuery>,
) -> Result<Json<Vec<LoopRecentTaskItem>>, AdapterError> {
    let _ = loops.load_for_auth(&auth.scope_context(), &id).await?;
    let limit = query.limit.unwrap_or(10).min(50) as i64;
    let rows = task_bindings.recent_for_loop(&id, limit).await?;
    Ok(Json(rows.iter().map(map_recent_task_item).collect()))
}

#[utoipa::path(
    post,
    path = "/api/v1/loops/{id}/run",
    tag = "loops",
    request_body = RunLoopRequest,
    responses(
        (status = 200, description = "Loop fired", body = RunLoopResponse),
        (status = 400, description = "No message to fire with", body = moatless_api_schemas::error::ErrorBody),
        (status = 403, description = "Caller is not an administrator", body = moatless_api_schemas::error::ErrorBody),
        (status = 404, description = "Loop, or its workspace repository, not found", body = moatless_api_schemas::error::ErrorBody),
        (status = 409, description = "Loop has no approved run-as user", body = moatless_api_schemas::error::ErrorBody)
    )
)]
#[expect(clippy::too_many_arguments, reason = "one extractor per firing port")]
pub async fn run_loop(
    State(loops): State<Arc<Loops>>,
    State(tasks): State<Arc<dyn TaskReader>>,
    State(message_send): State<Arc<dyn MessageAcceptor>>,
    State(adapters): State<Option<Arc<Adapters>>>,
    State(task_creation): State<Arc<dyn TaskOpener>>,
    State(sandbox_waker): State<Arc<dyn SandboxWaker>>,
    auth: AuthUser,
    Path(id): Path<String>,
    Json(req): Json<RunLoopRequest>,
) -> Result<Json<RunLoopResponse>, AdapterError> {
    let ports = FiringPorts {
        tasks,
        message_send,
        adapters,
        task_creation,
        sandbox_waker,
    };
    let task_id = loops
        .run_now(&ports, &auth.scope_context(), &id, req.message)
        .await?;
    Ok(Json(RunLoopResponse { task_id }))
}
