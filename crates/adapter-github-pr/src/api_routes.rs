//! Typed provider HTTP extraction, response adaptation, and OpenAPI metadata.

use super::adapter::GithubPrAdapter;
use axum::extract::{Path, State};
use axum::{Extension, Json};
use moatless_adapter_model::error::AdapterError;
use moatless_adapter_model::registry::Adapters;
use moatless_api_schemas::github::{
    GithubBindPrRequest, GithubBindPrResponse, GithubCommentRequest, GithubCommentResponse,
    GithubCreatePrRequest, GithubCreatePrResponse, GithubExternalEventRequest,
    GithubExternalEventResponse, GithubReplyRequest,
};
use moatless_core::decision_log::SandboxCaller;
use moatless_core::http_auth::AuthUser;
use moatless_loops::bindings::operations::Bindings;
use moatless_loops::bindings::own_events::OwnEvents;
use moatless_ports::source_control::PullRequestApiWrite;
use moatless_ports::task::TaskReader;
use moatless_types::access_control::ScopeContext;
use moatless_types::source_control::{
    GITHUB_HOST, PullRequestRef, SourceControlProviderKind, SourceControlRepo,
};
use std::sync::Arc;

/// Whether a Workspace may make a pull request write.
#[async_trait::async_trait]
pub trait PullRequestWritePolicy: Send + Sync {
    /// Refuse `write` to `repo` when the Workspace it comes from may not make
    /// it: `sandbox_id`'s own, whichever task the request names, else `task_id`'s.
    /// A person's write naming no task has no Workspace and passes.
    async fn check_write(
        &self,
        ctx: &ScopeContext,
        sandbox_id: Option<&str>,
        task_id: Option<&str>,
        repo: &SourceControlRepo,
        write: PullRequestApiWrite,
    ) -> Result<(), AdapterError>;
}

#[utoipa::path(
    post,
    path = "/api/v1/github/repos/{owner}/{repo}/pulls",
    tag = "github",
    params(
        ("owner" = String, Path, description = "Repository owner (org or user)"),
        ("repo" = String, Path, description = "Repository name"),
    ),
    request_body = GithubCreatePrRequest,
    responses(
        (status = 200, description = "Pull request created", body = GithubCreatePrResponse),
        (status = 400, description = "Bad request / adapter not configured", body = moatless_api_schemas::error::ErrorBody),
        (status = 404, description = "Task not found", body = moatless_api_schemas::error::ErrorBody),
        (status = 502, description = "GitHub API error / no usable GitHub token", body = moatless_api_schemas::error::ErrorBody),
    )
)]
#[expect(
    clippy::too_many_arguments,
    reason = "each argument is an axum extractor the mutation needs"
)]
pub async fn create_pr(
    State(connector): State<Option<Arc<moatless_loops::loops::firing::listen::Connector>>>,
    State(github_pr_provider): State<Option<Arc<GithubPrAdapter>>>,
    State(adapters): State<Option<Arc<Adapters>>>,
    State(tasks): State<Arc<dyn TaskReader>>,
    State(own_events): State<Arc<OwnEvents>>,
    State(policy): State<Arc<dyn PullRequestWritePolicy>>,
    auth: AuthUser,
    Path((owner, repo)): Path<(String, String)>,
    Json(req): Json<GithubCreatePrRequest>,
) -> Result<Json<GithubCreatePrResponse>, AdapterError> {
    policy
        .check_write(
            &auth.scope_context(),
            auth.sandbox_id.as_deref(),
            req.task_id.as_deref(),
            &SourceControlRepo::github(&owner, &repo),
            PullRequestApiWrite::Create,
        )
        .await?;
    super::mutations::create_pr(
        connector,
        github_pr_provider,
        adapters,
        tasks,
        own_events,
        auth.scope_context(),
        &auth.login,
        (owner, repo),
        req,
    )
    .await
    .map(Json)
}

#[utoipa::path(
    post,
    path = "/api/v1/github/repos/{owner}/{repo}/issues/{number}/comments",
    tag = "github",
    params(
        ("owner" = String, Path, description = "Repository owner (org or user)"),
        ("repo" = String, Path, description = "Repository name"),
        ("number" = u64, Path, description = "PR or issue number"),
    ),
    request_body = GithubCommentRequest,
    responses(
        (status = 200, description = "Comment posted", body = GithubCommentResponse),
        (status = 400, description = "Bad request / adapter not configured", body = moatless_api_schemas::error::ErrorBody),
        (status = 404, description = "Task not found", body = moatless_api_schemas::error::ErrorBody),
        (status = 502, description = "GitHub API error / no usable GitHub token", body = moatless_api_schemas::error::ErrorBody),
    )
)]
#[expect(
    clippy::too_many_arguments,
    reason = "an axum handler's width is its extractor list"
)]
pub async fn post_comment(
    State(connector): State<Option<Arc<moatless_loops::loops::firing::listen::Connector>>>,
    State(github_pr_provider): State<Option<Arc<GithubPrAdapter>>>,
    State(tasks): State<Arc<dyn TaskReader>>,
    State(own_events): State<Arc<OwnEvents>>,
    State(bindings): State<Arc<Bindings>>,
    State(policy): State<Arc<dyn PullRequestWritePolicy>>,
    caller: Option<Extension<SandboxCaller>>,
    auth: AuthUser,
    Path((owner, repo, number)): Path<(String, String, u64)>,
    Json(req): Json<GithubCommentRequest>,
) -> Result<Json<GithubCommentResponse>, AdapterError> {
    policy
        .check_write(
            &auth.scope_context(),
            auth.sandbox_id.as_deref(),
            req.task_id.as_deref(),
            &SourceControlRepo::github(&owner, &repo),
            PullRequestApiWrite::Comment(number),
        )
        .await?;
    bindings
        .log_pull_request_write(
            caller.as_deref(),
            "rest",
            &github_pull_request(&owner, &repo, number),
        )
        .await;
    super::mutations::post_comment(
        connector,
        github_pr_provider,
        tasks,
        own_events,
        auth.scope_context(),
        (owner, repo, number),
        req,
    )
    .await
    .map(Json)
}

#[utoipa::path(
    post,
    path = "/api/v1/github/repos/{owner}/{repo}/pulls/{number}/comments/{comment_id}/replies",
    tag = "github",
    params(
        ("owner" = String, Path, description = "Repository owner (org or user)"),
        ("repo" = String, Path, description = "Repository name"),
        ("number" = u64, Path, description = "PR number"),
        ("comment_id" = u64, Path, description = "Review comment id to reply to"),
    ),
    request_body = GithubReplyRequest,
    responses(
        (status = 200, description = "Threaded reply posted", body = GithubCommentResponse),
        (status = 400, description = "Bad request / adapter not configured", body = moatless_api_schemas::error::ErrorBody),
        (status = 404, description = "Task not found, or no review comment this token can reply to", body = moatless_api_schemas::error::ErrorBody),
        (status = 502, description = "GitHub API error / no usable GitHub token", body = moatless_api_schemas::error::ErrorBody),
    )
)]
#[expect(
    clippy::too_many_arguments,
    reason = "an axum handler's width is its extractor list"
)]
pub async fn reply_to_review_comment(
    State(connector): State<Option<Arc<moatless_loops::loops::firing::listen::Connector>>>,
    State(github_pr_provider): State<Option<Arc<GithubPrAdapter>>>,
    State(tasks): State<Arc<dyn TaskReader>>,
    State(own_events): State<Arc<OwnEvents>>,
    State(bindings): State<Arc<Bindings>>,
    State(policy): State<Arc<dyn PullRequestWritePolicy>>,
    caller: Option<Extension<SandboxCaller>>,
    auth: AuthUser,
    Path((owner, repo, number, comment_id)): Path<(String, String, u64, u64)>,
    Json(req): Json<GithubReplyRequest>,
) -> Result<Json<GithubCommentResponse>, AdapterError> {
    policy
        .check_write(
            &auth.scope_context(),
            auth.sandbox_id.as_deref(),
            req.task_id.as_deref(),
            &SourceControlRepo::github(&owner, &repo),
            PullRequestApiWrite::Reply {
                number,
                comment: comment_id,
            },
        )
        .await?;
    bindings
        .log_pull_request_write(
            caller.as_deref(),
            "rest",
            &github_pull_request(&owner, &repo, number),
        )
        .await;
    super::mutations::reply_to_review_comment(
        connector,
        github_pr_provider,
        tasks,
        own_events,
        auth.scope_context(),
        (owner, repo, number, comment_id),
        req,
    )
    .await
    .map(Json)
}

#[utoipa::path(
    post,
    path = "/api/v1/github/repos/{owner}/{repo}/pulls/{number}/bind",
    tag = "github",
    params(
        ("owner" = String, Path, description = "Repository owner (org or user)"),
        ("repo" = String, Path, description = "Repository name"),
        ("number" = u64, Path, description = "PR number"),
    ),
    request_body = GithubBindPrRequest,
    responses(
        (status = 200, description = "Pull request bound to task", body = GithubBindPrResponse),
        (status = 400, description = "Bad request / adapter not configured", body = moatless_api_schemas::error::ErrorBody),
        (status = 404, description = "Task not found", body = moatless_api_schemas::error::ErrorBody),
    )
)]
#[expect(
    clippy::too_many_arguments,
    reason = "an axum handler's width is its extractor list"
)]
pub async fn bind_pr(
    State(connector): State<Option<Arc<moatless_loops::loops::firing::listen::Connector>>>,
    State(github_pr_provider): State<Option<Arc<GithubPrAdapter>>>,
    State(tasks): State<Arc<dyn TaskReader>>,
    State(bindings): State<Arc<Bindings>>,
    caller: Option<Extension<SandboxCaller>>,
    auth: AuthUser,
    Path((owner, repo, number)): Path<(String, String, u64)>,
    Json(req): Json<GithubBindPrRequest>,
) -> Result<Json<GithubBindPrResponse>, AdapterError> {
    bindings
        .log_pull_request_write(
            caller.as_deref(),
            "rest",
            &github_pull_request(&owner, &repo, number),
        )
        .await;
    super::mutations::bind_pr(
        connector,
        github_pr_provider,
        tasks,
        auth.scope_context(),
        (owner, repo, number),
        req,
    )
    .await
    .map(Json)
}

fn github_pull_request(owner: &str, repo: &str, number: u64) -> PullRequestRef {
    PullRequestRef {
        provider: SourceControlProviderKind::Github,
        host: GITHUB_HOST.to_string(),
        owner: owner.to_string(),
        repo: repo.to_string(),
        number,
    }
}

pub use super::pull_request_lookup::{
    DialogPullRequest, find_open_pull_request_for_head, resolve_reference_for_dialog,
};

#[utoipa::path(
    post,
    path = "/api/v1/github/external-events",
    tag = "github",
    request_body = GithubExternalEventRequest,
    responses(
        (status = 200, description = "External event recorded", body = GithubExternalEventResponse),
        (status = 400, description = "Bad request", body = moatless_api_schemas::error::ErrorBody),
        (status = 404, description = "Task not found", body = moatless_api_schemas::error::ErrorBody),
    )
)]
/// Record a GitHub event the caller produced outside the typed routes above.
///
/// `moat gh api` reaches GitHub directly (its endpoint surface is too wide to
/// type), so the caller must self-report the resulting event here instead of it
/// being recorded inline.
pub async fn record_external_event(
    State(tasks): State<Arc<dyn TaskReader>>,
    State(own_events): State<Arc<OwnEvents>>,
    auth: AuthUser,
    Json(req): Json<GithubExternalEventRequest>,
) -> Result<Json<GithubExternalEventResponse>, AdapterError> {
    super::mutations::record_external_event(tasks, own_events, auth.scope_context(), req)
        .await
        .map(Json)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use moatless_adapter_model::error::SharedAdapterError;
    use moatless_ports::task::{MockTaskReader, MockTranscriptAppend};
    use moatless_types::access_control::Clearance;

    use super::*;

    /// Refuses every write and records what it was asked.
    #[derive(Default)]
    struct RefusingPolicy(Mutex<Vec<(Option<String>, String)>>);

    #[async_trait::async_trait]
    impl PullRequestWritePolicy for RefusingPolicy {
        async fn check_write(
            &self,
            _ctx: &ScopeContext,
            _sandbox_id: Option<&str>,
            task_id: Option<&str>,
            repo: &SourceControlRepo,
            _write: PullRequestApiWrite,
        ) -> Result<(), AdapterError> {
            let asked = (task_id.map(str::to_string), repo.name().to_string());
            self.0.lock().unwrap().push(asked);
            Err(SharedAdapterError::AccessDenied("outside".into()).into())
        }
    }

    /// With no adapter configured, a pull request the policy let through would
    /// answer `BadRequest` instead.
    #[tokio::test]
    async fn a_refused_pull_request_is_not_created() {
        let policy = Arc::new(RefusingPolicy::default());
        let request = serde_json::from_value(serde_json::json!({
            "title": "Fix it", "head": "fix", "taskId": "t-1",
        }))
        .unwrap();

        let answer = create_pr(
            State(None),
            State(None),
            State(None),
            State(Arc::new(MockTaskReader::new())),
            State(Arc::new(OwnEvents::new(
                Arc::new(MockTranscriptAppend::new()),
                None,
            ))),
            State(policy.clone()),
            AuthUser {
                user_id: uuid::Uuid::nil(),
                login: "ada".into(),
                role: None,
                provider: None,
                task_id: None,
                sandbox_id: None,
                is_agent_context: false,
                clearance: Clearance::Unnarrowed,
            },
            Path(("acme".into(), "elsewhere".into())),
            Json(request),
        )
        .await;

        assert!(matches!(
            answer,
            Err(AdapterError::Shared(SharedAdapterError::AccessDenied(_)))
        ));
        assert_eq!(
            *policy.0.lock().unwrap(),
            [(Some("t-1".to_string()), "elsewhere".to_string())]
        );
    }
}
