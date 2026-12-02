//! `GET /api/v1/secrets/{key}/placeholder`: the placeholder a sandbox holds for
//! one of its network secrets, for a key saved after its credentials were
//! fetched.

use moatless_core::token_keys::TokenKeys;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use moatless_core::error::error_response;
use moatless_ports::identity::SecretResolver;
use moatless_sandbox_control::secrets::resolve_task_actor;
use moatless_workspace_ports::WorkspaceResolver;
use sandbox_proto::auth::network_secret_placeholder;
use serde::Serialize;
use tracing::warn;
use utoipa::OpenApi;
use utoipa_axum::{router::OpenApiRouter, routes};

use crate::proxy::caller::{CallerError, SandboxCallers, SandboxScope};

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct NetworkSecretPlaceholderResponse {
    pub key: String,
    pub placeholder: String,
    pub allowed_hosts: Vec<String>,
}

/// Answers a sandbox's placeholder lookups, for the identity its credentials
/// resolve for, as `GetCredentials` and the zone check resolve it.
pub struct PlaceholderLookup {
    callers: Arc<SandboxCallers>,
    secrets: Arc<dyn SecretResolver>,
    workspaces: Arc<dyn WorkspaceResolver>,
    /// `TASK_TOKEN_SECRET`; without it `callers` authenticates no sandbox.
    task_token_keys: Option<TokenKeys>,
}

impl PlaceholderLookup {
    pub(crate) fn new(
        callers: Arc<SandboxCallers>,
        secrets: Arc<dyn SecretResolver>,
        workspaces: Arc<dyn WorkspaceResolver>,
        task_token_keys: Option<TokenKeys>,
    ) -> Self {
        Self {
            callers,
            secrets,
            workspaces,
            task_token_keys,
        }
    }

    async fn lookup(
        &self,
        task_token: Option<&str>,
        key: &str,
    ) -> Result<NetworkSecretPlaceholderResponse, (StatusCode, String)> {
        let scope = self
            .callers
            .authenticate(task_token)
            .await
            .map_err(|e| match e {
                CallerError::Upstream(message) => (StatusCode::SERVICE_UNAVAILABLE, message),
                CallerError::Unauthorized(_) | CallerError::SandboxGone => (
                    StatusCode::UNAUTHORIZED,
                    format!("Only a sandbox holds placeholders: {e}"),
                ),
            })?;
        self.for_scope(&scope, key).await
    }

    /// [`Self::lookup`] for a caller already authenticated as `scope`.
    async fn for_scope(
        &self,
        scope: &SandboxScope,
        key: &str,
    ) -> Result<NetworkSecretPlaceholderResponse, (StatusCode, String)> {
        let keys = self.task_token_keys.as_ref().ok_or_else(|| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "This deployment mints no task tokens".to_string(),
            )
        })?;
        let actor = resolve_task_actor(
            Some(&self.workspaces),
            Some(&scope.workspace),
            scope.run_as.as_deref(),
            &scope.user,
        )
        .await;
        let network = self
            .secrets
            .network_keys(actor.user_id())
            .await
            .map_err(|e| {
                warn!(error = %e, user_id = actor.user_id(), "Failed to list the network secrets");
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Failed to read the network secrets".to_string(),
                )
            })?;
        let (key, allowed_hosts) = network
            .into_iter()
            .find(|(name, _)| name == key)
            .ok_or_else(|| {
                (
                    StatusCode::NOT_FOUND,
                    format!(
                        "{key} is not a network secret of Moatless user {}",
                        actor.user_id()
                    ),
                )
            })?;
        Ok(NetworkSecretPlaceholderResponse {
            placeholder: network_secret_placeholder(keys.signing(), &scope.sandbox, &key),
            key,
            allowed_hosts,
        })
    }
}

/// The placeholder this sandbox holds for network secret `key`. Only a
/// sandbox token can call it.
#[utoipa::path(
    get,
    path = "/api/v1/secrets/{key}/placeholder",
    tag = "secrets",
    params(("key" = String, Path, description = "Secret key")),
    responses(
        (status = 200, description = "The placeholder and the hosts it works for", body = NetworkSecretPlaceholderResponse),
        (status = 401, description = "Not a sandbox's own token", body = moatless_api_schemas::error::ErrorBody),
        (status = 404, description = "No network secret of that key", body = moatless_api_schemas::error::ErrorBody),
        (status = 503, description = "No task tokens are minted here, or a lookup failed", body = moatless_api_schemas::error::ErrorBody)
    )
)]
pub async fn get_network_secret_placeholder(
    State(lookup): State<Arc<PlaceholderLookup>>,
    Path(key): Path<String>,
    headers: HeaderMap,
) -> Response {
    let token = headers
        .get("x-user-token")
        .and_then(|value| value.to_str().ok());
    match lookup.lookup(token, &key).await {
        Ok(found) => Json(found).into_response(),
        Err((status, message)) => error_response(status, message),
    }
}

#[derive(OpenApi)]
#[openapi(
    paths(get_network_secret_placeholder),
    components(schemas(NetworkSecretPlaceholderResponse))
)]
pub struct NetworkSecretPlaceholderApiDoc;

pub fn network_secret_placeholder_router(
    lookup: Arc<PlaceholderLookup>,
) -> (axum::Router, utoipa::openapi::OpenApi) {
    OpenApiRouter::with_openapi(NetworkSecretPlaceholderApiDoc::openapi())
        .routes(routes!(get_network_secret_placeholder))
        .with_state(lookup)
        .split_for_parts()
}

#[cfg(test)]
mod tests {
    use moatless_ports::identity::MockSecretResolver;
    use moatless_types::attribution::Attribution;
    use moatless_workspace_ports::MockWorkspaceResolver;
    use sandbox_proto::auth::verify_network_secret_placeholder;

    use super::*;

    fn lookup() -> PlaceholderLookup {
        let mut secrets = MockSecretResolver::new();
        secrets.expect_network_keys().returning(|user| {
            Ok(if user == "user-1" {
                vec![(
                    "LINEAR_API_KEY".to_string(),
                    vec!["api.linear.app".to_string()],
                )]
            } else {
                Vec::new()
            })
        });
        let mut workspaces = MockWorkspaceResolver::new();
        workspaces.expect_resolve().returning(|_| Ok(None));
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(100))
            .connect_lazy("postgres://postgres@127.0.0.1:1/none")
            .expect("a lazy pool");
        let graph = moatless_sandbox_control::compose::sandbox_graph(pool);
        PlaceholderLookup::new(
            Arc::new(SandboxCallers::new(
                graph.sandbox_ingress(),
                graph.token_generations(),
                Some("secret".into()),
            )),
            Arc::new(secrets),
            Arc::new(workspaces),
            Some("secret".into()),
        )
    }

    fn scope(user: &str) -> SandboxScope {
        SandboxScope {
            sandbox: "sandbox-1".to_string(),
            token_user: user.to_string(),
            user: user.to_string(),
            workspace: "ws-1".to_string(),
            run_as: None,
            service_account: None,
            attribution: Attribution::default(),
            task: None,
        }
    }

    #[tokio::test]
    async fn a_sandbox_gets_its_own_placeholder_for_a_network_secret() {
        let found = lookup()
            .for_scope(&scope("user-1"), "LINEAR_API_KEY")
            .await
            .unwrap();

        assert_eq!(found.allowed_hosts, ["api.linear.app"]);
        assert_eq!(
            verify_network_secret_placeholder("secret", "sandbox-1", &found.placeholder),
            Some("LINEAR_API_KEY")
        );
    }

    #[tokio::test]
    async fn another_users_key_or_a_plain_one_is_not_found() {
        let lookup = lookup();
        for (user, key) in [("user-2", "LINEAR_API_KEY"), ("user-1", "PLAIN")] {
            let (status, _) = lookup.for_scope(&scope(user), key).await.unwrap_err();
            assert_eq!(status, StatusCode::NOT_FOUND, "{user} {key}");
        }
    }

    #[tokio::test]
    async fn a_call_without_a_sandbox_token_is_unauthorized() {
        let (status, _) = lookup().lookup(None, "LINEAR_API_KEY").await.unwrap_err();
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
}
