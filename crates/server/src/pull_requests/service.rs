//! A repository's pull requests on whichever provider hosts it, through the
//! driver's `pull_requests` facet, written as the task's run-as user. A write
//! for a task passes its Workspace's policy, and an edit or comment goes out
//! as the driver's App or instance bot when the `credentials` facet hands
//! one out.

use std::sync::Arc;

use moatless_adapter_github_pr::api_routes::PullRequestWritePolicy;
use moatless_adapter_model::binding::{BindReason, BindScope};
use moatless_adapter_model::error::{AdapterError, SharedAdapterError};
use moatless_adapter_model::footer::FOOTER_MARKER;
use moatless_adapter_pull_request::own_event;
use moatless_api_schemas::pull_requests::{
    CreatePullRequestRequest, CreatePullRequestResponse, EditPullRequestRequest,
    PullRequestCheckResponse, PullRequestChecksResponse, PullRequestCommentRequest,
    PullRequestCommentResponse, PullRequestResponse,
};
use moatless_core::decision_log::SandboxCaller;
use moatless_loops::adapters::access::ensure_task_access_with;
use moatless_loops::bindings::creation::PullRequestReadCheck;
use moatless_loops::bindings::footer::task_comment_footer;
use moatless_loops::bindings::operations::Bindings;
use moatless_loops::loops::firing::listen::Connector;
use moatless_ports::identity::GitHostTokenError;
use moatless_ports::source_control::{
    NewPullRequest, PullRequest, PullRequestApiWrite, PullRequestEdit, PullRequests,
    SourceControlDriver, SourceControlError,
};
use moatless_ports::task::{TaskDescriptor, TaskReader};
use moatless_source_control::SourceControlDrivers;
use moatless_types::access_control::{Actor, ScopeContext};
use moatless_types::adapter::{AdapterConnection, AdapterKind, TaskBinding};
use moatless_types::attribution::Attribution;
use moatless_types::pull_request_conversation::{PullRequestCheck, PullRequestCheckStatus};
use moatless_types::pull_request_key::{PULL_REQUEST_SUBJECT_KIND, pull_request_key};
use moatless_types::source_control::{PullRequestRef, SourceControlRepo};
use moatless_workspaces::repository::Repositories;
use serde_json::json;
use tracing::{info, warn};

use crate::source_control_policy::{Request as PolicyRequest, WorkspacePolicy};

/// What every pull request operation reads.
pub struct PullRequestService {
    pub(crate) repositories: Arc<Repositories>,
    pub(crate) drivers: Arc<SourceControlDrivers>,
    pub(crate) policy: Arc<WorkspacePolicy>,
    pub(crate) tasks: Arc<dyn TaskReader>,
    pub(crate) bindings: Arc<Bindings>,
    pub(crate) connections: Arc<moatless_adapter_model::connections::ConnectionRouting>,
    pub(crate) own_events: Arc<moatless_loops::bindings::own_events::OwnEvents>,
    pub(crate) github: Option<Arc<Connector>>,
    pub(crate) frontend_url: String,
}

/// One repository's pull requests as one actor writes them.
struct Target {
    repo: SourceControlRepo,
    driver: Arc<SourceControlDriver>,
    pulls: Arc<dyn PullRequests>,
    token: String,
    actor: Actor,
    task: Option<TaskDescriptor>,
}

/// The pull request `number` on `target`'s repository.
fn pull_request_ref(target: &Target, number: u64) -> PullRequestRef {
    PullRequestRef {
        provider: target.repo.provider(),
        host: target.repo.host().to_string(),
        owner: target.repo.owner().to_string(),
        repo: target.repo.name().to_string(),
        number,
    }
}

impl PullRequestService {
    /// Open a pull request, or answer the one `head` already has open, and
    /// bind it to `task_id`.
    pub async fn create(
        &self,
        ctx: &ScopeContext,
        repository_id: &str,
        req: CreatePullRequestRequest,
        sandbox_id: Option<&str>,
    ) -> Result<CreatePullRequestResponse, AdapterError> {
        let target = self
            .target(ctx, repository_id, req.task_id.as_deref())
            .await?;
        self.check_write(
            ctx,
            sandbox_id,
            req.task_id.as_deref(),
            &target.repo,
            PullRequestApiWrite::Create,
        )
        .await?;
        if req.draft && !target.driver.definition.capabilities.draft {
            return Err(bad_request(format!(
                "{} does not support draft pull requests",
                target.driver.definition.label
            )));
        }
        let base = match req.base {
            Some(base) => base,
            None => target
                .driver
                .source_control
                .default_branch(&target.repo, Some(&target.token))
                .await
                .map_err(source_control_error)?
                .ok_or_else(|| bad_request("the repository has no default branch; pass a base"))?,
        };
        let body = self
            .with_footer(req.body.unwrap_or_default(), req.task_id.as_deref())
            .await;
        let new = NewPullRequest {
            title: req.title,
            body,
            head: req.head,
            base,
            draft: req.draft,
        };
        let (created, opened_existing) =
            match target.pulls.create(&target.repo, &new, &target.token).await {
                Ok(created) => (created, false),
                Err(error) => {
                    let open = target
                        .pulls
                        .list_by_head(&target.repo, &new.head, &target.token)
                        .await
                        .ok()
                        .and_then(|open| open.into_iter().next());
                    (open.ok_or_else(|| source_control_error(error))?, true)
                }
            };
        let binding_id = match &target.task {
            Some(task) => self
                .bind(
                    &target,
                    created.number,
                    &task.task_id,
                    &ctx.user_id,
                    &BindScope {
                        close_on_subject_close: req.close_task_on_close,
                        ..BindScope::because(BindReason::Creator)
                    },
                )
                .await
                .map(|binding| binding.id),
            None => None,
        };
        Ok(CreatePullRequestResponse {
            pull_request: response(&target, created),
            opened_existing,
            binding_id,
        })
    }

    /// The pull request `number`, `NotFound` when the host has none.
    pub async fn view(
        &self,
        ctx: &ScopeContext,
        repository_id: &str,
        number: u64,
        task_id: Option<&str>,
        caller: Option<&SandboxCaller>,
    ) -> Result<PullRequestResponse, AdapterError> {
        let target = self.target(ctx, repository_id, task_id).await?;
        self.log_read(caller, &target, number).await;
        let found = read(&target, number).await?;
        Ok(response(&target, found))
    }

    /// The checks on `number`'s head commit, read as `task_id`'s run-as user.
    pub async fn checks(
        &self,
        ctx: &ScopeContext,
        repository_id: &str,
        number: u64,
        task_id: Option<&str>,
    ) -> Result<PullRequestChecksResponse, AdapterError> {
        let target = self.target(ctx, repository_id, task_id).await?;
        let reviews = target.driver.pull_request_reviews.clone().ok_or_else(|| {
            bad_request(format!(
                "{} pull request checks are not read yet",
                target.driver.definition.label
            ))
        })?;
        let status = reviews
            .status(&target.repo, number, &target.token)
            .await
            .map_err(source_control_error)?;
        Ok(PullRequestChecksResponse {
            checks: status.checks.into_iter().map(check_response).collect(),
        })
    }

    /// The open pull requests whose head is `head`.
    pub async fn list_by_head(
        &self,
        ctx: &ScopeContext,
        repository_id: &str,
        head: &str,
        task_id: Option<&str>,
        caller: Option<&SandboxCaller>,
    ) -> Result<Vec<PullRequestResponse>, AdapterError> {
        let target = self.target(ctx, repository_id, task_id).await?;
        let open = target
            .pulls
            .list_by_head(&target.repo, head, &target.token)
            .await
            .map_err(source_control_error)?;
        for pr in &open {
            self.log_read(caller, &target, pr.number).await;
        }
        Ok(open.into_iter().map(|pr| response(&target, pr)).collect())
    }

    /// Edit `number`; a replaced body keeps `task_id`'s footer.
    pub async fn edit(
        &self,
        ctx: &ScopeContext,
        repository_id: &str,
        number: u64,
        req: EditPullRequestRequest,
        caller: Option<&SandboxCaller>,
        sandbox_id: Option<&str>,
    ) -> Result<PullRequestResponse, AdapterError> {
        let target = self
            .target(ctx, repository_id, req.task_id.as_deref())
            .await?;
        self.check_write(
            ctx,
            sandbox_id,
            req.task_id.as_deref(),
            &target.repo,
            PullRequestApiWrite::Edit(number),
        )
        .await?;
        self.log_write(caller, &target, number).await;
        let (token, credit) = self.writer(ctx, &target).await?;
        let body = match req.body {
            Some(body) => {
                let body = moatless_source_control::credit_driver(&body, credit.as_deref());
                Some(self.with_footer(body, req.task_id.as_deref()).await)
            }
            None => None,
        };
        let edit = PullRequestEdit {
            title: req.title,
            body,
            base: req.base,
        };
        let edited = target
            .pulls
            .edit(&target.repo, number, &edit, &token)
            .await
            .map_err(source_control_error)?;
        Ok(response(&target, edited))
    }

    /// Post a top-level comment, footered with `task_id`'s link.
    pub async fn comment(
        &self,
        ctx: &ScopeContext,
        repository_id: &str,
        number: u64,
        req: PullRequestCommentRequest,
        caller: Option<&SandboxCaller>,
        sandbox_id: Option<&str>,
    ) -> Result<PullRequestCommentResponse, AdapterError> {
        let target = self
            .target(ctx, repository_id, req.task_id.as_deref())
            .await?;
        self.check_write(
            ctx,
            sandbox_id,
            req.task_id.as_deref(),
            &target.repo,
            PullRequestApiWrite::Comment(number),
        )
        .await?;
        self.log_write(caller, &target, number).await;
        let (token, credit) = self.writer(ctx, &target).await?;
        let body = moatless_source_control::credit_driver(&req.body, credit.as_deref());
        let body = self.with_footer(body, req.task_id.as_deref()).await;
        let posted = target
            .pulls
            .comment(&target.repo, number, &body, &token)
            .await
            .map_err(source_control_error)?;
        if let Some(task) = &target.task {
            self.own_events
                .record_best_effort(
                    &task.task_id,
                    own_event::event(
                        target.repo.provider(),
                        target.repo.owner(),
                        target.repo.name(),
                        &own_event::Made::IssueComment(posted.id),
                    ),
                )
                .await;
        }
        Ok(PullRequestCommentResponse {
            id: posted.id,
            html_url: posted.html_url,
        })
    }

    /// [`Bindings::log_pull_request_read`] for `number` on `target`.
    async fn log_read(&self, caller: Option<&SandboxCaller>, target: &Target, number: u64) {
        self.bindings
            .log_pull_request_read(caller, "rest", &pull_request_ref(target, number))
            .await;
    }

    /// [`Bindings::log_pull_request_write`] for `number` on `target`.
    async fn log_write(&self, caller: Option<&SandboxCaller>, target: &Target, number: u64) {
        self.bindings
            .log_pull_request_write(caller, "rest", &pull_request_ref(target, number))
            .await;
    }

    async fn target(
        &self,
        ctx: &ScopeContext,
        repository_id: &str,
        task_id: Option<&str>,
    ) -> Result<Target, AdapterError> {
        let repository = self
            .repositories
            .find_by_id(repository_id, ctx)
            .await
            .map_err(|e| SharedAdapterError::Internal(e.to_string()))?
            .ok_or_else(|| SharedAdapterError::NotFound(format!("repository {repository_id}")))?;
        let repo = repository
            .remote
            .and_then(|remote| remote.host_repo)
            .ok_or_else(|| bad_request("the repository has no source control remote"))?;
        self.target_on(ctx, repo, task_id).await
    }

    /// [`Self::target`] for a repository named by its host coordinates rather
    /// than a registered id.
    async fn target_on(
        &self,
        ctx: &ScopeContext,
        repo: SourceControlRepo,
        task_id: Option<&str>,
    ) -> Result<Target, AdapterError> {
        let driver = self
            .drivers
            .for_repo(&repo)
            .await
            .map_err(source_control_error)?;
        let pulls = driver.pull_requests.clone().ok_or_else(|| {
            bad_request(format!(
                "pull requests on {} are not supported yet",
                driver.definition.label
            ))
        })?;
        let task = match task_id {
            Some(task_id) => {
                Some(ensure_task_access_with(self.tasks.as_ref(), ctx, task_id).await?)
            }
            None => None,
        };
        let actor = write_actor(
            &ctx.user_id,
            task.as_ref().and_then(|t| t.run_as_user_id.as_deref()),
        );
        let token = driver
            .credentials
            .token(&actor, &repo)
            .await
            .map_err(token_error)?;
        Ok(Target {
            repo,
            driver,
            pulls,
            token,
            actor,
            task,
        })
    }

    /// The token an edit or comment goes out with, and the profile link it
    /// credits: for a task's write, the App's or instance bot's crediting the
    /// caller when the `credentials` facet hands one out; else the target's
    /// own and none, so a person's own write stays theirs.
    async fn writer(
        &self,
        ctx: &ScopeContext,
        target: &Target,
    ) -> Result<(String, Option<String>), AdapterError> {
        if target.task.is_none() {
            return Ok((target.token.clone(), None));
        }
        let credentials = &target.driver.credentials;
        let Some(bot) = credentials
            .write_token(&target.actor, &target.repo)
            .await
            .map_err(token_error)?
        else {
            return Ok((target.token.clone(), None));
        };
        let attribution = Attribution::of_caller(
            &ctx.user_id,
            target
                .task
                .as_ref()
                .and_then(|t| t.owner_user_id.as_deref()),
            target
                .task
                .as_ref()
                .and_then(|t| t.reporter_user_id.as_deref()),
        );
        let credit = match credentials.credited_login(&attribution).await {
            Ok(credited) => credited.map(|(_, login)| credentials.profile_link(&login)),
            Err(error) => {
                warn!(%error, "Failed to read who a pull request write credits");
                None
            }
        };
        Ok((bot.token, credit))
    }

    async fn with_footer(&self, body: String, task_id: Option<&str>) -> String {
        let Some(task_id) = task_id.filter(|_| !body.contains(FOOTER_MARKER)) else {
            return body;
        };
        match task_comment_footer(self.tasks.as_ref(), &self.frontend_url, task_id).await {
            Some(footer) => body + &footer,
            None => body,
        }
    }

    /// Bind `number` to `task_id` the way the provider's inbound events will
    /// find it; `None`, logged, when nothing was bound.
    async fn bind(
        &self,
        target: &Target,
        number: u64,
        task_id: &str,
        user_id: &str,
        scope: &BindScope,
    ) -> Option<TaskBinding> {
        let bound = match AdapterKind::parse(target.repo.provider().as_str()) {
            Some(AdapterKind::Github) => {
                self.bind_github(target, number, task_id, user_id, scope)
                    .await
            }
            Some(kind) => {
                self.bind_instance(kind, target, number, task_id, scope)
                    .await
            }
            None => Err(bad_request(format!(
                "{} pull requests cannot be bound to a task yet",
                target.driver.definition.label
            ))),
        };
        match bound {
            Ok(binding) => {
                info!(task_id, number, binding_id = %binding.id, subject_key = %binding.subject_key, "Bound pull request to task");
                Some(binding)
            }
            Err(error) => {
                warn!(task_id, number, %error, "Failed to bind pull request to task");
                None
            }
        }
    }

    /// GitHub's binding, through the App connection its webhooks route by.
    async fn bind_github(
        &self,
        target: &Target,
        number: u64,
        task_id: &str,
        user_id: &str,
        scope: &BindScope,
    ) -> Result<TaskBinding, AdapterError> {
        let connector = self
            .github
            .as_ref()
            .ok_or_else(|| SharedAdapterError::AdapterNotConfigured("pull_request".into()))?;
        let (owner, repo) = (target.repo.owner(), target.repo.name());
        let (_, binding) = connector
            .connect_github_binding(
                &format!("{owner}/{repo}"),
                task_id,
                json!({ "owner": owner, "repo": repo, "pr_number": number }),
                Some(user_id),
                scope,
            )
            .await?;
        Ok(binding)
    }

    /// A self-hosted provider's binding, hung off the host's declared
    /// connection.
    async fn bind_instance(
        &self,
        kind: AdapterKind,
        target: &Target,
        number: u64,
        task_id: &str,
        scope: &BindScope,
    ) -> Result<TaskBinding, AdapterError> {
        let connection = self.instance_connection(kind, target.repo.host()).await?;
        let pull_request = pull_request_ref(target, number);
        let destination = destination_config(target, &pull_request);
        self.bindings
            .bind(
                &connection,
                None,
                task_id,
                kind.as_str(),
                PULL_REQUEST_SUBJECT_KIND,
                &pull_request_key(&pull_request),
                destination,
                moatless_loops::bindings::runtime::ORIGIN_CONNECTED_THREAD,
                None,
                scope,
            )
            .await
    }

    /// The host's declared connection; refused when Helm's `connections`
    /// declares none for it.
    async fn instance_connection(
        &self,
        kind: AdapterKind,
        host: &str,
    ) -> Result<AdapterConnection, AdapterError> {
        self.connections
            .by_scope_value(kind.as_str(), host)
            .await
            .map_err(SharedAdapterError::from)?
            .ok_or_else(|| {
                SharedAdapterError::BadRequest(format!(
                    "no {kind} connection for {host} is declared in Helm's `connections`"
                ))
                .into()
            })
    }
}

/// Reads as [`PullRequestService::view`] does; a host with no pull request
/// driver refuses.
#[async_trait::async_trait]
impl PullRequestReadCheck for PullRequestService {
    async fn check(
        &self,
        ctx: &ScopeContext,
        task_id: &str,
        pull_request: &PullRequestRef,
    ) -> Result<serde_json::Value, AdapterError> {
        let target = self
            .target_on(ctx, pull_request.source_control_repo(), Some(task_id))
            .await?;
        read(&target, pull_request.number).await?;
        Ok(destination_config(
            &target,
            &pull_request_ref(&target, pull_request.number),
        ))
    }
}

/// The `destination_config` of a Binding on `pull_request`.
fn destination_config(target: &Target, pull_request: &PullRequestRef) -> serde_json::Value {
    json!({
        "provider": pull_request.provider.as_str(),
        "host": pull_request.host,
        "owner": pull_request.owner,
        "repo": pull_request.repo,
        "pr_number": pull_request.number,
        "url": target.driver.definition.pull_request_url(pull_request),
    })
}

#[async_trait::async_trait]
impl PullRequestWritePolicy for PullRequestService {
    async fn check_write(
        &self,
        ctx: &ScopeContext,
        sandbox_id: Option<&str>,
        task_id: Option<&str>,
        repo: &SourceControlRepo,
        write: PullRequestApiWrite,
    ) -> Result<(), AdapterError> {
        let Some(task_id) = sandbox_id.or(task_id) else {
            return Ok(());
        };
        let task = ensure_task_access_with(self.tasks.as_ref(), ctx, task_id).await?;
        let Some(workspace_id) = task.workspace_id.as_deref() else {
            return Ok(());
        };
        let driver = self
            .drivers
            .for_repo(repo)
            .await
            .map_err(source_control_error)?;
        let actor = write_actor(&ctx.user_id, task.run_as_user_id.as_deref());
        let Err(refusal) = self
            .policy
            .check_pull_request(
                driver.policy.as_ref(),
                workspace_id,
                actor.user_id(),
                repo,
                write,
            )
            .await
        else {
            return Ok(());
        };
        let (method, path) = driver.policy.pull_request_write(repo, write);
        let request = PolicyRequest {
            proxy: "pull_requests",
            sandbox_id: sandbox_id.unwrap_or_default(),
            workspace_id,
            method,
            path,
        };
        if self.policy.refuses(&request, &refusal) {
            return Err(SharedAdapterError::AccessDenied(refusal.message).into());
        }
        Ok(())
    }
}

/// The pull request `number` on `target`, `NotFound` when the host has none.
async fn read(target: &Target, number: u64) -> Result<PullRequest, AdapterError> {
    target
        .pulls
        .get(&target.repo, number, Some(&target.token))
        .await
        .map_err(source_control_error)?
        .ok_or_else(|| {
            AdapterError::from(SharedAdapterError::NotFound(format!(
                "pull request #{number}"
            )))
        })
}

/// The task's run-as on behalf of `caller`, else `caller`; never a workspace
/// pin, deliberately: a pinned token would write as whoever pinned it rather
/// than as the user or bot the task runs as.
fn write_actor(caller: &str, run_as: Option<&str>) -> Actor {
    match run_as.filter(|id| !id.is_empty()) {
        Some(run_as) => Actor::of(run_as).on_behalf_of(Some(caller)),
        None => Actor::of(caller),
    }
}

fn response(target: &Target, pr: PullRequest) -> PullRequestResponse {
    PullRequestResponse {
        provider: target.repo.provider().as_str().to_string(),
        number: pr.number,
        title: pr.title,
        body: pr.body,
        state: pr.state.as_str().to_string(),
        draft: pr.draft,
        html_url: pr.html_url,
        head: pr.head_ref,
        base: pr.base_ref,
        author: pr.author,
    }
}

fn check_response(check: PullRequestCheck) -> PullRequestCheckResponse {
    let bucket = match check.status {
        PullRequestCheckStatus::Success => "pass",
        PullRequestCheckStatus::Failure | PullRequestCheckStatus::ActionRequired => "fail",
        PullRequestCheckStatus::Pending => "pending",
        PullRequestCheckStatus::Skipped | PullRequestCheckStatus::Neutral => "skipping",
        PullRequestCheckStatus::Cancelled => "cancel",
    };
    PullRequestCheckResponse {
        name: check.name,
        bucket: bucket.to_string(),
        description: check.description,
        link: check.url,
        required: check.required,
    }
}

fn bad_request(message: impl Into<String>) -> AdapterError {
    SharedAdapterError::BadRequest(message.into()).into()
}

fn source_control_error(error: SourceControlError) -> AdapterError {
    match error {
        SourceControlError::Unsupported { .. } | SourceControlError::UnsupportedVersion { .. } => {
            bad_request(error.to_string())
        }
        other => SharedAdapterError::AdapterApi(other.to_string()).into(),
    }
}

fn token_error(error: GitHostTokenError) -> AdapterError {
    SharedAdapterError::AdapterApi(error.to_string()).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_as_task_writes_as_its_run_as_on_behalf_of_the_caller() {
        let actor = write_actor("ada", Some("bot"));
        assert_eq!(actor.user_id(), "bot");
        assert_eq!(write_actor("ada", Some("")).user_id(), "ada");
    }
}
