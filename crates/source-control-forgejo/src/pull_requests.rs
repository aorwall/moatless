use async_trait::async_trait;
use moatless_ports::source_control::{
    InlineComment, NewInlineComment, NewPullRequest, PostedComment, PostedInlineComment,
    PullRequest, PullRequestEdit, PullRequests, ReactionTarget, SourceControlError,
    WatchFingerprint,
};
use moatless_source_control::pulls::{WireComment, WirePullRequest, edit_body};
use moatless_source_control::rest::Method;
use moatless_types::source_control::{SourceControlProviderKind, SourceControlRepo};
use serde_json::json;

use crate::client::{ForgejoClient, repo_api};
use crate::events::{ForgejoEvents, WirePull, WireReview};

const JSON: &str = "application/json";

/// The most pages a head lookup reads among the open pull requests.
const MAX_PAGES: usize = 20;

/// Asked for per page; the host clamps it to its `MAX_RESPONSE_ITEMS`.
const PAGE_SIZE: usize = 50;

/// Forgejo's REST pull requests, on one host.
pub struct ForgejoPullRequests {
    client: ForgejoClient,
    events: ForgejoEvents,
}

impl ForgejoPullRequests {
    pub fn new(client: ForgejoClient) -> Self {
        Self {
            events: ForgejoEvents::new(client.clone(), false),
            client,
        }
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

    /// Forgejo has no reply inside a review thread, so the comment is a
    /// review of one comment on the same line.
    async fn review_comment(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        comment: &NewInlineComment,
        token: &str,
    ) -> Result<PostedInlineComment, SourceControlError> {
        let review: Option<WireReview> = self
            .client
            .rest()
            .write_json(
                Method::POST,
                &format!("{}/pulls/{number}/reviews", repo_api(repo)),
                JSON,
                token,
                &json!({
                    "event": "COMMENT",
                    "body": "",
                    "comments": [{
                        "path": comment.path,
                        "body": comment.body,
                        "new_position": comment.line,
                    }],
                }),
            )
            .await?;
        let review = review.ok_or_else(|| not_found(repo, &format!("pull request #{number}")))?;
        let posted = self
            .events
            .review_comments(repo, number, review.id, token)
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| SourceControlError::Status {
                label: "Forgejo",
                status: 422,
                body: format!(
                    "review {} holds no comment: `{}` line {} is outside the diff",
                    review.id, comment.path, comment.line
                ),
            })?;
        Ok(PostedInlineComment {
            id: posted.id,
            review_id: Some(review.id),
        })
    }

    /// Without `review_id`, every review's comments are searched.
    async fn inline_comment(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        review_id: Option<u64>,
        comment_id: u64,
        token: &str,
    ) -> Result<Option<InlineComment>, SourceControlError> {
        let reviews = if let Some(id) = review_id {
            vec![id]
        } else {
            let reviews: Vec<WireReview> = self
                .client
                .rest()
                .get_pages(
                    &format!("{}/pulls/{number}/reviews", repo_api(repo)),
                    JSON,
                    Some(token),
                    MAX_PAGES,
                )
                .await?
                .unwrap_or_default();
            reviews.into_iter().map(|review| review.id).collect()
        };
        for review in reviews {
            let comments = self
                .events
                .review_comments(repo, number, review, token)
                .await?;
            if let Some(found) = comments.into_iter().find(|c| c.id == comment_id) {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    async fn react(
        &self,
        repo: &SourceControlRepo,
        target: ReactionTarget,
        content: &str,
        token: &str,
    ) -> Result<(), SourceControlError> {
        let url = match target {
            ReactionTarget::PullRequest(number) => {
                format!("{}/issues/{number}/reactions", repo_api(repo))
            }
            ReactionTarget::Comment(id) | ReactionTarget::InlineComment(id) => {
                format!("{}/issues/comments/{id}/reactions", repo_api(repo))
            }
        };
        let reacted: Option<serde_json::Value> = self
            .client
            .rest()
            .write_json(
                Method::POST,
                &url,
                JSON,
                token,
                &json!({ "content": content }),
            )
            .await?;
        reacted
            .map(|_| ())
            .ok_or_else(|| not_found(repo, "the reaction's target"))
    }

    async fn watch_fingerprint(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        token: &str,
    ) -> Result<Option<WatchFingerprint>, SourceControlError> {
        let pull: Option<WirePull> = self
            .client
            .rest()
            .get_json(
                &format!("{}/pulls/{number}", repo_api(repo)),
                JSON,
                Some(token),
            )
            .await?;
        let Some(pull) = pull else {
            return Ok(None);
        };
        // Commit statuses count as remarks: no webhook reports one, so only
        // this read moves the poll to `since`, which reads the failed ones.
        let combined: Option<WireCombinedStatus> = if pull.head.sha.is_empty() {
            None
        } else {
            self.client
                .rest()
                .get_json(
                    &format!("{}/commits/{}/status", repo_api(repo), pull.head.sha),
                    JSON,
                    Some(token),
                )
                .await?
        };
        let combined = combined.unwrap_or_default();
        Ok(Some(WatchFingerprint {
            status: format!(
                "{} {} {:?} {}",
                pull.state, pull.merged, pull.mergeable, pull.head.sha
            ),
            remarks: format!(
                "{} {} {} {} {}",
                pull.comments,
                pull.review_comments,
                pull.updated_at.map_or_default(|at| at.to_rfc3339()),
                combined.state,
                combined.total_count
            ),
        }))
    }
}

/// `GET /commits/{ref}/status`: every status on a commit, combined.
#[derive(Default, serde::Deserialize)]
struct WireCombinedStatus {
    #[serde(default)]
    state: String,
    #[serde(default)]
    total_count: u64,
}
