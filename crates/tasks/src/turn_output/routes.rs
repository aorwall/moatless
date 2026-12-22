//! Turn output API routes with OpenAPI documentation.

use std::sync::Arc;

use axum::extract::FromRef;
use utoipa::OpenApi;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use super::handlers;
use super::service::TurnOutputs;
use moatless_core::http_auth::UserTokenVerifier;

#[derive(OpenApi)]
#[openapi(
    tags((name = "turn-output", description = "The checked result a turn returns as data")),
    paths(handlers::submit_turn_output, handlers::get_turn_output)
)]
pub struct TurnOutputApiDoc;

/// Build the turn output router, generic over router state `S` like
/// [`crate::feedback::routes::feedback_router`].
pub fn turn_output_router<S>(state: S) -> (axum::Router, utoipa::openapi::OpenApi)
where
    S: Clone + Send + Sync + 'static,
    Arc<TurnOutputs>: FromRef<S>,
    Arc<dyn UserTokenVerifier>: FromRef<S>,
{
    OpenApiRouter::with_openapi(TurnOutputApiDoc::openapi())
        .routes(routes!(
            handlers::submit_turn_output,
            handlers::get_turn_output
        ))
        .with_state(state)
        .split_for_parts()
}
