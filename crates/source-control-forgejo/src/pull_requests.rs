use async_trait::async_trait;
use moatless_ports::source_control::{
    NewPullRequest, PostedComment, PullRequest, PullRequestEdit, PullRequests, SourceControlError,
};
use moatless_source_control::pulls::{WireComment, WirePullRequest, edit_body};
use moatless_source_control::rest::Method;
use moatless_types::source_control::{SourceControlProviderKind, SourceControlRepo};
use serde_json::json;

use crate::client::{ForgejoClient, repo_api};

const JSON: &str = "application/json";

/// The most pages a head lookup reads among the open pull requests.
const MAX_PAGES: usize = 20;

/// Asked for per page; the host clamps it to its `MAX_RESPONSE_ITEMS`.
const PAGE_SIZE: usize = 50;

/// Forgejo's REST pull requests, on one host.
pub struct ForgejoPullRequests {
    client: ForgejoClient,
}

impl ForgejoPullRequests {
    pub fn new(client: ForgejoClient) -> Self {
        Self { client }
    }
}

fn unseen(repo: &SourceControlRepo) -> SourceControlError {
    SourceControlError::RepositoryForbidden {
        host: repo.host().to_string(),
        owner: repo.owner().to_string(),
        repo: repo.name().to_string(),
    }
}

/// A write's 404, which Forgejo also answers for an unpushed head branch or a
/// pull request number that does not exist, rather than only for a hidden repo.
fn not_found(repo: &SourceControlRepo, what: &str) -> SourceControlError {
    SourceControlError::Status {
        label: "Forgejo",
        status: 404,
        body: format!("{what} not found, or {repo} is not visible to this credential"),
    }
}

#[async_trait]
impl PullRequests for ForgejoPullRequests {
    async fn create(
        &self,
        repo: &SourceControlRepo,
        pull_request: &NewPullRequest,
        token: &str,
    ) -> Result<PullRequest, SourceControlError> {
        if pull_request.draft {
            return Err(SourceControlError::Unsupported {
                provider: SourceControlProviderKind::Forgejo,
                operation: "draft pull requests",
            });
        }
        let created: Option<WirePullRequest> = self
            .client
            .rest()
            .write_json(
                Method::POST,
                &format!("{}/pulls", repo_api(repo)),
                JSON,
                token,
                &json!({
                    "title": pull_request.title,
                    "body": pull_request.body,
                    "head": pull_request.head,
                    "base": pull_request.base,
                }),
            )
            .await?;
        created.map(Into::into).ok_or_else(|| {
            not_found(
                repo,
                &format!("head branch `{}` or base branch", pull_request.head),
            )
        })
    }

    async fn get(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        token: Option<&str>,
    ) -> Result<Option<PullRequest>, SourceControlError> {
        let pr: Option<WirePullRequest> = self
            .client
            .rest()
            .get_json(&format!("{}/pulls/{number}", repo_api(repo)), JSON, token)
            .await?;
        Ok(pr.map(Into::into))
    }

    /// Forgejo filters pulls by base, not head, so the open ones are read
    /// and filtered here.
    async fn list_by_head(
        &self,
        repo: &SourceControlRepo,
        head: &str,
        token: &str,
    ) -> Result<Vec<PullRequest>, SourceControlError> {
        let url = format!(
            "{}/pulls?state=open&sort=newest&limit={PAGE_SIZE}",
            repo_api(repo)
        );
        let pulls: Vec<WirePullRequest> = self
            .client
            .rest()
            .get_pages(&url, JSON, Some(token), MAX_PAGES)
            .await?
            .ok_or_else(|| unseen(repo))?;
        let full_name = repo.to_string();
        let mut pulls: Vec<PullRequest> = pulls
            .into_iter()
            .filter(|pr| pr.heads(&full_name, head))
            .map(Into::into)
            .collect();
        pulls.sort_by_key(|pr| std::cmp::Reverse(pr.number));
        Ok(pulls)
    }

    async fn edit(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        edit: &PullRequestEdit,
        token: &str,
    ) -> Result<PullRequest, SourceControlError> {
        let edited: Option<WirePullRequest> = self
            .client
            .rest()
            .write_json(
                Method::PATCH,
                &format!("{}/pulls/{number}", repo_api(repo)),
                JSON,
                token,
                &edit_body(edit),
            )
            .await?;
        edited
            .map(Into::into)
            .ok_or_else(|| not_found(repo, &format!("pull request #{number}")))
    }

    async fn comment(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        body: &str,
        token: &str,
    ) -> Result<PostedComment, SourceControlError> {
        let posted: Option<WireComment> = self
            .client
            .rest()
            .write_json(
                Method::POST,
                &format!("{}/issues/{number}/comments", repo_api(repo)),
                JSON,
                token,
                &json!({ "body": body }),
            )
            .await?;
        posted
            .map(Into::into)
            .ok_or_else(|| not_found(repo, &format!("pull request #{number}")))
    }
}
