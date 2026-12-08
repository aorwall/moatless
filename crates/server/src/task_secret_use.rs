//! `GET /api/v1/tasks/{task_id}/secrets` and `POST …/secrets/use`: a Task's
//! own sandbox lists its task secrets and fetches their values for one
//! `moat secret run`. Only that Task's sandbox token is accepted.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use moatless_core::error::error_response;
use moatless_identity::secret::error::SecretError;
use moatless_identity::secret::schemas::TaskSecretMetadata;
use moatless_identity::secret::task_secrets::TaskSecrets;
use moatless_tasks::task_turn::operations::TaskTurns;
use serde::{Deserialize, Serialize};
use tracing::warn;
use utoipa::OpenApi;
use utoipa_axum::{router::OpenApiRouter, routes};

use crate::proxy::caller::{CallerError, SandboxCallers, SandboxScope};

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UseTaskSecretsRequest {
    pub keys: Vec<String>,
}

/// The values of one use. Never logged: no `Debug`.
#[derive(Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UseTaskSecretsResponse {
    pub values: BTreeMap<String, String>,
}

/// The most keys one `moat secret run` may name.
const MAX_KEYS: usize = 32;

type Refusal = (StatusCode, String);

/// Answers a Task's own sandbox about its task secrets.
pub struct TaskSecretAccess {
    callers: Arc<SandboxCallers>,
    secrets: Arc<TaskSecrets>,
    turns: Arc<TaskTurns>,
}

impl TaskSecretAccess {
    pub(crate) fn new(
        callers: Arc<SandboxCallers>,
        secrets: Arc<TaskSecrets>,
        turns: Arc<TaskTurns>,
    ) -> Self {
        Self {
            callers,
            secrets,
            turns,
        }
    }

    async fn caller(&self, token: Option<&str>, task_id: &str) -> Result<SandboxScope, Refusal> {
        let scope = self
            .callers
            .authenticate(token)
            .await
            .map_err(|e| match e {
                CallerError::Upstream(message) => (StatusCode::SERVICE_UNAVAILABLE, message),
                CallerError::Unauthorized(_) | CallerError::SandboxGone => (
                    StatusCode::UNAUTHORIZED,
                    format!("Only a task's own sandbox reads its secrets: {e}"),
                ),
            })?;
        own_task(&scope, task_id)?;
        Ok(scope)
    }

    async fn list(
        &self,
        token: Option<&str>,
        task_id: &str,
    ) -> Result<Vec<TaskSecretMetadata>, Refusal> {
        self.caller(token, task_id).await?;
        self.secrets.list(task_id).await.map_err(refusal)
    }

    async fn take(
        &self,
        token: Option<&str>,
        task_id: &str,
        keys: &[String],
    ) -> Result<UseTaskSecretsResponse, Refusal> {
        if keys.len() > MAX_KEYS {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("Name at most {MAX_KEYS} keys."),
            ));
        }
        let scope = self.caller(token, task_id).await?;
        let turn = self.turns.in_flight_turn(task_id).await.map_err(|e| {
            warn!(error = %e, task_id, "Failed to read the Turn in flight");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "Failed to read the task's turn".to_string(),
            )
        })?;
        let values = self
            .secrets
            .take(task_id, &scope.user, keys, turn)
            .await
            .map_err(refusal)?;
        Ok(UseTaskSecretsResponse {
            values: values.into_iter().collect(),
        })
    }
}

/// Refuses a sandbox whose token names another Task than `task_id`.
fn own_task(scope: &SandboxScope, task_id: &str) -> Result<(), Refusal> {
    if scope.task.as_deref() == Some(task_id) {
        Ok(())
    } else {
        Err((
            StatusCode::FORBIDDEN,
            "A sandbox reads only its own task's secrets".to_string(),
        ))
    }
}

fn refusal(error: SecretError) -> Refusal {
    match error {
        SecretError::NotFound(message) => (StatusCode::NOT_FOUND, message),
        SecretError::BadRequest(message) => (StatusCode::BAD_REQUEST, message),
        other => {
            warn!(error = %other, "Failed to read task secrets");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "Failed to read the task's secrets".to_string(),
            )
        }
    }
}

fn token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("x-user-token")
        .and_then(|value| value.to_str().ok())
}

/// This Task's task secrets, without their values. Only the Task's own
/// sandbox token can call it.
#[utoipa::path(
    get,
    path = "/api/v1/tasks/{task_id}/secrets",
    tag = "secrets",
    params(("task_id" = String, Path, description = "Task identifier")),
    responses(
        (status = 200, description = "The task's secrets", body = [TaskSecretMetadata]),
        (status = 401, description = "Not a sandbox token", body = moatless_api_schemas::error::ErrorBody),
        (status = 403, description = "Another task's sandbox", body = moatless_api_schemas::error::ErrorBody)
    )
)]
pub async fn list_task_secrets(
    State(access): State<Arc<TaskSecretAccess>>,
    Path(task_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    match access.list(token(&headers), &task_id).await {
        Ok(found) => Json(found).into_response(),
        Err((status, message)) => error_response(status, message),
    }
}

/// The values of `keys` for one `moat secret run`, recording the use and
/// deleting what it spends. Only the Task's own sandbox token can call it.
#[utoipa::path(
    post,
    path = "/api/v1/tasks/{task_id}/secrets/use",
    tag = "secrets",
    params(("task_id" = String, Path, description = "Task identifier")),
    request_body = UseTaskSecretsRequest,
    responses(
        (status = 200, description = "The values, by key", body = UseTaskSecretsResponse),
        (status = 401, description = "Not a sandbox token", body = moatless_api_schemas::error::ErrorBody),
        (status = 403, description = "Another task's sandbox", body = moatless_api_schemas::error::ErrorBody),
        (status = 404, description = "A key is not a secret of this task", body = moatless_api_schemas::error::ErrorBody)
    )
)]
pub async fn use_task_secrets(
    State(access): State<Arc<TaskSecretAccess>>,
    Path(task_id): Path<String>,
    headers: HeaderMap,
    Json(req): Json<UseTaskSecretsRequest>,
) -> Response {
    match access.take(token(&headers), &task_id, &req.keys).await {
        Ok(found) => Json(found).into_response(),
        Err((status, message)) => error_response(status, message),
    }
}

#[derive(OpenApi)]
#[openapi(
    paths(list_task_secrets, use_task_secrets),
    components(schemas(TaskSecretMetadata, UseTaskSecretsRequest, UseTaskSecretsResponse))
)]
pub struct TaskSecretApiDoc;

pub fn task_secret_router(
    access: Arc<TaskSecretAccess>,
) -> (axum::Router, utoipa::openapi::OpenApi) {
    OpenApiRouter::with_openapi(TaskSecretApiDoc::openapi())
        .routes(routes!(list_task_secrets))
        .routes(routes!(use_task_secrets))
        .with_state(access)
        .split_for_parts()
}

#[cfg(test)]
mod tests {
    use moatless_types::attribution::Attribution;

    use super::*;

    fn scope(task: Option<&str>) -> SandboxScope {
        SandboxScope {
            sandbox: "sandbox-a".to_string(),
            token_user: "user-1".to_string(),
            user: "user-1".to_string(),
            workspace: "ws-1".to_string(),
            run_as: None,
            service_account: None,
            attribution: Attribution::default(),
            task: task.map(str::to_string),
        }
    }

    fn access() -> TaskSecretAccess {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(100))
            .connect_lazy("postgres://postgres@127.0.0.1:1/none")
            .expect("a lazy pool");
        let graph = moatless_sandbox_control::compose::sandbox_graph(pool.clone());
        TaskSecretAccess::new(
            Arc::new(SandboxCallers::new(
                graph.sandbox_ingress(),
                graph.token_generations(),
                Some("secret".into()),
            )),
            moatless_identity::compose::task_secrets(pool.clone(), None),
            moatless_tasks::compose::task_graph(pool).task_turns(),
        )
    }

    #[test]
    fn a_sandbox_reaches_only_its_own_task() {
        assert!(own_task(&scope(Some("task-a")), "task-a").is_ok());
        for other in [scope(Some("task-a")), scope(None)] {
            let (status, _) = own_task(&other, "task-b").unwrap_err();
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
    }

    #[tokio::test]
    async fn a_call_without_a_sandbox_token_is_unauthorized() {
        let access = access();
        let (status, _) = access.list(None, "task-a").await.unwrap_err();
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let Err((status, _)) = access.take(None, "task-a", &["KEY".to_string()]).await else {
            panic!("a call without a token was answered");
        };
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
}
