//! Forgejo's webhooks read as pull request events, and the reads that recover
//! what a review webhook leaves out: see `docs/guides/forgejo-webhooks.md`.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use moatless_ports::source_control::{
    CiRun, ConversationComment, HookTarget, InlineComment, InstalledHook, PullRequestEvent,
    PullRequestEventKind, PullRequestEvents, PullRequests, RepositoryEvent, Review, ReviewState,
    SourceControlError, VerifiedDelivery, WebhookRejection, WebhookRequest,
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

/// The hook events Moatless reads, as an org hook created by hand must list
/// them too (`docs/runbooks/forgejo-pull-request-events.md`).
pub const HOOK_EVENTS: &[&str] = &[
    "push",
    "repository",
    "pull_request",
    "pull_request_sync",
    "pull_request_comment",
    "pull_request_review_approved",
    "pull_request_review_rejected",
    "pull_request_review_comment",
    "action_run_failure",
    "action_run_success",
    "action_run_recover",
];

/// The hook events that report a finished Forgejo Actions run.
const ACTION_RUN_EVENTS: &[&str] = &[
    "action_run_failure",
    "action_run_success",
    "action_run_recover",
];

/// The `run.event`s that run on a pull request and name it in their payload.
const PULL_REQUEST_RUN_EVENTS: &[&str] = &["pull_request", "pull_request_target"];

/// One Forgejo host's webhooks.
pub struct ForgejoEvents {
    client: ForgejoClient,
    /// The `actions_api` capability: a host without it is not asked for the
    /// [`ACTION_RUN_EVENTS`], which an older Forgejo refuses.
    actions: bool,
}

impl ForgejoEvents {
    pub fn new(client: ForgejoClient, actions: bool) -> Self {
        Self { client, actions }
    }

    /// The [`HOOK_EVENTS`] this host is asked for.
    fn hook_events(&self) -> Vec<&'static str> {
        HOOK_EVENTS
            .iter()
            .copied()
            .filter(|event| self.actions || !ACTION_RUN_EVENTS.contains(event))
            .collect()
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

    fn repo(&self, full_name: &str) -> Option<SourceControlRepo> {
        let (owner, name) = full_name.split_once('/')?;
        Some(SourceControlRepo::new(
            SourceControlProviderKind::Forgejo,
            self.client.host().to_ascii_lowercase(),
            owner,
            name,
        ))
    }

    /// The finished Actions run an `action_run_*` webhook reports, as an event
    /// on each pull request it ran for: the one a `pull_request` run names, the
    /// open ones headed by a pushed branch, or the merged one a push to the
    /// default branch came from. The last two are read as `token`.
    async fn action_run(
        &self,
        delivery: &VerifiedDelivery,
        token: Option<&str>,
    ) -> Result<Vec<PullRequestEvent>, SourceControlError> {
        let WireActionPayload { run } =
            WireActionPayload::deserialize(&delivery.payload).map_err(|e| {
                SourceControlError::Decode {
                    label: "Forgejo action run webhook",
                    source: Box::new(e),
                }
            })?;
        let Some(repo) = self.repo(&run.repository.full_name) else {
            return Ok(Vec::new());
        };
        let sender = run
            .trigger_user
            .as_ref()
            .map_or_default(|user| user.login.clone());
        let ci = |post_merge: bool| CiRun {
            id: run.id,
            name: run.workflow_id.clone(),
            conclusion: run.status.clone(),
            head_sha: run.commit_sha.clone(),
            html_url: run.html_url.clone(),
            post_merge,
        };
        let event =
            |number: u64, title: &str, html_url: &str, author: Option<String>, ci: CiRun| {
                PullRequestEvent {
                    pull_request: PullRequestRef {
                        provider: SourceControlProviderKind::Forgejo,
                        host: repo.host().to_string(),
                        owner: repo.owner().to_string(),
                        repo: repo.name().to_string(),
                        number,
                    },
                    sender: sender.clone(),
                    author,
                    title: title.to_string(),
                    html_url: html_url.to_string(),
                    activity: PullRequestEventKind::CiRun(ci),
                }
            };
        if PULL_REQUEST_RUN_EVENTS.contains(&run.event.as_str()) {
            let Ok(WireRunPullRequest {
                pull_request: Some(pull),
            }) = serde_json::from_str(&run.event_payload)
            else {
                return Ok(Vec::new());
            };
            let author = pull.user.as_ref().map(|user| user.login.clone());
            return Ok(vec![event(
                pull.number,
                &pull.title,
                &pull.html_url,
                author,
                ci(false),
            )]);
        }
        let (Some(token), "push") = (token, run.event.as_str()) else {
            return Ok(Vec::new());
        };
        let Ok(push) = serde_json::from_str::<WireRunPush>(&run.event_payload) else {
            return Ok(Vec::new());
        };
        let Some(branch) = push.ref_name.strip_prefix("refs/heads/") else {
            return Ok(Vec::new());
        };
        if branch == run.repository.default_branch {
            let merged: Option<WirePull> = self
                .client
                .rest()
                .get_json(
                    &format!("{}/commits/{}/pull", repo_api(&repo), run.commit_sha),
                    JSON,
                    Some(token),
                )
                .await?;
            return Ok(merged
                .filter(|pull| pull.merged)
                .map(|pull| {
                    let author = pull.user.as_ref().map(|user| user.login.clone());
                    event(pull.number, &pull.title, &pull.html_url, author, ci(true))
                })
                .into_iter()
                .collect());
        }
        let open = crate::pull_requests::ForgejoPullRequests::new(self.client.clone())
            .list_by_head(&repo, branch, token)
            .await?;
        Ok(open
            .into_iter()
            .map(|pull| {
                event(
                    pull.number,
                    &pull.title,
                    &pull.html_url,
                    pull.author,
                    ci(false),
                )
            })
            .collect())
    }

    /// The failed commit statuses on `head_sha` updated after `since`. A
    /// Forgejo Actions status is kept only per [`never_notified`], named for
    /// its run's workflow as its webhook would be: any other Actions run
    /// arrives as its own webhook, and a status per job would tell a Task the
    /// same failure twice.
    async fn failed_statuses(
        &self,
        repo: &SourceControlRepo,
        head_sha: &str,
        since: DateTime<Utc>,
        token: &str,
    ) -> Result<Vec<(Option<DateTime<Utc>>, CiRun)>, SourceControlError> {
        if head_sha.is_empty() {
            return Ok(Vec::new());
        }
        let statuses: Vec<WireStatus> = self
            .client
            .rest()
            .get_pages(
                &format!("{}/commits/{head_sha}/statuses", repo_api(repo)),
                JSON,
                Some(token),
                MAX_PAGES,
            )
            .await?
            .unwrap_or_default();
        let mut failed = Vec::new();
        let mut runs_read = Vec::new();
        for status in statuses
            .into_iter()
            .filter(|status| matches!(status.status.as_str(), "failure" | "error"))
            .filter(|status| status.updated_at.is_some_and(|at| at > since))
        {
            let at = status.updated_at;
            let index = match run_index(&status.target_url) {
                Some(index) if self.actions => index,
                _ => {
                    failed.push((at, status.into_ci(head_sha)));
                    continue;
                }
            };
            if runs_read.contains(&index) {
                continue;
            }
            runs_read.push(index);
            // A failed read costs only this notice, rather than the comments
            // and reviews the same reconcile pass recovers.
            let run = match self.run_by_number(repo, index, token).await {
                Ok(run) => run,
                Err(error) => {
                    tracing::warn!(%error, index, "Failed to read the Actions run of a failed status");
                    None
                }
            };
            if let Some(run) = run
                && never_notified(&run)
            {
                failed.push((at, run.into_ci(head_sha)));
            }
        }
        Ok(failed)
    }

    /// The Actions run numbered `index` in `repo`, as `/actions/runs/{index}`
    /// links it; `run_id` in the API is another number.
    async fn run_by_number(
        &self,
        repo: &SourceControlRepo,
        index: u64,
        token: &str,
    ) -> Result<Option<WireListedRun>, SourceControlError> {
        let listed: Option<WireRunList> = self
            .client
            .rest()
            .get_json(
                &format!("{}/actions/runs?run_number={index}", repo_api(repo)),
                JSON,
                Some(token),
            )
            .await?;
        // A host that ignores `run_number` lists its newest runs instead.
        Ok(listed.and_then(|list| {
            list.workflow_runs
                .into_iter()
                .find(|run| run.index_in_repo == index)
        }))
    }
}

/// The run number an Actions commit status links to, from its
/// `…/actions/runs/{index}/jobs/{n}` target.
fn run_index(target_url: &str) -> Option<u64> {
    let (_, rest) = target_url.split_once("/actions/runs/")?;
    rest.split('/').next()?.parse().ok()
}

/// Whether Forgejo sent no `action_run_*` webhook for `run`: a run that
/// failed before any job started (an unexpandable reusable workflow, a
/// workflow that does not parse) is inserted already failed, which Forgejo
/// 15's `InsertRun` and `FailRunPreExecutionError` do without notifying.
fn never_notified(run: &WireListedRun) -> bool {
    run.status == "failure" && run.started.is_none_or(|at| at.timestamp() <= 0)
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
        // An `action_run_*` payload holds its repository under `run` alone.
        let repository = payload
            .get("repository")
            .or_else(|| payload.pointer("/run/repository"));
        let field = |name: &str| {
            repository
                .and_then(|repository| repository.get(name))
                .and_then(serde_json::Value::as_str)
        };
        let found = field("html_url").and_then(url_host).unwrap_or_default();
        if found != expected {
            return Err(WebhookRejection::HostMismatch { expected, found });
        }
        Ok(VerifiedDelivery {
            delivery_id,
            event_type,
            repository: field("full_name").map(str::to_string),
            payload,
        })
    }

    async fn normalize(
        &self,
        delivery: &VerifiedDelivery,
        token: Option<&str>,
    ) -> Result<Vec<PullRequestEvent>, SourceControlError> {
        if ACTION_RUN_EVENTS.contains(&delivery.event_type.as_str()) {
            return self.action_run(delivery, token).await;
        }
        if delivery.payload.get("pull_request").is_none() {
            return Ok(Vec::new());
        }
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

    fn repository_event(&self, delivery: &VerifiedDelivery) -> Option<RepositoryEvent> {
        let repo = self.repo(delivery.repository.as_deref()?)?;
        let field = |pointer: &str| {
            delivery
                .payload
                .pointer(pointer)
                .and_then(serde_json::Value::as_str)
        };
        match delivery.event_type.as_str() {
            "push" => {
                let default_branch = field("/repository/default_branch")?;
                let head_sha = field("/after")?;
                (field("/ref")? == format!("refs/heads/{default_branch}")
                    && !head_sha.is_empty()
                    && !head_sha.bytes().all(|b| b == b'0'))
                .then(|| RepositoryEvent::DefaultBranchPushed {
                    repo,
                    head_sha: head_sha.to_string(),
                })
            }
            "repository" => Some(RepositoryEvent::Changed {
                repo,
                action: field("/action")?.to_string(),
            }),
            _ => None,
        }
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
        for (at, ci) in self
            .failed_statuses(&repo, &pull.head.sha, since, token)
            .await?
        {
            events.push((at, header.event("", PullRequestEventKind::CiRun(ci))));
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
        let wanted = self.hook_events();
        Ok(hooks
            .into_iter()
            .map(|hook| hook.installed(&wanted))
            .collect())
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
                    "events": self.hook_events(),
                    "config": { "url": url, "content_type": "json", "secret": secret },
                }),
            )
            .await?;
        created
            .map(|hook| hook.installed(&self.hook_events()))
            .ok_or(SourceControlError::Status {
                label: "Forgejo",
                status: 404,
                body: "the hook's organization or repository is not visible to this credential"
                    .to_string(),
            })
    }

    async fn delete_hook(
        &self,
        target: &HookTarget,
        id: u64,
        token: &str,
    ) -> Result<(), SourceControlError> {
        self.client
            .rest()
            .write_empty::<()>(
                Method::DELETE,
                &format!("{}/{id}", Self::hooks_url(target, self.client.host())),
                JSON,
                token,
                None,
            )
            .await
            .map(drop)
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
    #[serde(default)]
    default_branch: String,
}

/// An `action_run_*` webhook: see `docs/guides/forgejo-webhooks.md`.
#[derive(Deserialize)]
struct WireActionPayload {
    run: WireActionRun,
}

#[derive(Deserialize)]
struct WireActionRun {
    id: u64,
    /// The workflow's file name, such as `ci.yml`.
    #[serde(default)]
    workflow_id: String,
    repository: WireRepository,
    #[serde(default)]
    trigger_user: Option<WireUser>,
    #[serde(default)]
    commit_sha: String,
    /// What triggered the run: `push`, `pull_request`, `schedule`, ...
    #[serde(default)]
    event: String,
    /// The triggering event's own webhook payload, as a JSON string.
    #[serde(default)]
    event_payload: String,
    /// `success`, `failure` or `cancelled` once finished.
    #[serde(default)]
    status: String,
    #[serde(default)]
    html_url: String,
}

#[derive(Deserialize)]
struct WireRunPullRequest {
    pull_request: Option<WirePull>,
}

#[derive(Deserialize)]
struct WireRunPush {
    #[serde(rename = "ref", default)]
    ref_name: String,
}

/// `GET …/actions/runs`.
#[derive(Deserialize)]
struct WireRunList {
    #[serde(default)]
    workflow_runs: Vec<WireListedRun>,
}

/// One run of [`WireRunList`].
#[derive(Deserialize)]
struct WireListedRun {
    id: u64,
    #[serde(default)]
    index_in_repo: u64,
    #[serde(default)]
    workflow_id: String,
    #[serde(default)]
    status: String,
    /// The Unix epoch for a run that never started.
    #[serde(default)]
    started: Option<DateTime<Utc>>,
    #[serde(default)]
    html_url: String,
}

impl WireListedRun {
    fn into_ci(self, head_sha: &str) -> CiRun {
        CiRun {
            id: self.id,
            name: self.workflow_id,
            conclusion: self.status,
            head_sha: head_sha.to_string(),
            html_url: self.html_url,
            post_merge: false,
        }
    }
}

#[derive(Deserialize)]
struct WireStatus {
    id: u64,
    #[serde(default)]
    context: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    target_url: String,
    #[serde(default)]
    updated_at: Option<DateTime<Utc>>,
}

impl WireStatus {
    fn into_ci(self, head_sha: &str) -> CiRun {
        CiRun {
            id: self.id,
            name: self.context,
            conclusion: self.status,
            head_sha: head_sha.to_string(),
            html_url: self.target_url,
            post_merge: false,
        }
    }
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
    #[serde(default)]
    events: Vec<String>,
}

#[derive(Deserialize, Default)]
struct WireHookConfig {
    #[serde(default)]
    url: String,
}

impl WireHook {
    /// This hook, `current` when it holds every one of `wanted`.
    fn installed(self, wanted: &[&str]) -> InstalledHook {
        let current = wanted
            .iter()
            .all(|event| self.events.iter().any(|held| held == event));
        InstalledHook {
            id: self.id,
            url: self.config.url,
            active: self.active,
            current,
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
            true,
        )
    }

    #[test]
    fn an_actions_status_links_its_run_number() {
        assert_eq!(
            run_index("https://git.example.com/o/r/actions/runs/622/jobs/0"),
            Some(622)
        );
        assert_eq!(run_index("/o/r/actions/runs/7"), Some(7));
        assert_eq!(run_index("https://ci.example.com/build/7"), None);
    }

    fn listed(status: &str, started: &str) -> WireListedRun {
        serde_json::from_value(json!({
            "id": 901,
            "workflow_id": "validate.yaml",
            "index_in_repo": 622,
            "status": status,
            "started": started,
            "html_url": "https://git.example.com/o/r/actions/runs/622",
        }))
        .unwrap()
    }

    /// Run 622 of config-juni-dev: its reusable workflow did not expand, so
    /// no job started and Forgejo sent no `action_run_failure`.
    #[test]
    fn only_a_run_that_failed_before_starting_was_never_notified() {
        assert!(never_notified(&listed("failure", "1970-01-01T00:00:00Z")));
        assert!(never_notified(&listed(
            "failure",
            "1970-01-01T01:00:00+01:00"
        )));
        assert!(!never_notified(&listed("failure", "2026-12-09T08:20:06Z")));
        assert!(!never_notified(&listed(
            "cancelled",
            "1970-01-01T00:00:00Z"
        )));
        let ci = listed("failure", "1970-01-01T00:00:00Z").into_ci("20395ac");
        assert_eq!(ci.name, "validate.yaml");
        assert_eq!(ci.head_sha, "20395ac");
        assert!(!ci.post_merge);
    }

    #[test]
    fn a_host_without_actions_is_not_asked_for_run_events() {
        let mut older = events("git.example.com");
        older.actions = false;
        assert!(older.hook_events().contains(&"push"));
        assert!(!older.hook_events().contains(&"action_run_failure"));
        assert_eq!(events("git.example.com").hook_events(), HOOK_EVENTS);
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

    #[tokio::test]
    async fn a_failed_pull_request_run_reads_as_ci_on_its_pull_request() {
        let events = events("localhost:3443");
        let delivery = events
            .verify(
                &signed(
                    fixture("action_run_failure_pull_request"),
                    "action_run_failure",
                ),
                "s3cret",
            )
            .unwrap();
        assert_eq!(delivery.repository.as_deref(), Some("moatless-e2e/skills"));
        let read = events.normalize(&delivery, None).await.unwrap();
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].pull_request.number, 1);
        assert_eq!(read[0].sender, "moatless-admin");
        assert_eq!(read[0].author.as_deref(), Some("moatless-admin"));
        let PullRequestEventKind::CiRun(ci) = &read[0].activity else {
            panic!("expected a CI run, got {:?}", read[0].activity);
        };
        assert_eq!(ci.name, "ci.yml");
        assert_eq!(ci.conclusion, "failure");
        assert_eq!(ci.head_sha, "186b54ca28770c5c56341c4e6d8566cd4cd142fc");
        assert!(!ci.post_merge);
        assert_eq!(events.repository_event(&delivery), None);
    }

    /// A push run names no pull request: without a token to look one up,
    /// nothing is read from it.
    #[tokio::test]
    async fn a_push_run_without_a_token_reads_as_nothing() {
        let events = events("localhost:3443");
        let delivery = events
            .verify(
                &signed(fixture("action_run_failure_push"), "action_run_failure"),
                "s3cret",
            )
            .unwrap();
        assert!(events.normalize(&delivery, None).await.unwrap().is_empty());
    }

    #[test]
    fn a_default_branch_push_and_a_new_repository_are_repository_events() {
        let events = events("localhost:3443");
        let push = events
            .verify(&signed(fixture("push_default_branch"), "push"), "s3cret")
            .unwrap();
        let repo = SourceControlRepo::new(
            SourceControlProviderKind::Forgejo,
            "localhost:3443",
            "moatless-e2e",
            "skills",
        );
        assert_eq!(
            events.repository_event(&push),
            Some(RepositoryEvent::DefaultBranchPushed {
                repo,
                head_sha: "fed4bd4ac2f1280697525c6db48d4e5cb3351f5d".into(),
            })
        );
        let created = events
            .verify(
                &signed(fixture("repository_created"), "repository"),
                "s3cret",
            )
            .unwrap();
        assert!(matches!(
            events.repository_event(&created),
            Some(RepositoryEvent::Changed { action, repo })
                if action == "created" && repo.name() == "created-for-hook"
        ));
    }
}
