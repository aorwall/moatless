//! GitHub's `events` facet: the webhook check and the reads that recover an
//! event a webhook missed. The GitHub App's own hook delivers, so none is
//! installed here.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use moatless_ports::source_control::{
    ConversationComment, HookTarget, InstalledHook, PullRequestEvent, PullRequestEventKind,
    PullRequestEvents, Review, ReviewState, SourceControlError, VerifiedDelivery, WebhookRejection,
    WebhookRequest,
};
use moatless_source_control::webhook::{json_body, required_header};
use moatless_types::source_control::{GITHUB_HOST, PullRequestRef, SourceControlProviderKind};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use moatless_ports::source_control::PullRequests;

use crate::pull_requests::{GithubPullRequests, WireReviewComment};
use crate::signature::verify_signature;

const JSON: &str = "application/vnd.github+json";

/// The most pages of comments or reviews one read follows.
const MAX_PAGES: usize = 10;

/// GitHub's webhooks, read through its REST API.
pub struct GithubEvents {
    pulls: GithubPullRequests,
}

impl GithubEvents {
    pub fn new(pulls: GithubPullRequests) -> Self {
        Self { pulls }
    }

    async fn pages<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        token: &str,
    ) -> Result<Vec<T>, SourceControlError> {
        Ok(self
            .pulls
            .rest()
            .get_pages(url, JSON, Some(token), MAX_PAGES)
            .await?
            .unwrap_or_default())
    }
}

/// GitHub's delivery id, or a digest of `body` when the header is absent.
pub fn delivery_event_id(delivery_id: &str, body: &[u8]) -> String {
    if !delivery_id.is_empty() {
        return delivery_id.to_string();
    }
    format!("sha256:{}", hex::encode(Sha256::digest(body)))
}

#[async_trait]
impl PullRequestEvents for GithubEvents {
    fn verify(
        &self,
        request: &WebhookRequest,
        secret: &str,
    ) -> Result<VerifiedDelivery, WebhookRejection> {
        let signature = required_header(request, "x-hub-signature-256")?;
        verify_signature(secret, &request.body, signature)?;
        let event_type = required_header(request, "x-github-event")?.to_string();
        let payload = json_body(request)?;
        if let Some(url) = payload
            .pointer("/repository/html_url")
            .and_then(serde_json::Value::as_str)
            && !url.starts_with(&format!("https://{GITHUB_HOST}/"))
        {
            return Err(WebhookRejection::HostMismatch {
                expected: GITHUB_HOST.to_string(),
                found: url.to_string(),
            });
        }
        Ok(VerifiedDelivery {
            delivery_id: delivery_event_id(
                request.header("x-github-delivery").unwrap_or_default(),
                &request.body,
            ),
            event_type,
            repository: payload
                .pointer("/repository/full_name")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
            payload,
        })
    }

    /// Unsupported: `moatless-adapter-github-pr` reads GitHub's webhooks into
    /// its own messages, which carry thread context no [`PullRequestEvent`]
    /// holds.
    async fn normalize(
        &self,
        _delivery: &VerifiedDelivery,
        _token: Option<&str>,
    ) -> Result<Vec<PullRequestEvent>, SourceControlError> {
        Err(SourceControlError::Unsupported {
            provider: SourceControlProviderKind::Github,
            operation: "webhook normalization",
        })
    }

    async fn since(
        &self,
        pull_request: &PullRequestRef,
        since: DateTime<Utc>,
        token: &str,
    ) -> Result<Vec<PullRequestEvent>, SourceControlError> {
        let repo = pull_request.source_control_repo();
        let number = pull_request.number;
        let Some(pull) = self.pulls.get(&repo, number, Some(token)).await? else {
            return Ok(Vec::new());
        };
        let event = |sender: Option<WireUser>, activity| PullRequestEvent {
            pull_request: pull_request.clone(),
            sender: sender.map_or_default(|user| user.login),
            author: pull.author.clone(),
            title: pull.title.clone(),
            html_url: pull.html_url.clone(),
            activity,
        };
        let stamp = urlencoding::encode(&since.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
            .into_owned();
        let repo_api = self.pulls.pulls(&repo);
        let issues_api = repo_api.trim_end_matches("/pulls").to_string();
        let mut events: Vec<(Option<DateTime<Utc>>, PullRequestEvent)> = Vec::new();

        let comments: Vec<WireComment> = self
            .pages(
                &format!("{issues_api}/issues/{number}/comments?since={stamp}&per_page=100"),
                token,
            )
            .await?;
        for comment in comments
            .into_iter()
            .filter(|c| c.created_at.is_some_and(|at| at > since))
        {
            let at = comment.created_at;
            let activity = PullRequestEventKind::Comment(ConversationComment {
                id: comment.id,
                body: comment.body,
                html_url: comment.html_url,
                created_at: comment.created_at,
            });
            events.push((at, event(comment.user, activity)));
        }

        let inline: Vec<WireReviewComment> = self
            .pages(
                &format!("{repo_api}/{number}/comments?since={stamp}&per_page=100"),
                token,
            )
            .await?;
        for mut comment in inline
            .into_iter()
            .filter(|c| c.created_at.is_some_and(|at| at > since))
        {
            let at = comment.created_at;
            let user = comment.user.take();
            events.push((
                at,
                event(user, PullRequestEventKind::InlineComment(comment.into())),
            ));
        }

        let reviews: Vec<WireReview> = self
            .pages(&format!("{repo_api}/{number}/reviews?per_page=100"), token)
            .await?;
        for review in reviews
            .into_iter()
            .filter(|r| r.submitted_at.is_some_and(|at| at > since))
        {
            let Some(state) = review.state() else {
                continue;
            };
            if state == ReviewState::Commented && review.body.is_empty() {
                continue;
            }
            let at = review.submitted_at;
            let activity = PullRequestEventKind::Review(Review {
                id: Some(review.id),
                state,
                body: review.body,
                html_url: review.html_url,
                submitted_at: review.submitted_at,
            });
            events.push((at, event(review.user, activity)));
        }
        events.sort_by_key(|(at, _)| *at);
        Ok(events.into_iter().map(|(_, event)| event).collect())
    }

    async fn hooks(
        &self,
        _target: &HookTarget,
        _token: &str,
    ) -> Result<Vec<InstalledHook>, SourceControlError> {
        Err(app_delivers())
    }

    async fn install_hook(
        &self,
        _target: &HookTarget,
        _url: &str,
        _secret: &str,
        _token: &str,
    ) -> Result<InstalledHook, SourceControlError> {
        Err(app_delivers())
    }

    async fn delete_hook(
        &self,
        _target: &HookTarget,
        _id: u64,
        _token: &str,
    ) -> Result<(), SourceControlError> {
        Err(app_delivers())
    }
}

fn app_delivers() -> SourceControlError {
    SourceControlError::Unsupported {
        provider: SourceControlProviderKind::Github,
        operation: "webhooks outside the GitHub App",
    }
}

#[derive(Deserialize)]
pub(crate) struct WireUser {
    pub login: String,
}

#[derive(Deserialize)]
struct WireComment {
    id: u64,
    #[serde(default)]
    body: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    user: Option<WireUser>,
    #[serde(default)]
    created_at: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
struct WireReview {
    id: u64,
    #[serde(default)]
    user: Option<WireUser>,
    #[serde(default)]
    state: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    submitted_at: Option<DateTime<Utc>>,
}

impl WireReview {
    /// `None` for a pending or dismissed review, which is no verdict.
    fn state(&self) -> Option<ReviewState> {
        match self.state.as_str() {
            "APPROVED" => Some(ReviewState::Approved),
            "CHANGES_REQUESTED" => Some(ReviewState::ChangesRequested),
            "COMMENTED" => Some(ReviewState::Commented),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_delivery_header_is_the_idempotency_key() {
        assert_eq!(delivery_event_id("d-1", b"{}"), "d-1");
    }

    #[test]
    fn a_missing_delivery_header_falls_back_to_the_body_digest() {
        let a = delivery_event_id("", br#"{"action":"opened"}"#);
        let b = delivery_event_id("", br#"{"action":"closed"}"#);
        let a_again = delivery_event_id("", br#"{"action":"opened"}"#);

        assert!(a.starts_with("sha256:"), "{a}");
        assert_ne!(a, b, "different deliveries must not share a record");
        assert_eq!(a, a_again, "an identical retry must collapse");
    }
}
