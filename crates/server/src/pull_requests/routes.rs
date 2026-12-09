//! `/api/v1/repositories/{repository_id}/pull-requests`.

use utoipa::OpenApi;
use utoipa_axum::{router::OpenApiRouter, routes};

use super::handlers;
use crate::state::AppState;

#[derive(OpenApi)]
#[openapi(paths(
    handlers::create_pull_request,
    handlers::list_pull_requests,
    handlers::view_pull_request,
    handlers::edit_pull_request,
    handlers::pull_request_checks,
    handlers::comment_on_pull_request
))]
pub struct PullRequestsApiDoc;

/// The pull request router with its OpenAPI metadata.
pub fn pull_requests_router(state: AppState) -> (axum::Router, utoipa::openapi::OpenApi) {
    OpenApiRouter::with_openapi(PullRequestsApiDoc::openapi())
        .routes(routes!(
            handlers::create_pull_request,
            handlers::list_pull_requests
        ))
        .routes(routes!(
            handlers::view_pull_request,
            handlers::edit_pull_request
        ))
        .routes(routes!(handlers::pull_request_checks))
        .routes(routes!(handlers::comment_on_pull_request))
        .with_state(state)
        .split_for_parts()
}
