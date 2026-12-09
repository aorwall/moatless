//! Authorized provider operations and ordered mutation effects.

use std::fmt::Write as _;
use std::sync::Arc;

use moatless_api_schemas::github::{
    GithubBindPrRequest, GithubBindPrResponse, GithubCommentRequest, GithubCommentResponse,
    GithubCreatePrRequest, GithubCreatePrResponse, GithubExternalEventRequest,
    GithubExternalEventResponse, GithubExternalEventSubject, GithubReplyRequest,
};
use serde_json::{Value, json};
use tracing::{info, warn};

use moatless_adapter_model::binding::{BindReason, BindScope};
use moatless_adapter_model::error::{AdapterError, SharedAdapterError};
use moatless_adapter_model::footer::FOOTER_MARKER;
use moatless_loops::adapters::access::{ensure_task_access_only, ensure_task_access_with};
use moatless_loops::bindings::own_events::OwnEvents;
use moatless_ports::task::{ExternalEvent, TaskDescriptor, TaskReader};
use moatless_types::access_control::Actor;
use moatless_types::adapter::TaskBinding;
use moatless_types::attribution::Attribution;
use moatless_types::loops::SubscriptionMatch;

use super::adapter::GithubPrAdapter;
use super::api::MAX_COMMENT_LENGTH;
use super::auth::{
    RepoWriter, resolve_pull_request_openers, resolve_task_github_api, resolve_task_github_writer,
    task_write_actor,
};
use super::external_id;
use super::reply_keys;
use super::subject::PullRequestSubject;
use super::text::{credit_driver, credit_pull_request, truncate_on_char_boundary};

/// Provider label recorded on an external event, and the `external_adapter` an
/// inbound event is matched under.
const ADAPTER_LABEL: &str = moatless_types::adapter::AdapterKind::PullRequest.as_str();

fn require_provider(
    provider: Option<Arc<GithubPrAdapter>>,
) -> Result<Arc<GithubPrAdapter>, AdapterError> {
    provider.ok_or_else(|| SharedAdapterError::AdapterNotConfigured("github_pr".into()).into())
}

#[expect(
    clippy::too_many_arguments,
    reason = "the authorized mutation receives separate provider, binding, own-event, task, and caller dependencies"
)]
pub(crate) async fn create_pr(
    connector: Option<Arc<moatless_loops::loops::firing::listen::Connector>>,
    github_pr_provider: Option<Arc<GithubPrAdapter>>,
    tasks: Arc<dyn TaskReader>,
    own_events: Arc<OwnEvents>,
    ctx: moatless_types::access_control::ScopeContext,
    login: &str,
    (owner, repo): (String, String),
    req: GithubCreatePrRequest,
) -> Result<GithubCreatePrResponse, AdapterError> {
    let adapter = require_provider(github_pr_provider)?;
    let actor = task_actor(tasks.as_ref(), &ctx, req.task_id.as_deref()).await?;
    let (opener, fallback) = resolve_pull_request_openers(&adapter, &actor, &owner, &repo).await?;

    let base = match req.base.as_deref() {
        Some(b) => b.to_string(),
        None => {
            default_branch(
                &opener.api,
                fallback.as_ref().map(|f| &f.api),
                &owner,
                &repo,
            )
            .await?
        }
    };

    let credits = adapter.auth().pull_request_credits(&actor.1).await;
    let footer = task_footer_url(adapter.frontend_url(), req.task_id.as_deref());
    let open = async |writer: &RepoWriter| {
        let body = build_pr_body(
            &credit_pull_request(
                &with_requester(
                    req.body.as_deref().unwrap_or(""),
                    actor
                        .0
                        .person()
                        .filter(|_| writer.credit().is_none())
                        .map(|_| login),
                ),
                &credits,
                writer.credit(),
            ),
            footer.as_deref(),
        );
        open_pr(&writer.api, (&owner, &repo), &req, &body, &base).await
    };
    let (created, opener) = match (open(&opener).await, fallback) {
        (Err(error), Some(fallback)) if refuses_the_driver(&error) => {
            warn!(owner, repo, %error, "GitHub refused to open a pull request as the driver; opening it as the App");
            (open(&fallback).await?, fallback)
        }
        (created, _) => (created?, opener),
    };
    if let (Some(driver), false) = (opener.credit(), created.opened_existing) {
        hand_to_driver(&opener.api, &owner, &repo, created.number, driver).await;
    }

    let (binding_id, notified_events) = if let Some(task_id) = req.task_id.as_deref() {
        let bound = connect_pr_binding(
            connector.as_deref(),
            &owner,
            &repo,
            created.number,
            task_id,
            &ctx.user_id,
            &BindScope {
                close_on_subject_close: req.close_task_on_close,
                ..BindScope::because(BindReason::Creator)
            },
        )
        .await;
        note_external_event(
            own_events.as_ref(),
            task_id,
            &external_id::pr_opened(&PullRequestSubject::github(&owner, &repo, created.number)),
            &owner,
            &repo,
        )
        .await;
        match bound {
            Some((rule, binding)) => (
                Some(binding.id.clone()),
                super::routing::notified_events(rule.as_ref(), &binding),
            ),
            None => (None, Vec::new()),
        }
    } else {
        (None, Vec::new())
    };

    Ok(GithubCreatePrResponse {
        number: created.number,
        html_url: created.html_url,
        title: created.title,
        state: created.state,
        binding_id,
        opened_existing: created.opened_existing,
        notified_events,
    })
}

/// Open `req`'s pull request with `api`, or find the one its head branch
/// already has open: GitHub answers that with 422, which is no failure.
/// `owner/repo`'s default branch, read as `opener`, else as `fallback`: a
/// driver token that bulk `moat gh api` reads rate-limited must not stop the
/// App from opening the pull request.
async fn default_branch(
    opener: &super::api::GithubPrApi,
    fallback: Option<&super::api::GithubPrApi>,
    owner: &str,
    repo: &str,
) -> Result<String, AdapterError> {
    match (opener.get_repo_default_branch(owner, repo).await, fallback) {
        (Err(error), Some(fallback)) => {
            warn!(owner, repo, %error, "Failed to read the default branch as the driver; reading it as the App");
            fallback.get_repo_default_branch(owner, repo).await
        }
        (read, _) => read,
    }
}

/// Whether a failed open as the driver goes to the App: only when GitHub
/// refuses the driver access, so a passing fault is returned rather than
/// making the App the pull request's author.
fn refuses_the_driver(error: &AdapterError) -> bool {
    matches!(
        error,
        AdapterError::Shared(SharedAdapterError::AccessDenied(_))
    )
}

async fn open_pr(
    api: &super::api::GithubPrApi,
    (owner, repo): (&str, &str),
    req: &GithubCreatePrRequest,
    body: &str,
    base: &str,
) -> Result<CreatedPr, AdapterError> {
    let create_error = match api
        .create_pr(
            owner,
            repo,
            &req.title,
            body,
            &req.head,
            base,
            req.draft.unwrap_or(false),
        )
        .await
    {
        Ok(pr) => return CreatedPr::from_created(&pr, &req.title),
        Err(create_error) => create_error,
    };
    match api.find_open_pr_for_head(owner, repo, &req.head).await {
        Ok(Some(existing)) => Ok(CreatedPr::from_existing(&existing, owner, repo)),
        _ => Err(create_error),
    }
}

/// The pull request the create endpoint answers with, whether GitHub created it
/// or the head branch already had one open.
struct CreatedPr {
    number: u64,
    html_url: String,
    title: String,
    state: String,
    opened_existing: bool,
}

impl CreatedPr {
    /// From the raw payload GitHub returns on a successful create.
    fn from_created(pr: &Value, requested_title: &str) -> Result<Self, AdapterError> {
        Ok(Self {
            number: pr.get("number").and_then(Value::as_u64).ok_or_else(|| {
                SharedAdapterError::AdapterApi("GitHub create_pr: missing number".into())
            })?,
            html_url: pr
                .get("html_url")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            title: pr
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or(requested_title)
                .to_string(),
            state: pr
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("open")
                .to_string(),
            opened_existing: false,
        })
    }

    /// From the open pull request the head branch already had.
    fn from_existing(pr: &super::api::PrInfo, owner: &str, repo: &str) -> Self {
        Self {
            number: pr.number,
            html_url: pr
                .html_url
                .clone()
                .unwrap_or_else(|| format!("https://github.com/{owner}/{repo}/pull/{}", pr.number)),
            title: pr.title.clone(),
            state: pr.state.clone(),
            opened_existing: true,
        }
    }
}

pub(crate) async fn post_comment(
    connector: Option<Arc<moatless_loops::loops::firing::listen::Connector>>,
    github_pr_provider: Option<Arc<GithubPrAdapter>>,
    tasks: Arc<dyn TaskReader>,
    own_events: Arc<OwnEvents>,
    ctx: moatless_types::access_control::ScopeContext,
    (owner, repo, number): (String, String, u64),
    req: GithubCommentRequest,
) -> Result<GithubCommentResponse, AdapterError> {
    let adapter = require_provider(github_pr_provider)?;
    let actor = task_actor(tasks.as_ref(), &ctx, req.task_id.as_deref()).await?;
    let writer = resolve_task_github_writer(&adapter, &actor, &owner, &repo).await?;
    let api = &writer.api;

    let body = body_with_task_footer(
        tasks.as_ref(),
        adapter.frontend_url(),
        req.task_id.as_deref(),
        &credit_driver(&req.body, writer.credit()),
    )
    .await;
    let comment_id = api.post_comment(&owner, &repo, number, &body).await?;

    let binding_id = if let Some(task_id) = req.task_id.as_deref() {
        // Note the echo dedup BEFORE the (slower) binding upsert so the
        // inbound webhook can't race past it.
        note_external_event(
            own_events.as_ref(),
            task_id,
            &external_id::issue_comment(
                moatless_types::source_control::SourceControlProviderKind::Github,
                comment_id,
            ),
            &owner,
            &repo,
        )
        .await;
        bind_task_to_pr(
            connector.as_deref(),
            &owner,
            &repo,
            number,
            task_id,
            &ctx.user_id,
            &BindScope {
                reason: Some(BindReason::Commenter),
                reply_keys: reply_keys::opened_by_conversation_comment(
                    moatless_types::source_control::SourceControlProviderKind::Github,
                    comment_id,
                    &req.body,
                ),
                close_on_subject_close: false,
            },
        )
        .await
    } else {
        None
    };

    // GitHub redirects `/issues/<n>#issuecomment-<id>` to `/pull/<n>` for PRs,
    // so this URL form works for both PRs and issues without an extra fetch.
    let html_url =
        format!("https://github.com/{owner}/{repo}/issues/{number}#issuecomment-{comment_id}");

    Ok(GithubCommentResponse {
        id: comment_id,
        html_url,
        binding_id,
    })
}

pub(crate) async fn reply_to_review_comment(
    connector: Option<Arc<moatless_loops::loops::firing::listen::Connector>>,
    github_pr_provider: Option<Arc<GithubPrAdapter>>,
    tasks: Arc<dyn TaskReader>,
    own_events: Arc<OwnEvents>,
    ctx: moatless_types::access_control::ScopeContext,
    (owner, repo, number, comment_id): (String, String, u64, u64),
    req: GithubReplyRequest,
) -> Result<GithubCommentResponse, AdapterError> {
    let adapter = require_provider(github_pr_provider)?;
    let actor = task_actor(tasks.as_ref(), &ctx, req.task_id.as_deref()).await?;
    let writer = resolve_task_github_writer(&adapter, &actor, &owner, &repo).await?;
    let api = &writer.api;

    let body = body_with_task_footer(
        tasks.as_ref(),
        adapter.frontend_url(),
        req.task_id.as_deref(),
        &credit_driver(&req.body, writer.credit()),
    )
    .await;
    let new_id = api
        .reply_to_review_comment(&owner, &repo, number, comment_id, &body)
        .await?;

    let binding_id = if let Some(task_id) = req.task_id.as_deref() {
        // Note the echo dedup BEFORE the (slower) binding upsert so the
        // inbound webhook can't race past it.
        note_external_event(
            own_events.as_ref(),
            task_id,
            &external_id::review_comment(
                moatless_types::source_control::SourceControlProviderKind::Github,
                new_id,
            ),
            &owner,
            &repo,
        )
        .await;
        bind_task_to_pr(
            connector.as_deref(),
            &owner,
            &repo,
            number,
            task_id,
            &ctx.user_id,
            &BindScope {
                reason: Some(BindReason::Commenter),
                reply_keys: reply_keys::opened_by_review_comment(
                    moatless_types::source_control::SourceControlProviderKind::Github,
                    new_id,
                    Some(comment_id),
                ),
                close_on_subject_close: false,
            },
        )
        .await
    } else {
        None
    };

    let html_url = format!("https://github.com/{owner}/{repo}/pull/{number}#discussion_r{new_id}");

    Ok(GithubCommentResponse {
        id: new_id,
        html_url,
        binding_id,
    })
}

pub(crate) async fn bind_pr(
    connector: Option<Arc<moatless_loops::loops::firing::listen::Connector>>,
    github_pr_provider: Option<Arc<GithubPrAdapter>>,
    tasks: Arc<dyn TaskReader>,
    ctx: moatless_types::access_control::ScopeContext,
    (owner, repo, number): (String, String, u64),
    req: GithubBindPrRequest,
) -> Result<GithubBindPrResponse, AdapterError> {
    let adapter = require_provider(github_pr_provider)?;
    let (actor, _) = task_actor(tasks.as_ref(), &ctx, Some(&req.task_id)).await?;
    let api = resolve_task_github_api(&adapter, &actor, &owner, &repo).await?;
    let pr = api.get_pr(&owner, &repo, number).await?;
    let html_url = pr
        .html_url
        .unwrap_or_else(|| format!("https://github.com/{owner}/{repo}/pull/{number}"));

    let binding_id = bind_task_to_pr(
        connector.as_deref(),
        &owner,
        &repo,
        number,
        &req.task_id,
        &ctx.user_id,
        &BindScope::because(BindReason::Follower),
    )
    .await;

    Ok(GithubBindPrResponse {
        number,
        html_url,
        binding_id,
    })
}

/// Record a GitHub event the caller produced outside the typed routes above.
///
/// `moat gh api` reaches GitHub directly (its endpoint surface is too wide to
/// type), so the caller must self-report the resulting event here instead of it
/// being recorded inline.
pub(crate) async fn record_external_event(
    tasks: Arc<dyn TaskReader>,
    own_events: Arc<OwnEvents>,
    ctx: moatless_types::access_control::ScopeContext,
    req: GithubExternalEventRequest,
) -> Result<GithubExternalEventResponse, AdapterError> {
    ensure_task_access_only(tasks.as_ref(), &ctx, &req.task_id).await?;

    let external_id = subject_external_id(&req.subject);
    let recorded = own_events
        .record_best_effort(
            &req.task_id,
            ExternalEvent {
                external_id,
                provider: ADAPTER_LABEL.to_string(),
                source_name: req.source_name.clone(),
            },
        )
        .await;

    info!(
        task_id = %req.task_id,
        subject = ?req.subject,
        recorded,
        "Recorded a GitHub event the task made directly"
    );
    Ok(GithubExternalEventResponse { recorded })
}

/// The id a recorded subject is filed under.
fn subject_external_id(subject: &GithubExternalEventSubject) -> String {
    match subject {
        GithubExternalEventSubject::ReviewComment(id) => external_id::review_comment(
            moatless_types::source_control::SourceControlProviderKind::Github,
            *id,
        ),
        GithubExternalEventSubject::Review(id) => external_id::review(
            moatless_types::source_control::SourceControlProviderKind::Github,
            *id,
        ),
        GithubExternalEventSubject::IssueComment(id) => external_id::issue_comment(
            moatless_types::source_control::SourceControlProviderKind::Github,
            *id,
        ),
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Append the `Moatless task: <url>` footer to a body.
///
/// Baked in at creation so the link exists from the first revision, letting the
/// inbound echo filter recover the authoring task from any comment quoting it.
fn compose_footer(existing: &str, task_url: &str) -> String {
    let trimmed = existing.trim_end_matches('\n').to_string();
    if trimmed.is_empty() {
        format!("{FOOTER_MARKER} {task_url}\n")
    } else {
        let mut out = trimmed;
        let _ = write!(out, "\n\n---\n{FOOTER_MARKER} {task_url}\n");
        out
    }
}

/// Record `external_id` on `owner/repo` as `task_id`'s own work.
async fn note_external_event(
    own_events: &OwnEvents,
    task_id: &str,
    external_id: &str,
    owner: &str,
    repo: &str,
) {
    own_events
        .record_best_effort(
            task_id,
            super::own_event::on_repo(external_id.to_string(), owner, repo),
        )
        .await;
}

/// Authorize the caller against the Task and answer the identity a write for it
/// acts as, per [`task_write_actor`], and who it credits.
///
/// Same `NotFound`-on-denied rule the routes always had; a route naming no Task
/// authorizes nothing and acts as the caller.
async fn task_actor(
    tasks: &dyn TaskReader,
    ctx: &moatless_types::access_control::ScopeContext,
    task_id: Option<&str>,
) -> Result<(Actor, Attribution), AdapterError> {
    let task = match task_id {
        Some(task_id) => Some(ensure_task_access_with(tasks, ctx, task_id).await?),
        None => None,
    };
    let actor = task_write_actor(
        &ctx.user_id,
        task.as_ref()
            .and_then(|task| task.run_as_user_id.as_deref()),
        task.as_ref().and_then(|task| task.workspace_id.as_deref()),
    );
    Ok((actor, task_attribution(&ctx.user_id, task.as_ref())))
}

fn task_attribution(caller: &str, task: Option<&TaskDescriptor>) -> Attribution {
    Attribution::of_caller(
        caller,
        task.and_then(|task| task.owner_user_id.as_deref().or(task.created_by.as_deref())),
        task.and_then(|task| task.reporter_user_id.as_deref()),
    )
}

/// Credit `requester` in a pull request body opened under someone else's
/// account; `None` when the caller opens it as themselves.
fn with_requester(body: &str, requester: Option<&str>) -> String {
    match requester {
        Some(login) => {
            let credit = format!("Requested by {login}");
            if body.contains(&credit) {
                body.to_string()
            } else if body.trim().is_empty() {
                credit
            } else {
                format!("{body}\n\n{credit}")
            }
        }
        None => body.to_string(),
    }
}

/// Assign `driver` to the pull request the App opened for them and request
/// their review, so GitHub itself shows whose it is. Best effort, each on its
/// own: the pull request already exists, and the body credits the driver.
async fn hand_to_driver(
    api: &super::api::GithubPrApi,
    owner: &str,
    repo: &str,
    number: u64,
    driver: &str,
) {
    let (assigned, review) = tokio::join!(
        api.add_assignee(owner, repo, number, driver),
        api.request_review(owner, repo, number, driver),
    );
    if let Err(e) = assigned {
        warn!(owner, repo, number, driver, error = %e, "Failed to assign the driver to the pull request");
    }
    if let Err(e) = review {
        warn!(owner, repo, number, driver, error = %e, "Failed to request the driver's review");
    }
}

/// Build the task URL for the PR-body footer. Returns `None` when no task is
/// bound or the frontend URL isn't configured.
fn task_footer_url(frontend_url: &str, task_id: Option<&str>) -> Option<String> {
    let task_id = task_id?;
    let frontend_url = frontend_url.trim_end_matches('/');
    if frontend_url.is_empty() {
        return None;
    }
    Some(format!("{frontend_url}/tasks/{task_id}"))
}

/// Compose the PR body, truncated to GitHub's limit, with the `Moatless task:`
/// footer baked in when a task URL is available.
fn build_pr_body(body: &str, task_url: Option<&str>) -> String {
    match task_url {
        Some(url) if !body.contains(FOOTER_MARKER) => {
            // Reserve room for `\n\n---\n<marker> <url>\n`.
            let reserve = url.len() + FOOTER_MARKER.len() + 8;
            let max_body = MAX_COMMENT_LENGTH.saturating_sub(reserve);
            compose_footer(truncate_on_char_boundary(body, max_body), url)
        }
        _ => truncate_on_char_boundary(body, MAX_COMMENT_LENGTH).to_string(),
    }
}

/// Truncate a comment body to GitHub's limit and append the "view task" footer
/// when a task is associated. The user body is truncated first, reserving room
/// for the footer so the total stays within `MAX_COMMENT_LENGTH`.
async fn body_with_task_footer(
    tasks: &dyn TaskReader,
    frontend_url: &str,
    task_id: Option<&str>,
    body: &str,
) -> String {
    let footer = match task_id {
        Some(tid) => {
            moatless_loops::bindings::footer::task_comment_footer(tasks, frontend_url, tid).await
        }
        None => None,
    };
    match footer {
        Some(f) => {
            let max_body = MAX_COMMENT_LENGTH.saturating_sub(f.len());
            format!("{}{}", truncate_on_char_boundary(body, max_body), f)
        }
        None => truncate_on_char_boundary(body, MAX_COMMENT_LENGTH).to_string(),
    }
}

/// Upsert the task↔PR binding. Failure is logged and swallowed — the PR /
/// comment already exists on GitHub, so the mutation must still succeed
/// (mirrors the post-persist hooks behavior).
async fn bind_task_to_pr(
    connector: Option<&moatless_loops::loops::firing::listen::Connector>,
    owner: &str,
    repo: &str,
    pr_number: u64,
    task_id: &str,
    user_id: &str,
    scope: &BindScope,
) -> Option<String> {
    connect_pr_binding(connector, owner, repo, pr_number, task_id, user_id, scope)
        .await
        .map(|(_, binding)| binding.id)
}

/// The bound pull request's Subscription, when one matches, and the Binding.
/// `None` when nothing was bound; the cause is logged.
async fn connect_pr_binding(
    connector: Option<&moatless_loops::loops::firing::listen::Connector>,
    owner: &str,
    repo: &str,
    pr_number: u64,
    task_id: &str,
    user_id: &str,
    scope: &BindScope,
) -> Option<(Option<SubscriptionMatch>, TaskBinding)> {
    let Some(connector) = connector else {
        warn!(
            task_id,
            pr_number, "GitHub PR adapter missing binding connector"
        );
        return None;
    };
    let source_id = format!("{owner}/{repo}");
    let thread_properties = json!({
        "owner": owner,
        "repo": repo,
        "pr_number": pr_number,
    });
    match connector
        .connect_github_binding(&source_id, task_id, thread_properties, Some(user_id), scope)
        .await
    {
        Ok((rule, binding)) => {
            info!(
                task_id,
                pr_number,
                subscription_id = rule.as_ref().map_or("<none>", |r| r.id.as_str()),
                binding_id = %binding.id,
                "Connected GitHub PR binding via typed API"
            );
            Some((rule, binding))
        }
        Err(e) => {
            warn!(task_id, pr_number, error = %e, "Failed to connect GitHub PR binding via typed API");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_driver_is_assigned_and_asked_to_review() {
        use super::super::test_support::{StubResponse, start_github_api_stub};
        use axum::http::{Method, StatusCode};

        let stub = start_github_api_stub(|method, path, uri| match (method, path) {
            (Method::POST, "/repos/acme/repo/issues/7/assignees")
            | (Method::POST, "/repos/acme/repo/pulls/7/requested_reviewers") => {
                StubResponse::json(StatusCode::CREATED, serde_json::json!({}))
            }
            _ => StubResponse::not_found(uri),
        })
        .await;
        let api = super::super::api::GithubPrApi::new(
            super::super::api::http_client(moatless_core::config::HttpConfig::default().github),
            "ghs_app",
            stub.base_url(),
        );

        hand_to_driver(&api, "acme", "repo", 7, "ada").await;

        let mut bodies: Vec<(String, serde_json::Value)> = stub
            .recorded_requests()
            .await
            .into_iter()
            .map(|r| (r.uri, serde_json::from_str(&r.body).unwrap()))
            .collect();
        bodies.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            bodies,
            vec![
                (
                    "/repos/acme/repo/issues/7/assignees".to_string(),
                    serde_json::json!({"assignees": ["ada"]})
                ),
                (
                    "/repos/acme/repo/pulls/7/requested_reviewers".to_string(),
                    serde_json::json!({"reviewers": ["ada"]})
                ),
            ]
        );
    }

    /// The driver's token spent on bulk reads must not stop the App opening
    /// the pull request.
    #[tokio::test]
    async fn a_rate_limited_driver_reads_the_default_branch_as_the_app() {
        use super::super::api::{GithubPrApi, http_client};
        use super::super::test_support::{StubResponse, start_github_api_stub};
        use axum::http::StatusCode;

        let spent = start_github_api_stub(|_, _, _| {
            StubResponse::json(
                StatusCode::FORBIDDEN,
                serde_json::json!({"message": "API rate limit exceeded for user ID 1."}),
            )
        })
        .await;
        let app = start_github_api_stub(|_, path, uri| match path {
            "/repos/acme/repo" => StubResponse::json(
                StatusCode::OK,
                serde_json::json!({"default_branch": "trunk"}),
            ),
            _ => StubResponse::not_found(uri),
        })
        .await;
        let api = |token: &str, base: &str| {
            GithubPrApi::new(
                http_client(moatless_core::config::HttpConfig::default().github),
                token,
                base,
            )
        };

        let base = default_branch(
            &api("ghu_driver", spent.base_url()),
            Some(&api("ghs_app", app.base_url())),
            "acme",
            "repo",
        )
        .await
        .expect("the App reads the default branch");

        assert_eq!(base, "trunk");
        assert_eq!(spent.recorded_requests().await.len(), 1);
    }

    #[tokio::test]
    async fn github_hiding_the_repository_from_the_driver_is_a_refusal() {
        use super::super::api::{GithubPrApi, http_client};
        use super::super::test_support::{StubResponse, start_github_api_stub};
        use axum::http::StatusCode;

        for (status, refused) in [
            (StatusCode::NOT_FOUND, true),
            (StatusCode::FORBIDDEN, true),
            (StatusCode::BAD_GATEWAY, false),
        ] {
            let stub = start_github_api_stub(move |_, _, _| {
                StubResponse::json(status, serde_json::json!({"message": "Not Found"}))
            })
            .await;
            let api = GithubPrApi::new(
                http_client(moatless_core::config::HttpConfig::default().github),
                "ghu_driver",
                stub.base_url(),
            );
            let error = api
                .create_pr("acme", "repo", "t", "b", "head", "main", false)
                .await
                .expect_err("a non-success status fails the create");
            assert_eq!(refuses_the_driver(&error), refused, "{status}: {error}");
        }
    }

    #[test]
    fn only_a_refusal_hands_the_pull_request_to_the_app() {
        assert!(refuses_the_driver(
            &SharedAdapterError::AccessDenied("403".into()).into()
        ));
        for error in [
            SharedAdapterError::AdapterApi("GitHub create_pr returned 502".into()),
            SharedAdapterError::RateLimited {
                detail: "secondary rate limit".into(),
                retry_at: None,
            },
        ] {
            let shown = error.to_string();
            assert!(
                !refuses_the_driver(&error.into()),
                "{shown} must fail, not open as the App"
            );
        }
    }

    #[test]
    fn pr_body_includes_footer_when_task_url_present() {
        let out = build_pr_body("## Summary\nFix.", Some("https://x/tasks/t_1"));
        assert!(out.starts_with("## Summary"));
        assert!(out.contains("---\nMoatless task: https://x/tasks/t_1\n"));
    }

    #[test]
    fn pr_body_skips_footer_when_already_present() {
        let body = "body\n\n---\nMoatless task: https://x/tasks/t_1\n";
        let out = build_pr_body(body, Some("https://x/tasks/t_1"));
        assert_eq!(out, body);
    }

    #[test]
    fn a_pr_opened_for_someone_else_credits_them_once() {
        assert_eq!(
            with_requester("Fix.", Some("ada")),
            "Fix.\n\nRequested by ada"
        );
        assert_eq!(with_requester("", Some("ada")), "Requested by ada");
        let credited = "Fix.\n\nRequested by ada";
        assert_eq!(with_requester(credited, Some("ada")), credited);
    }

    #[test]
    fn a_pr_the_caller_opens_as_themselves_credits_nobody() {
        assert_eq!(with_requester("Fix.", None), "Fix.");
    }

    #[test]
    fn pr_body_without_task_url_is_unchanged() {
        assert_eq!(build_pr_body("body", None), "body");
    }

    #[test]
    fn pr_body_truncates_before_appending_footer() {
        let url = "https://x/tasks/t_1";
        let long_body = "a".repeat(MAX_COMMENT_LENGTH + 100);
        let out = build_pr_body(&long_body, Some(url));
        assert!(out.len() <= MAX_COMMENT_LENGTH);
        assert!(out.contains(FOOTER_MARKER));
    }
}
