//! Action API routes with OpenAPI documentation.

use std::sync::Arc;

use axum::extract::FromRef;
use utoipa::OpenApi;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use super::handlers;
use super::service::Actions;
use moatless_core::http_auth::UserTokenVerifier;

#[derive(OpenApi)]
#[openapi(
    tags((name = "actions", description = "Operations an agent requests and a person approves")),
    paths(handlers::list_actions, handlers::request_action, handlers::action_request_status)
)]
pub struct ActionApiDoc;

/// Build the Action router, generic over router state `S` like
/// [`crate::feedback::routes::feedback_router`].
pub fn action_router<S>(state: S) -> (axum::Router, utoipa::openapi::OpenApi)
where
    S: Clone + Send + Sync + 'static,
    Arc<Actions>: FromRef<S>,
    Arc<dyn UserTokenVerifier>: FromRef<S>,
{
    OpenApiRouter::with_openapi(ActionApiDoc::openapi())
        .routes(routes!(handlers::list_actions))
        .routes(routes!(handlers::request_action))
        .routes(routes!(handlers::action_request_status))
        .with_state(state)
        .split_for_parts()
}
