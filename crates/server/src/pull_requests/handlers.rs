//! Thin HTTP handlers for a repository's pull requests.

use axum::extract::{Path, Query, State};
use axum::{Extension, Json};
use moatless_adapter_model::error::AdapterError;
use moatless_api_schemas::error::ErrorBody;
use moatless_api_schemas::pull_requests::{
    CreatePullRequestRequest, CreatePullRequestResponse, EditPullRequestRequest,
    ListPullRequestsQuery, PullRequestChecksResponse, PullRequestCommentRequest,
    PullRequestCommentResponse, PullRequestResponse, ViewPullRequestQuery,
};
use moatless_core::decision_log::SandboxCaller;
use moatless_core::http_auth::AuthUser;

use super::PullRequestService;

#[utoipa::path(
    post,
    path = "/api/v1/repositories/{repository_id}/pull-requests",
    tag = "repositories",
    params(("repository_id" = String, Path, description = "Repository identifier")),
    request_body = CreatePullRequestRequest,
    responses(
        (status = 200, description = "Opened, or the head's open pull request", body = CreatePullRequestResponse),
        (status = 400, description = "The provider cannot serve the request", body = ErrorBody),
        (status = 404, description = "Repository or task not found", body = ErrorBody),
        (status = 502, description = "The provider refused the request", body = ErrorBody),
    )
)]
pub async fn create_pull_request(
    State(service): State<PullRequestService>,
    auth: AuthUser,
    Path(repository_id): Path<String>,
    Json(req): Json<CreatePullRequestRequest>,
) -> Result<Json<CreatePullRequestResponse>, AdapterError> {
    service
        .create(
            &auth.scope_context(),
            &repository_id,
            req,
            auth.sandbox_id.as_deref(),
        )
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/api/v1/repositories/{repository_id}/pull-requests",
    tag = "repositories",
    params(
        ("repository_id" = String, Path, description = "Repository identifier"),
        ListPullRequestsQuery,
    ),
    responses(
        (status = 200, description = "The open pull requests from the head branch", body = Vec<PullRequestResponse>),
        (status = 404, description = "Repository or task not found", body = ErrorBody),
        (status = 502, description = "The provider refused the request", body = ErrorBody),
    )
)]
pub async fn list_pull_requests(
    State(service): State<PullRequestService>,
    caller: Option<Extension<SandboxCaller>>,
    auth: AuthUser,
    Path(repository_id): Path<String>,
    Query(query): Query<ListPullRequestsQuery>,
) -> Result<Json<Vec<PullRequestResponse>>, AdapterError> {
    let found = service
        .list_by_head(
            &auth.scope_context(),
            &repository_id,
            &query.head,
            query.task_id.as_deref(),
            caller.as_deref(),
        )
        .await?;
    Ok(Json(
        found.into_iter().map(|pr| as_read_by(&auth, pr)).collect(),
    ))
}

/// `pr` with its title and body wrapped as untrusted when `auth` reads
/// outside text as data; number, state, branches and URL stay bare.
fn as_read_by(auth: &AuthUser, mut pr: PullRequestResponse) -> PullRequestResponse {
    if !auth.clearance.reads_external_as_data() {
        return pr;
    }
    let from = pr.author.as_deref().unwrap_or("unknown");
    let title = moatless_types::untrusted::wrap("pull_request", from, &pr.title);
    let body = pr
        .body
        .as_deref()
        .map(|body| moatless_types::untrusted::wrap("pull_request", from, body));
    pr.title = title;
    pr.body = body;
    pr
}

#[utoipa::path(
    get,
    path = "/api/v1/repositories/{repository_id}/pull-requests/{number}",
    tag = "repositories",
    params(
        ("repository_id" = String, Path, description = "Repository identifier"),
        ("number" = u64, Path, description = "Pull request number"),
        ViewPullRequestQuery,
    ),
    responses(
        (status = 200, description = "The pull request", body = PullRequestResponse),
        (status = 404, description = "Repository, task or pull request not found", body = ErrorBody),
        (status = 502, description = "The provider refused the request", body = ErrorBody),
    )
)]
pub async fn view_pull_request(
    State(service): State<PullRequestService>,
    caller: Option<Extension<SandboxCaller>>,
    auth: AuthUser,
    Path((repository_id, number)): Path<(String, u64)>,
    Query(query): Query<ViewPullRequestQuery>,
) -> Result<Json<PullRequestResponse>, AdapterError> {
    let pr = service
        .view(
            &auth.scope_context(),
            &repository_id,
            number,
            query.task_id.as_deref(),
            caller.as_deref(),
        )
        .await?;
    Ok(Json(as_read_by(&auth, pr)))
}

#[utoipa::path(
    get,
    path = "/api/v1/repositories/{repository_id}/pull-requests/{number}/checks",
    tag = "repositories",
    params(
        ("repository_id" = String, Path, description = "Repository identifier"),
        ("number" = u64, Path, description = "Pull request number"),
        ViewPullRequestQuery,
    ),
    responses(
        (status = 200, description = "The head commit's checks", body = PullRequestChecksResponse),
        (status = 400, description = "The provider cannot serve the request", body = ErrorBody),
        (status = 404, description = "Repository, task or pull request not found", body = ErrorBody),
        (status = 502, description = "The provider refused the request", body = ErrorBody),
    )
)]
pub async fn pull_request_checks(
    State(service): State<PullRequestService>,
    auth: AuthUser,
    Path((repository_id, number)): Path<(String, u64)>,
    Query(query): Query<ViewPullRequestQuery>,
) -> Result<Json<PullRequestChecksResponse>, AdapterError> {
    service
        .checks(
            &auth.scope_context(),
            &repository_id,
            number,
            query.task_id.as_deref(),
        )
        .await
        .map(Json)
}

#[utoipa::path(
    patch,
    path = "/api/v1/repositories/{repository_id}/pull-requests/{number}",
    tag = "repositories",
    params(
        ("repository_id" = String, Path, description = "Repository identifier"),
        ("number" = u64, Path, description = "Pull request number"),
    ),
    request_body = EditPullRequestRequest,
    responses(
        (status = 200, description = "The edited pull request", body = PullRequestResponse),
        (status = 404, description = "Repository or task not found", body = ErrorBody),
        (status = 502, description = "The provider refused the request", body = ErrorBody),
    )
)]
pub async fn edit_pull_request(
    State(service): State<PullRequestService>,
    caller: Option<Extension<SandboxCaller>>,
    auth: AuthUser,
    Path((repository_id, number)): Path<(String, u64)>,
    Json(req): Json<EditPullRequestRequest>,
) -> Result<Json<PullRequestResponse>, AdapterError> {
    service
        .edit(
            &auth.scope_context(),
            &repository_id,
            number,
            req,
            caller.as_deref(),
            auth.sandbox_id.as_deref(),
        )
        .await
        .map(Json)
}

#[utoipa::path(
    post,
    path = "/api/v1/repositories/{repository_id}/pull-requests/{number}/comments",
    tag = "repositories",
    params(
        ("repository_id" = String, Path, description = "Repository identifier"),
        ("number" = u64, Path, description = "Pull request number"),
    ),
    request_body = PullRequestCommentRequest,
    responses(
        (status = 200, description = "Comment posted", body = PullRequestCommentResponse),
        (status = 404, description = "Repository or task not found", body = ErrorBody),
        (status = 502, description = "The provider refused the request", body = ErrorBody),
    )
)]
pub async fn comment_on_pull_request(
    State(service): State<PullRequestService>,
    caller: Option<Extension<SandboxCaller>>,
    auth: AuthUser,
    Path((repository_id, number)): Path<(String, u64)>,
    Json(req): Json<PullRequestCommentRequest>,
) -> Result<Json<PullRequestCommentResponse>, AdapterError> {
    service
        .comment(
            &auth.scope_context(),
            &repository_id,
            number,
            req,
            caller.as_deref(),
            auth.sandbox_id.as_deref(),
        )
        .await
        .map(Json)
}
