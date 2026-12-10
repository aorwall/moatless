//! Wire contracts for `/api/v1/repositories/{repository_id}/pull-requests`,
//! which reach a repository's pull requests on whichever provider hosts it.

use serde::{Deserialize, Serialize};

/// `POST …/pull-requests`: open a pull request.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct CreatePullRequestRequest {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    pub head: String,
    /// Defaults to the repository's default branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub draft: bool,
    /// Binds the pull request to this task and footers its body with a link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    /// Close `task_id` when this pull request merges or closes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub close_task_on_close: bool,
}

/// `PATCH …/pull-requests/{number}`: change what is set.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct EditPullRequestRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// Authorizes the write as this task's run-as user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
}

/// `POST …/pull-requests/{number}/comments`: a top-level comment.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct PullRequestCommentRequest {
    pub body: String,
    /// Authorizes the write as this task's run-as user and footers the body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
}

/// `GET …/pull-requests?head=`: the open pull requests from one branch.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams, utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ListPullRequestsQuery {
    pub head: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
}

/// `GET …/pull-requests/{number}`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams, utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ViewPullRequestQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
}

/// `GET …/pull-requests/{number}/checks`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams, utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct PullRequestChecksQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    /// Attach the end of each failed check's job log, where the provider
    /// serves it (Forgejo Actions).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub log_failed: bool,
}

/// A pull request as its provider reports it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct PullRequestResponse {
    /// `github`, `gitlab` or `forgejo`.
    pub provider: String,
    pub number: u64,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// `open`, `closed` or `merged`.
    pub state: String,
    pub draft: bool,
    pub html_url: String,
    pub head: String,
    pub base: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
}

/// The answer to a create.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct CreatePullRequestResponse {
    pub pull_request: PullRequestResponse,
    /// The head branch already had this pull request open, so none was made.
    #[serde(default)]
    pub opened_existing: bool,
    /// Set when `task_id` was given and the binding was written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding_id: Option<String>,
}

/// A posted comment.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct PullRequestCommentResponse {
    pub id: u64,
    pub html_url: String,
}

/// `GET …/pull-requests/{number}/checks`: the head commit's checks.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct PullRequestChecksResponse {
    pub checks: Vec<PullRequestCheckResponse>,
}

/// One check run or commit status.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct PullRequestCheckResponse {
    pub name: String,
    /// `pass`, `fail`, `pending`, `skipping` or `cancel`, as `gh pr checks`
    /// buckets a check.
    pub bucket: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// `None` where the host does not say whether the base branch requires it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
    /// The end of the job's log, when `logFailed` asked for it and it failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<String>,
    /// Why `log` is absent for a failed check `logFailed` asked about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_error: Option<String>,
}
