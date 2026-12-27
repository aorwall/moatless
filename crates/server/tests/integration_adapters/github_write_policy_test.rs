#![cfg(feature = "db-tests")]
#![expect(clippy::unwrap_used, reason = "tests fail by panicking")]
//! The `moat gh` routes under the Workspace's source control policy. No
//! GitHub adapter is installed, so a write the policy lets through answers 400
//! "not configured" and one it refuses 403.

use axum::http::StatusCode;
use moatless_backend::adapters::routes::adapter_router;
use moatless_backend::state::AppState;
use moatless_core::proxy_rules::ProxyPolicyMode;
use moatless_types::auth::{AuthMethod, TokenSandbox};
use moatless_types::source_control::{SourceControlProviderKind, SourceControlRepo};
use moatless_workspace_types::repository::RepositoryRemote;
use serde_json::json;
use sqlx::PgPool;
use tower::ServiceExt;

use crate::common::{self, USER_1};

const TASK: &str = "t-gh";

/// A task of `USER_1` in a Workspace placing `acme/api`, under `mode`.
async fn state(pool: PgPool, mode: ProxyPolicyMode) -> AppState {
    let mut repository = common::make_repository_row("repo-gh", USER_1);
    repository.provider = Some(SourceControlProviderKind::Github);
    repository.remote = Some(RepositoryRemote {
        url: "https://github.com/acme/api.git".into(),
        host_repo: Some(SourceControlRepo::github("acme", "api")),
    });
    moatless_workspaces::compose::seed_repository(&pool, &repository)
        .await
        .unwrap();
    common::seed_workspace_placing(&pool, "ws-gh", "repo-gh", USER_1);
    let mut task = common::make_task_row(TASK, USER_1);
    task.workspace_id = Some("ws-gh".to_string());
    moatless_tasks::task::test_support::seed_task(&pool, &task)
        .await
        .unwrap();
    let mut config = common::test_config();
    config.github_proxy_policy_mode = mode;
    common::test_app_state_with_config(pool, config, false)
}

/// The status of each typed write to `repo`, from [`TASK`]'s sandbox when
/// `sandbox`, naming `task_id`.
async fn writes(
    state: &AppState,
    repo: &str,
    sandbox: bool,
    task_id: Option<&str>,
) -> Vec<StatusCode> {
    let mut statuses = Vec::new();
    for (path, body) in [
        (
            "pulls",
            json!({ "title": "Fix it", "head": "fix", "base": "main" }),
        ),
        ("issues/7/comments", json!({ "body": "Fixed." })),
        ("pulls/7/comments/70/replies", json!({ "body": "Fixed." })),
    ] {
        let mut body = body;
        body["taskId"] = json!(task_id);
        let uri = format!("/api/v1/github/repos/{repo}/{path}");
        let mut request = common::authed_json_request("POST", &uri, USER_1, body);
        if sandbox {
            request.extensions_mut().insert(AuthMethod::UserToken);
            request
                .extensions_mut()
                .insert(TokenSandbox(TASK.to_string()));
        }
        let (router, _) = adapter_router(state.clone());
        statuses.push(router.oneshot(request).await.unwrap().status());
    }
    statuses
}

#[sqlx::test]
async fn a_task_writes_only_to_its_workspaces_repositories(pool: PgPool) {
    let state = state(pool, ProxyPolicyMode::Enforce).await;

    assert_eq!(
        writes(&state, "acme/api", true, Some(TASK)).await,
        [StatusCode::BAD_REQUEST; 3]
    );
    assert_eq!(
        writes(&state, "acme/elsewhere", true, Some(TASK)).await,
        [StatusCode::FORBIDDEN; 3]
    );
    assert_eq!(
        writes(&state, "acme/elsewhere", true, None).await,
        [StatusCode::FORBIDDEN; 3],
        "a sandbox's write is its own task's, named or not"
    );
    assert_eq!(
        writes(&state, "acme/elsewhere", false, Some(TASK)).await,
        [StatusCode::FORBIDDEN; 3]
    );
}

#[sqlx::test]
async fn a_person_s_own_write_has_no_workspace_to_scope_it(pool: PgPool) {
    let state = state(pool, ProxyPolicyMode::Enforce).await;

    assert_eq!(
        writes(&state, "acme/elsewhere", false, None).await,
        [StatusCode::BAD_REQUEST; 3]
    );
}

#[sqlx::test]
async fn log_mode_refuses_no_write(pool: PgPool) {
    let state = state(pool, ProxyPolicyMode::Log).await;

    assert_eq!(
        writes(&state, "acme/elsewhere", true, Some(TASK)).await,
        [StatusCode::BAD_REQUEST; 3]
    );
}
