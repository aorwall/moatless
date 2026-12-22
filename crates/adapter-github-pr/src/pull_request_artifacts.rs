//! The pages GitHub keeps with a pull request, listed on its Artifacts tab.

use serde::Deserialize;

use super::api::{GithubPrApi, read_capped};
use crate::rejection::rejection;
use moatless_adapter_model::error::{AdapterError, SharedAdapterError};
use moatless_types::pull_request_conversation::{PullRequestArtifact, PullRequestArtifactPage};

const OPERATION: &str = "GitHub list_pr_artifacts";

/// Rows come with their whole body, so a page holds few of them.
const PER_PAGE: u32 = 5;

/// Longest Markdown shown, in characters.
const MAX_MARKDOWN_CHARS: usize = 65_536;

const MAX_HTML_BYTES: usize = 2 * 1024 * 1024;

/// Largest answer read. One artifact too large to show must not hide the
/// others on its page, so this is far above what `PER_PAGE` shown ones need.
const MAX_PAGE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Deserialize)]
struct RawArtifact {
    number: u64,
    name: String,
    #[serde(rename = "type")]
    kind: String,
    body: Option<String>,
    commit_oid: Option<String>,
    updated_at: String,
    updated_by_actor: Option<RawLogin>,
}

#[derive(Deserialize)]
struct RawLogin {
    login: String,
}

impl RawArtifact {
    fn into_artifact(self) -> PullRequestArtifact {
        let (mut markdown, mut html) = (None, None);
        match self.kind.as_str() {
            "generic" => {
                markdown = self
                    .body
                    .filter(|body| body.chars().count() <= MAX_MARKDOWN_CHARS);
            }
            "embedded_html" => html = self.body.filter(|body| body.len() <= MAX_HTML_BYTES),
            _ => {}
        }
        PullRequestArtifact {
            number: self.number,
            name: self.name,
            author: self.updated_by_actor.map(|actor| actor.login),
            commit_sha: self.commit_oid,
            markdown,
            html,
            updated_at: self.updated_at,
        }
    }
}

/// Page `page` (from 1) of `owner/repo#number`'s artifacts, only those made
/// for `head_sha` when it is given.
pub(crate) async fn pull_request_artifacts(
    api: &GithubPrApi,
    owner: &str,
    repo: &str,
    number: u64,
    page: u32,
    head_sha: Option<&str>,
) -> Result<PullRequestArtifactPage, AdapterError> {
    let url = format!(
        "{}/repos/{owner}/{repo}/pulls/{number}/artifacts",
        api.base_url
    );
    let request = api
        .request(reqwest::Method::GET, &url)
        .query(&[("per_page", PER_PAGE), ("page", page)])
        .query(&head_sha.map(|sha| [("commit_oid", sha)]));
    let mut resp = api.send(request, OPERATION).await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let headers = resp.headers().clone();
        let text = resp.text().await.unwrap_or_default();
        return Err(rejection(OPERATION, status, &headers, &text));
    }
    let has_next_page = resp
        .headers()
        .get_all(reqwest::header::LINK)
        .iter()
        .filter_map(|link| link.to_str().ok())
        .any(|link| link.contains(r#"rel="next""#));
    let body = read_capped(&mut resp, MAX_PAGE_BYTES, OPERATION)
        .await?
        .ok_or_else(|| {
            SharedAdapterError::AdapterApi(
                "The pull request's artifacts are too large to show".to_string(),
            )
        })?;
    let rows: Vec<RawArtifact> = serde_json::from_slice(&body)
        .map_err(|e| SharedAdapterError::provider_response_invalid(OPERATION, e))?;
    Ok(PullRequestArtifactPage {
        items: rows.into_iter().map(RawArtifact::into_artifact).collect(),
        has_next_page,
    })
}

#[cfg(test)]
#[path = "pull_request_artifacts_tests.rs"]
mod tests;
