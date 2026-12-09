//! Workspace API routes with OpenAPI documentation.

use std::sync::Arc;

use axum::extract::FromRef;
use utoipa::OpenApi;
use utoipa_axum::{router::OpenApiRouter, routes};

use super::handlers;
use super::operations::Workspaces;
use moatless_core::http_auth::UserTokenVerifier;

#[derive(OpenApi)]
#[openapi(
    tags(
        (name = "workspaces", description = "Workspaces synced from git"),
    ),
    paths(
        handlers::list_workspaces,
        handlers::get_workspace,
    )
)]
pub struct WorkspaceApiDoc;

/// Build the workspace router with OpenAPI metadata.
///
/// Generic over `S` so this module names no root type; handlers reach their
/// ports (`Arc<Workspaces>`, `UserTokenVerifier`) through `FromRef<S>`.
pub fn workspace_router<S>(state: S) -> (axum::Router, utoipa::openapi::OpenApi)
where
    S: Clone + Send + Sync + 'static,
    Arc<Workspaces>: FromRef<S>,
    Arc<dyn UserTokenVerifier>: FromRef<S>,
{
    let (router, api) = OpenApiRouter::with_openapi(WorkspaceApiDoc::openapi())
        .routes(routes!(handlers::list_workspaces))
        .routes(routes!(handlers::get_workspace))
        .with_state(state)
        .split_for_parts();

    (router, api)
}
