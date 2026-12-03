//! Forgejo's webhooks read as pull request events, and the reads that recover
//! what a review webhook leaves out: see `docs/guides/forgejo-webhooks.md`.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use moatless_ports::source_control::{
    ConversationComment, HookTarget, InlineComment, InstalledHook, PullRequestEvent,
    PullRequestEventKind, PullRequestEvents, Review, ReviewState, SourceControlError,
    VerifiedDelivery, WebhookRejection, WebhookRequest,
};
use moatless_source_control::rest::Method;
use moatless_source_control::webhook::{json_body, required_header, verify_hmac_sha256};
use moatless_types::source_control::{
    PullRequestRef, SourceControlProviderKind, SourceControlRepo,
};
use serde::Deserialize;
use serde_json::json;

use crate::client::{ForgejoClient, base_url, repo_api};

const JSON: &str = "application/json";

/// The most pages of reviews or comments one read follows.
const MAX_PAGES: usize = 10;

/// The hook events a pull request handler reads. `pull_request_review` covers
/// the approved, rejected and comment reviews.
const HOOK_EVENTS: &[&str] = &[
    "pull_request",
    "pull_request_sync",
    "pull_request_comment",
    "pull_request_review",
];

/// One Forgejo host's webhooks.
pub struct ForgejoEvents {
    client: ForgejoClient,
}

impl ForgejoEvents {
    pub fn new(client: ForgejoClient) -> Self {
        Self { client }
    }

    fn pull_request_ref(&self, repo: &WireRepository, number: u64) -> Option<PullRequestRef> {
        let (owner, name) = repo.full_name.split_once('/')?;
        Some(PullRequestRef {
            provider: SourceControlProviderKind::Forgejo,
            host: self.client.host().to_ascii_lowercase(),
            owner: owner.to_string(),
            repo: name.to_string(),
            number,
        })
    }

    async fn reviews(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        token: &str,
    ) -> Result<Vec<WireReview>, SourceControlError> {
        Ok(self
            .client
            .rest()
            .get_pages(
                &format!("{}/pulls/{number}/reviews", repo_api(repo)),
                JSON,
                Some(token),
                MAX_PAGES,
            )
            .await?
            .unwrap_or_default())
    }

    /// The inline comments of review `review_id`, in the order posted.
    pub(crate) async fn review_comments(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        review_id: u64,
        token: &str,
    ) -> Result<Vec<InlineComment>, SourceControlError> {
        let comments: Vec<WireReviewComment> = self
            .client
            .rest()
            .get_json(
                &format!(
                    "{}/pulls/{number}/reviews/{review_id}/comments",
                    repo_api(repo)
                ),
                JSON,
                Some(token),
            )
            .await?
            .unwrap_or_default();
        Ok(comments.into_iter().map(Into::into).collect())
    }

    /// The events review `review` stands for: its verdict when it has one to
    /// tell, then each inline comment.
    async fn review_events(
        &self,
        header: &EventHeader,
        review: WireReview,
        token: &str,
    ) -> Result<Vec<PullRequestEvent>, SourceControlError> {
        let Some(state) = review.state() else {
            return Ok(Vec::new());
        };
        let repo = header.pull_request.source_control_repo();
        let mut events = Vec::new();
        if state != ReviewState::Commented || !review.body.is_empty() {
            events.push(header.event(
                &review.user.login,
                PullRequestEventKind::Review(Review {
                    id: Some(review.id),
                    state,
                    body: review.body.clone(),
                    html_url: review.html_url.clone(),
                    submitted_at: review.submitted_at,
                }),
            ));
        }
        if review.comments_count > 0 {
            for comment in self
                .review_comments(&repo, header.pull_request.number, review.id, token)
                .await?
            {
                events.push(header.event(
                    &review.user.login,
                    PullRequestEventKind::InlineComment(comment),
                ));
            }
        }
        Ok(events)
    }

    /// The review a `pull_request_review_*` webhook reported: the newest one
    /// by its sender with its verdict and summary, which the payload names
    /// rather than an id.
    async fn reviewed(
        &self,
        header: &EventHeader,
        payload: &WirePayload,
        token: Option<&str>,
    ) -> Result<Vec<PullRequestEvent>, SourceControlError> {
        let Some(reported) = &payload.review else {
            return Ok(Vec::new());
        };
        let state = match reported.kind.as_str() {
            "pull_request_review_approved" => ReviewState::Approved,
            "pull_request_review_rejected" => ReviewState::ChangesRequested,
            _ => ReviewState::Commented,
        };
        let found = match token {
            Some(token) => self
                .reviews(
                    &header.pull_request.source_control_repo(),
                    header.pull_request.number,
                    token,
                )
                .await?
                .into_iter()
                .rev()
                .find(|review| {
                    review.user.login == header.sender
                        && review.state() == Some(state)
                        && review.body == reported.content
                })
                .map(|review| (review, token)),
            None => None,
        };
        match found {
            Some((review, token)) => self.review_events(header, review, token).await,
            None => Ok(vec![header.event(
                &header.sender,
                PullRequestEventKind::Review(Review {
                    id: None,
                    state,
                    body: reported.content.clone(),
                    html_url: header.html_url.clone(),
                    submitted_at: None,
                }),
            )]),
        }
    }

    async fn pull(
        &self,
        pull_request: &PullRequestRef,
        token: &str,
    ) -> Result<Option<WirePull>, SourceControlError> {
        self.client
            .rest()
            .get_json(
                &format!(
                    "{}/pulls/{}",
                    repo_api(&pull_request.source_control_repo()),
                    pull_request.number
                ),
                JSON,
                Some(token),
            )
            .await
    }

    fn hooks_url(target: &HookTarget, host: &str) -> String {
        match target {
            HookTarget::Organization(org) => format!("{}/api/v1/orgs/{org}/hooks", base_url(host)),
            HookTarget::Repository(repo) => format!("{}/hooks", repo_api(repo)),
        }
    }
}

/// What every event of one webhook shares.
struct EventHeader {
    pull_request: PullRequestRef,
    sender: String,
    author: Option<String>,
    title: String,
    html_url: String,
}

impl EventHeader {
    fn event(&self, sender: &str, activity: PullRequestEventKind) -> PullRequestEvent {
        PullRequestEvent {
            pull_request: self.pull_request.clone(),
            sender: sender.to_string(),
            author: self.author.clone(),
            title: self.title.clone(),
            html_url: self.html_url.clone(),
            activity,
        }
    }
}

/// The host of `url`, lower case, with its port.
fn url_host(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

#[async_trait]
impl PullRequestEvents for ForgejoEvents {
    fn verify(
        &self,
        request: &WebhookRequest,
        secret: &str,
    ) -> Result<VerifiedDelivery, WebhookRejection> {
        let signature = required_header(request, "x-forgejo-signature")?;
        verify_hmac_sha256(secret, &request.body, signature)?;
        let delivery_id = required_header(request, "x-forgejo-delivery")?.to_string();
        let event_type = required_header(request, "x-forgejo-event-type")?.to_string();
        let payload = json_body(request)?;
        let expected = self.client.host().to_ascii_lowercase();
        let found = payload
            .pointer("/repository/html_url")
            .and_then(serde_json::Value::as_str)
            .and_then(url_host)
            .unwrap_or_default();
        if found != expected {
            return Err(WebhookRejection::HostMismatch { expected, found });
        }
        Ok(VerifiedDelivery {
            delivery_id,
            event_type,
            payload,
        })
    }

    async fn normalize(
        &self,
        delivery: &VerifiedDelivery,
        token: Option<&str>,
    ) -> Result<Vec<PullRequestEvent>, SourceControlError> {
        let payload = WirePayload::deserialize(&delivery.payload).map_err(|e| {
            SourceControlError::Decode {
                label: "Forgejo webhook",
                source: Box::new(e),
            }
        })?;
        let (Some(pull), Some(repository)) = (&payload.pull_request, &payload.repository) else {
            return Ok(Vec::new());
        };
        let Some(pull_request) = self.pull_request_ref(repository, pull.number) else {
            return Ok(Vec::new());
        };
        let header = EventHeader {
            pull_request,
            sender: payload.sender.login.clone(),
            author: pull.user.as_ref().map(|user| user.login.clone()),
            title: pull.title.clone(),
            html_url: pull.html_url.clone(),
        };
        let event = delivery.event_type.as_str();
        if event.starts_with("pull_request_review") {
            return self.reviewed(&header, &payload, token).await;
        }
        if event == "pull_request_comment" || event == "issue_comment" {
            let Some(comment) = payload.comment.filter(|_| payload.action == "created") else {
                return Ok(Vec::new());
            };
            return Ok(vec![header.event(
                &header.sender,
                PullRequestEventKind::Comment(comment.into()),
            )]);
        }
        let activity = match payload.action.as_str() {
            "opened" => PullRequestEventKind::Opened {
                body: pull.body.clone().unwrap_or_default(),
                head_ref: pull.head.ref_name.clone(),
                base_ref: pull.base.ref_name.clone(),
            },
            "reopened" => PullRequestEventKind::Reopened,
            "synchronized" => PullRequestEventKind::Synchronized {
                head_sha: pull.head.sha.clone(),
            },
            "closed" => PullRequestEventKind::Closed {
                merged: pull.merged,
            },
            _ => return Ok(Vec::new()),
        };
        Ok(vec![header.event(&header.sender, activity)])
    }

    async fn since(
        &self,
        pull_request: &PullRequestRef,
        since: DateTime<Utc>,
        token: &str,
    ) -> Result<Vec<PullRequestEvent>, SourceControlError> {
        let Some(pull) = self.pull(pull_request, token).await? else {
            return Ok(Vec::new());
        };
        let header = EventHeader {
            pull_request: pull_request.clone(),
            sender: String::new(),
            author: pull.user.as_ref().map(|user| user.login.clone()),
            title: pull.title.clone(),
            html_url: pull.html_url.clone(),
        };
        let repo = pull_request.source_control_repo();
        let comments: Vec<WireComment> = self
            .client
            .rest()
            .get_pages(
                &format!(
                    "{}/issues/{}/comments?since={}",
                    repo_api(&repo),
                    pull_request.number,
                    urlencoding::encode(&since.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
                ),
                JSON,
                Some(token),
                MAX_PAGES,
            )
            .await?
            .unwrap_or_default();
        let mut events: Vec<(Option<DateTime<Utc>>, PullRequestEvent)> = comments
            .into_iter()
            .filter(|comment| comment.created_at.is_some_and(|at| at > since))
            .map(|comment| {
                let sender = comment.user.as_ref().map_or_default(|u| u.login.clone());
                let at = comment.created_at;
                (
                    at,
                    header.event(&sender, PullRequestEventKind::Comment(comment.into())),
                )
            })
            .collect();
        for review in self.reviews(&repo, pull_request.number, token).await? {
            if review.submitted_at.is_none_or(|at| at <= since) {
                continue;
            }
            let at = review.submitted_at;
            for event in self.review_events(&header, review, token).await? {
                events.push((at, event));
            }
        }
        events.sort_by_key(|(at, _)| *at);
        Ok(events.into_iter().map(|(_, event)| event).collect())
    }

    async fn hooks(
        &self,
        target: &HookTarget,
        token: &str,
    ) -> Result<Vec<InstalledHook>, SourceControlError> {
        let hooks: Vec<WireHook> = self
            .client
            .rest()
            .get_pages(
                &Self::hooks_url(target, self.client.host()),
                JSON,
                Some(token),
                MAX_PAGES,
            )
            .await?
            .unwrap_or_default();
        Ok(hooks.into_iter().map(Into::into).collect())
    }

    async fn install_hook(
        &self,
        target: &HookTarget,
        url: &str,
        secret: &str,
        token: &str,
    ) -> Result<InstalledHook, SourceControlError> {
        let created: Option<WireHook> = self
            .client
            .rest()
            .write_json(
                Method::POST,
                &Self::hooks_url(target, self.client.host()),
                JSON,
                token,
                &json!({
                    "type": "forgejo",
                    "active": true,
                    "events": HOOK_EVENTS,
                    "config": { "url": url, "content_type": "json", "secret": secret },
                }),
            )
            .await?;
        created.map(Into::into).ok_or(SourceControlError::Status {
            label: "Forgejo",
            status: 404,
            body: "the hook's organization or repository is not visible to this credential"
                .to_string(),
        })
    }
}

#[derive(Deserialize)]
struct WirePayload {
    #[serde(default)]
    action: String,
    pull_request: Option<WirePull>,
    repository: Option<WireRepository>,
    sender: WireUser,
    comment: Option<WireComment>,
    review: Option<WireReportedReview>,
}

#[derive(Deserialize)]
pub(crate) struct WirePull {
    pub number: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub html_url: String,
    #[serde(default)]
    pub user: Option<WireUser>,
    pub head: WireRef,
    pub base: WireRef,
    #[serde(default)]
    pub merged: bool,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub mergeable: Option<bool>,
    #[serde(default)]
    pub comments: u64,
    #[serde(default)]
    pub review_comments: u64,
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
pub(crate) struct WireRef {
    #[serde(rename = "ref", default)]
    pub ref_name: String,
    #[serde(default)]
    pub sha: String,
}

#[derive(Deserialize)]
struct WireRepository {
    full_name: String,
}

#[derive(Deserialize)]
pub(crate) struct WireUser {
    pub login: String,
}

#[derive(Deserialize)]
struct WireReportedReview {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    content: String,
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

impl From<WireComment> for ConversationComment {
    fn from(comment: WireComment) -> Self {
        Self {
            id: comment.id,
            body: comment.body,
            html_url: comment.html_url,
            created_at: comment.created_at,
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct WireReview {
    pub id: u64,
    pub user: WireUser,
    #[serde(default)]
    state: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    comments_count: u64,
    #[serde(default)]
    pub submitted_at: Option<DateTime<Utc>>,
}

impl WireReview {
    /// `None` for a pending review or a review request, which are no verdict.
    fn state(&self) -> Option<ReviewState> {
        match self.state.as_str() {
            "APPROVED" => Some(ReviewState::Approved),
            "REQUEST_CHANGES" => Some(ReviewState::ChangesRequested),
            "COMMENT" => Some(ReviewState::Commented),
            _ => None,
        }
    }
}

#[derive(Deserialize)]
struct WireReviewComment {
    id: u64,
    #[serde(default)]
    pull_request_review_id: Option<u64>,
    #[serde(default)]
    path: String,
    /// The line in the new file; 0 for a comment on a removed line.
    #[serde(default)]
    position: u64,
    #[serde(default)]
    body: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    created_at: Option<DateTime<Utc>>,
}

impl From<WireReviewComment> for InlineComment {
    fn from(comment: WireReviewComment) -> Self {
        Self {
            id: comment.id,
            review_id: comment.pull_request_review_id,
            path: comment.path,
            line: (comment.position > 0).then_some(comment.position),
            start_line: None,
            body: comment.body,
            html_url: comment.html_url,
            in_reply_to: None,
            created_at: comment.created_at,
        }
    }
}

#[derive(Deserialize)]
struct WireHook {
    id: u64,
    #[serde(default)]
    active: bool,
    #[serde(default)]
    config: WireHookConfig,
}

#[derive(Deserialize, Default)]
struct WireHookConfig {
    #[serde(default)]
    url: String,
}

impl From<WireHook> for InstalledHook {
    fn from(hook: WireHook) -> Self {
        Self {
            id: hook.id,
            url: hook.config.url,
            active: hook.active,
        }
    }
}

#[cfg(test)]
mod tests {
    use moatless_types::http::HttpTimeouts;

    use super::*;

    #[test]
    fn a_url_names_its_host_with_the_port() {
        assert_eq!(
            url_host("https://Git.Example.com:3443/o/r").as_deref(),
            Some("git.example.com:3443")
        );
        assert_eq!(url_host("https://u@h/o").as_deref(), Some("h"));
        assert_eq!(url_host("no-scheme"), None);
    }

    fn events(host: &str) -> ForgejoEvents {
        ForgejoEvents::new(
            ForgejoClient::new(
                host,
                HttpTimeouts {
                    connect: std::time::Duration::from_secs(1),
                    total: std::time::Duration::from_secs(1),
                },
                None,
            )
            .unwrap(),
        )
    }

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!(
            "{}/tests/fixtures/webhooks/{name}.json",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    fn signed(body: Vec<u8>, event_type: &str) -> WebhookRequest {
        use hmac::{Hmac, KeyInit, Mac};
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(b"s3cret").unwrap();
        mac.update(&body);
        let signature = hex::encode(mac.finalize().into_bytes());
        WebhookRequest {
            headers: [
                ("x-forgejo-signature", signature.as_str()),
                ("x-forgejo-delivery", "d-1"),
                ("x-forgejo-event-type", event_type),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
            body,
        }
    }

    #[test]
    fn a_webhook_is_trusted_only_when_signed_for_this_host() {
        let request = signed(fixture("pull_request_comment"), "pull_request_comment");
        let delivery = events("localhost:3443").verify(&request, "s3cret").unwrap();
        assert_eq!(delivery.delivery_id, "d-1");
        assert_eq!(delivery.event_type, "pull_request_comment");

        assert_eq!(
            events("localhost:3443")
                .verify(&request, "other")
                .unwrap_err(),
            WebhookRejection::BadSignature
        );
        assert_eq!(
            events("git.example.com")
                .verify(&request, "s3cret")
                .unwrap_err(),
            WebhookRejection::HostMismatch {
                expected: "git.example.com".to_string(),
                found: "localhost:3443".to_string(),
            }
        );
        let mut unsigned = request.clone();
        unsigned.headers.remove("x-forgejo-signature");
        assert_eq!(
            events("localhost:3443")
                .verify(&unsigned, "s3cret")
                .unwrap_err(),
            WebhookRejection::MissingHeader("x-forgejo-signature")
        );
    }

    #[tokio::test]
    async fn a_conversation_comment_and_an_opening_read_from_the_payload_alone() {
        let events = events("localhost:3443");
        let comment = events
            .verify(
                &signed(fixture("pull_request_comment"), "pull_request_comment"),
                "s3cret",
            )
            .unwrap();
        let read = events.normalize(&comment, None).await.unwrap();
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].pull_request.repository(), "moatless-e2e/skills");
        assert_eq!(read[0].pull_request.host, "localhost:3443");
        assert_eq!(read[0].sender, "moatless-admin");
        let PullRequestEventKind::Comment(comment) = &read[0].activity else {
            panic!("expected a comment, got {:?}", read[0].activity);
        };
        assert_eq!(
            (comment.id, comment.body.as_str()),
            (4, "top level comment")
        );

        let opened = events
            .verify(
                &signed(fixture("pull_request_opened"), "pull_request"),
                "s3cret",
            )
            .unwrap();
        let read = events.normalize(&opened, None).await.unwrap();
        assert!(matches!(
            &read[0].activity,
            PullRequestEventKind::Opened { head_ref, base_ref, .. }
                if head_ref == "feature-1" && base_ref == "main"
        ));
    }

    #[test]
    fn a_review_comment_reads_its_new_line_from_position() {
        let comments: Vec<WireReviewComment> = serde_json::from_slice(
            &std::fs::read(format!(
                "{}/tests/fixtures/review_comments.json",
                env!("CARGO_MANIFEST_DIR")
            ))
            .unwrap(),
        )
        .unwrap();
        let comment = InlineComment::from(comments.into_iter().next().unwrap());
        assert_eq!(comment.path, "src/lib.txt");
        assert_eq!(comment.line, Some(3));
        assert_eq!(comment.review_id, Some(3));
    }
}
