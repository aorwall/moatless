//! GitHub API client helpers for token validation and repository access.

use chrono::Utc;
use moatless_types::http::HttpTimeouts;
use reqwest::StatusCode;

use crate::git_provider::GitProviderError;
use moatless_types::github_throttle::{GithubThrottle, github_throttle};

/// Sandbox preflight and token validation await these checks inline, so a
/// stalled GitHub has to resolve to an error.
#[expect(
    clippy::disallowed_methods,
    reason = "sets the connect and total timeouts `Config::http` holds"
)]
fn http_client(timeouts: HttpTimeouts) -> Result<reqwest::Client, GitProviderError> {
    reqwest::Client::builder()
        .connect_timeout(timeouts.connect)
        .timeout(timeouts.total)
        .build()
        .map_err(|source| GitProviderError::Unreachable {
            operation: "GitHub API",
            source,
        })
}

/// Validate a GitHub token by calling the user endpoint under `api_base`.
/// Returns the login (username) on success.
pub async fn validate_github_token(
    timeouts: HttpTimeouts,
    api_base: &str,
    token: &str,
) -> Result<String, GitProviderError> {
    let client = http_client(timeouts)?;
    let resp = client
        .get(format!("{api_base}/user"))
        .header("Authorization", format!("Bearer {token}"))
        .header("User-Agent", crate::USER_AGENT)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|source| GitProviderError::Unreachable {
            operation: "GitHub API",
            source,
        })?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(GitProviderError::Rejected {
            operation: "GitHub API",
            status,
            body,
        });
    }

    let data: serde_json::Value =
        resp.json()
            .await
            .map_err(|source| GitProviderError::UndecodableResponse {
                operation: "GitHub",
                source,
            })?;

    data.get("login")
        .and_then(|v| v.as_str())
        .map(std::string::ToString::to_string)
        .ok_or_else(|| {
            GitProviderError::MalformedResponse("GitHub response missing login field".to_string())
        })
}

/// Check whether a GitHub token has access to a specific repository. Returns
/// `Ok(())` if accessible, `Err` with a classified failure otherwise.
pub async fn check_github_repo_access(
    timeouts: HttpTimeouts,
    api_base: &str,
    token: &str,
    owner: &str,
    repo: &str,
) -> Result<(), GitProviderError> {
    let client = http_client(timeouts)?;
    let resp = client
        .get(format!("{api_base}/repos/{owner}/{repo}"))
        .header("Authorization", format!("Bearer {token}"))
        .header("User-Agent", crate::USER_AGENT)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|source| GitProviderError::Unreachable {
            operation: "GitHub API",
            source,
        })?;

    let status = resp.status();
    if status.is_success() {
        return Ok(());
    }
    let headers = resp.headers().clone();
    let body = resp.text().await.unwrap_or_default();
    if let Some(GithubThrottle { retry_at }) = github_throttle(
        status.as_u16(),
        |name| headers.get(name).and_then(|value| value.to_str().ok()),
        &body,
        Utc::now(),
    ) {
        Err(GitProviderError::RateLimited {
            operation: "GitHub API",
            retry_at,
        })
    } else if status == StatusCode::NOT_FOUND || status == StatusCode::FORBIDDEN {
        Err(GitProviderError::RepositoryForbidden {
            // The only host GitHub's `RemoteShape::FixedHost` accepts, whatever API base this
            // deployment calls.
            host: "github.com".to_string(),
            owner: owner.to_string(),
            repo: repo.to_string(),
        })
    } else {
        Err(GitProviderError::Rejected {
            operation: "GitHub API",
            status,
            body,
        })
    }
}
