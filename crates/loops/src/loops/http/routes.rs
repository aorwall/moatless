//! Loop HTTP surface: the documented `/api/v1/loops` read routes and `run`.

use super::handlers;

use std::sync::Arc;

use axum::extract::FromRef;
use utoipa::OpenApi;
use utoipa_axum::{router::OpenApiRouter, routes};

use crate::bindings::operations::Bindings;
use crate::loops::operations::Loops;
use moatless_adapter_model::registry::Adapters;
use moatless_core::http_auth::UserTokenVerifier;
use moatless_ports::sandbox::SandboxWaker;
use moatless_ports::task::{MessageAcceptor, TaskOpener, TaskReader};

#[derive(OpenApi)]
#[openapi(
    tags((name = "loops", description = "Loops — standing definitions of recurring agent work")),
    paths(
        handlers::list_loops,
        handlers::get_loop,
        handlers::list_loop_recent_tasks,
        handlers::run_loop,
    )
)]
pub struct LoopsApiDoc;

/// Build the Loop router.
///
/// Generic over router state `S` so this module names no root type: the caller
/// supplies state via `FromRef<S>`, reaching [`Loops`] and the other seams a
/// handler depends on.
pub fn loops_router<S>(state: S) -> (axum::Router, utoipa::openapi::OpenApi)
where
    S: Clone + Send + Sync + 'static,
    Arc<Loops>: FromRef<S>,
    Arc<Bindings>: FromRef<S>,
    Arc<dyn UserTokenVerifier>: FromRef<S>,
    Arc<dyn TaskReader>: FromRef<S>,
    Arc<dyn MessageAcceptor>: FromRef<S>,
    Option<Arc<Adapters>>: FromRef<S>,
    Arc<dyn TaskOpener>: FromRef<S>,
    Arc<dyn SandboxWaker>: FromRef<S>,
{
    let (router, api) = OpenApiRouter::with_openapi(LoopsApiDoc::openapi())
        .routes(routes!(handlers::list_loops))
        .routes(routes!(handlers::get_loop))
        .routes(routes!(handlers::list_loop_recent_tasks))
        .routes(routes!(handlers::run_loop))
        .with_state(state)
        .split_for_parts();

    (router, api)
}
