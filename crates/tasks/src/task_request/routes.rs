//! Task request API routes with OpenAPI documentation.

use std::sync::Arc;

use axum::extract::FromRef;
use utoipa::OpenApi;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use super::handlers;
use super::service::TaskRequests;
use moatless_core::http_auth::UserTokenVerifier;

#[derive(OpenApi)]
#[openapi(
    tags((name = "task-requests", description = "Tasks an agent asks a person to start elsewhere")),
    paths(handlers::create_task_request, handlers::follow_up_task_request)
)]
pub struct TaskRequestApiDoc;

/// Build the task request router, generic over router state `S` like
/// [`crate::feedback::routes::feedback_router`].
pub fn task_request_router<S>(state: S) -> (axum::Router, utoipa::openapi::OpenApi)
where
    S: Clone + Send + Sync + 'static,
    Arc<TaskRequests>: FromRef<S>,
    Arc<dyn UserTokenVerifier>: FromRef<S>,
{
    OpenApiRouter::with_openapi(TaskRequestApiDoc::openapi())
        .routes(routes!(handlers::create_task_request))
        .routes(routes!(handlers::follow_up_task_request))
        .with_state(state)
        .split_for_parts()
}
