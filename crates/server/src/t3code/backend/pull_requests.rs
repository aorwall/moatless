//! [`BoundPullRequestSource`], and the binding a thread reaches a pull request
//! through.

use super::pull_request_reviews::review_error;
use crate::state::AppState;
use async_trait::async_trait;
use moatless_loops::bindings::status_service;
use moatless_ports::source_control::PullRequest;
use moatless_ports::task::TaskReader;
use moatless_t3code::ports::{
    BoundPullRequest, BoundPullRequestSource, BoundTasks, CommandRefusal, PullRequestError,
    ResolvedPullRequest, ThreadPullRequestRef,
};
use moatless_types::access_control::Actor;
use moatless_types::access_control::ScopeContext;
use moatless_types::adapter::TaskBinding;
use moatless_types::pull_request_conversation::{MergeQueueEntry, MergeQueueState};
use moatless_types::pull_request_key::{
    PULL_REQUEST_SUBJECT_KIND, parse_pull_request_key, pull_request_key,
};
use moatless_types::source_control::{
    Definition, GITHUB_HOST, PullRequestRef, SourceControlProviderKind, SourceControlRepo,
};

pub struct AppStateBoundPullRequests(pub AppState);

#[async_trait]
impl BoundPullRequestSource for AppStateBoundPullRequests {
    async fn bound_pull_requests(&self, task_id: &str) -> Vec<BoundPullRequest> {
        let Ok(bindings) = self.0.task_bindings.for_task(task_id).await else {
            return Vec::new();
        };
        let mut bound = Vec::new();
        for binding in bindings.into_iter().filter(|binding| {
            binding.is_active() && binding.subject_kind == PULL_REQUEST_SUBJECT_KIND
        }) {
            let stored = self.bound_pull_request_from_binding(&binding);
            // A webhook writes the row and wakes the client, which must read
            // that write rather than what this process last fetched.
            if status_service::recorded_recently(&binding, chrono::Utc::now())
                && let Some(pr) = stored
            {
                bound.push(pr);
                continue;
            }
            // Walks every stale binding on the Task, not just the one asked
            // after, so resolving one warms the rest. A failed refresh keeps
            // what was stored, and drops only a PR nothing ever polled.
            let refreshed = self
                .refresh_binding(task_id, &binding)
                .await
                .as_ref()
                .and_then(|binding| self.bound_pull_request_from_binding(binding));
            bound.extend(refreshed.or(stored));
        }
        bound
    }

    async fn tasks_bound_to(
        &self,
        host: Option<String>,
        repository: &str,
        number: u64,
    ) -> Option<BoundTasks> {
        let (owner, repo) = repository.split_once('/')?;
        let host = host.as_deref().unwrap_or(GITHUB_HOST).to_ascii_lowercase();
        // Every kind's key is tried: the host alone does not say which
        // provider it runs.
        for &provider in SourceControlProviderKind::ALL {
            let pull_request = PullRequestRef {
                provider,
                host: host.clone(),
                owner: owner.to_string(),
                repo: repo.to_string(),
                number,
            };
            let Ok(bindings) = self
                .0
                .task_bindings
                .for_subject(
                    provider.as_str(),
                    PULL_REQUEST_SUBJECT_KIND,
                    &pull_request_key(&pull_request),
                )
                .await
            else {
                continue;
            };
            // Task ids only, and no status refresh: the refresh spends the
            // Task creator's token, so it must not run before the caller has
            // authorized the viewer against these Tasks.
            let task_ids: Vec<String> = bindings
                .into_iter()
                .filter(TaskBinding::is_active)
                .map(|binding| binding.task_id)
                .collect();
            if !task_ids.is_empty() {
                return Some(BoundTasks {
                    repo: pull_request.source_control_repo(),
                    task_ids,
                });
            }
        }
        None
    }

    async fn resolve_pull_request(
        &self,
        viewer: &ScopeContext,
        repository_id: &str,
        reference: &str,
    ) -> Result<ResolvedPullRequest, PullRequestError> {
        let repo = self.remote(viewer, repository_id).await?;
        let definition = self
            .0
            .source_control
            .for_repo(&repo)
            .await
            .map_err(review_error)?
            .definition
            .clone();
        let (repo, number) =
            parse_reference(&definition, &repo, reference).ok_or(PullRequestError::NotFound)?;
        let (reviews, token) = self.reviews(viewer, &repo).await?;
        let pr = reviews
            .overview(&repo, number, &token)
            .await
            .map_err(review_error)?;
        Ok(ResolvedPullRequest {
            number: pr.number,
            title: pr.title,
            url: pr.url,
            base_branch: pr.base_ref,
            head_branch: pr.head_ref,
            state: pr.state,
        })
    }

    async fn open_pull_request_for_head(
        &self,
        viewer: &ScopeContext,
        repository_id: &str,
        head: &str,
    ) -> Option<ResolvedPullRequest> {
        let repo = self.remote(viewer, repository_id).await.ok()?;
        let driver = self.0.source_control.for_repo(&repo).await.ok()?;
        let token = driver
            .credentials
            .token(&Actor::of(&viewer.user_id), &repo)
            .await
            .ok()?;
        driver
            .pull_requests
            .as_ref()?
            .list_by_head(&repo, head, &token)
            .await
            .ok()?
            .into_iter()
            .next()
            .map(resolved_pull_request)
    }
}

impl AppStateBoundPullRequests {
    /// Fetch live status for a binding whose persisted blob is stale or
    /// incomplete and return a copy carrying the freshly written-through
    /// fields. `None` when no live status could be obtained.
    async fn refresh_binding(&self, task_id: &str, binding: &TaskBinding) -> Option<TaskBinding> {
        let created_by = self.task_creator(task_id).await?;
        let status = status_service::get_or_fetch(
            self.0.adapters.as_ref(),
            self.0.task_bindings.as_ref(),
            binding,
            &created_by,
        )
        .await?;
        let mut refreshed = binding.clone();
        refreshed.external_status = status.status.clone();
        refreshed.external_state_kind = status.state_kind.clone();
        refreshed.external_status_raw = Some(status.raw.clone());
        Some(refreshed)
    }

    /// The login of the Task's creator, whose token the GitHub status fetch
    /// resolves.
    async fn task_creator(&self, task_id: &str) -> Option<String> {
        #[expect(
            clippy::disallowed_methods,
            reason = "the caller already checked the viewer's access to this Task"
        )]
        let system = ScopeContext::system();
        self.0
            .task_reader
            .describe(task_id, &system)
            .await
            .ok()
            .flatten()?
            .created_by
    }

    /// The repository a Repository's remote names, if the viewer can be shown
    /// it and it has one.
    async fn remote(
        &self,
        viewer: &ScopeContext,
        repository_id: &str,
    ) -> Result<SourceControlRepo, PullRequestError> {
        self.0
            .repositories
            .find_by_id(repository_id, viewer)
            .await
            .map_err(|error| PullRequestError::Failed(error.to_string()))?
            .ok_or(PullRequestError::NotFound)?
            .remote
            .and_then(|remote| remote.host_repo)
            .ok_or_else(|| {
                PullRequestError::Unavailable("This repository has no git host remote.".to_string())
            })
    }

    /// Recover the pull request a binding points at, in the shape the status
    /// surface reports. `None` when the persisted blob predates base and head,
    /// so the toolbar shows no pull request rather than one with blank
    /// branches.
    fn bound_pull_request_from_binding(&self, binding: &TaskBinding) -> Option<BoundPullRequest> {
        bound_pull_request_from_binding(binding, |kind| self.0.source_control.definition(kind))
    }
}

fn resolved_pull_request(pr: PullRequest) -> ResolvedPullRequest {
    ResolvedPullRequest {
        number: pr.number,
        title: pr.title,
        url: pr.html_url,
        base_branch: pr.base_ref,
        head_branch: pr.head_ref,
        state: pr.state.as_str().to_string(),
    }
}

/// The pull request `reference` names against `repo`: a bare number, an
/// `owner/name#N` or its browser URL, on `repo`'s own host.
pub(super) fn parse_reference(
    definition: &Definition,
    repo: &SourceControlRepo,
    reference: &str,
) -> Option<(SourceControlRepo, u64)> {
    let reference = reference.trim();
    if let Ok(number) = reference.parse::<u64>() {
        return Some((repo.clone(), number));
    }
    if let Some((repository, number)) = reference.split_once('#') {
        let (owner, name) = repository.trim().split_once('/')?;
        let (owner, name) = (owner.trim(), name.trim());
        if owner.is_empty() || name.is_empty() || name.contains('/') {
            return None;
        }
        let named = SourceControlRepo::new(repo.provider(), repo.host(), owner, name);
        return Some((named, number.trim().parse().ok()?));
    }
    let bare = reference
        .strip_prefix("https://")
        .or_else(|| reference.strip_prefix("http://"))
        .unwrap_or(reference);
    let named = definition.parse_pull_request_url(&format!("https://{bare}"))?;
    named
        .host
        .eq_ignore_ascii_case(repo.host())
        .then(|| (named.source_control_repo(), named.number))
}

/// [`AppStateBoundPullRequests::bound_pull_request_from_binding`], with
/// `definition` naming each kind's URL shape for a blob that recorded none.
fn bound_pull_request_from_binding<'a>(
    binding: &TaskBinding,
    definition: impl Fn(SourceControlProviderKind) -> Option<&'a Definition>,
) -> Option<BoundPullRequest> {
    let pull_request = parse_pull_request_key(&binding.subject_key)?;
    let (repository, number) = (pull_request.repository(), pull_request.number);
    let raw = binding.external_status_raw.as_ref()?;
    let non_empty = |key: &str| {
        raw.get(key)
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let base_ref = non_empty("baseRef")?;
    let head_ref = non_empty("headRef")?;
    let title = non_empty("title").unwrap_or_else(|| binding.subject_key.clone());
    let url = non_empty("url").or_else(|| {
        definition(pull_request.provider)
            .map(|definition| definition.pull_request_url(&pull_request))
    })?;
    let state_kind = binding
        .external_state_kind
        .clone()
        .unwrap_or_else(|| "open".to_string());
    Some(BoundPullRequest {
        provider: pull_request.provider,
        host: pull_request.host.clone(),
        number,
        repository: repository.to_string(),
        title,
        url,
        base_ref,
        head_ref,
        state_kind,
        merge_queue: raw.get("mergeQueue").and_then(merge_queue_entry),
        // `last_event_at` stands in for a binding whose status has never been
        // refreshed: it moves whenever the adapter touches the binding, so it
        // never reports a fresher read than actually happened.
        status_read_at: binding
            .external_status_updated_at
            .unwrap_or(binding.last_event_at),
    })
}

/// The `mergeQueue` the GitHub adapter stores in a binding's status blob.
fn merge_queue_entry(stored: &serde_json::Value) -> Option<MergeQueueEntry> {
    Some(MergeQueueEntry {
        state: MergeQueueState::parse(stored.get("state")?.as_str()?)?,
        position: stored.get("position")?.as_u64()?,
    })
}

/// Splits a `ThreadPullRequestRef` into `owner` and `repo`.
///
/// Only GitHub is bound; a reference on another host is refused by name.
pub(super) fn github_owner_repo(
    reference: &ThreadPullRequestRef,
) -> Result<(&str, &str), CommandRefusal> {
    if reference.host != GITHUB_HOST {
        return Err(CommandRefusal::Unsupported {
            command: "thread.pull-request.link".to_string(),
            reason: format!("`{}` pull requests are not supported.", reference.host),
        });
    }
    reference
        .repository
        .split_once('/')
        .filter(|(owner, repo)| !owner.is_empty() && !repo.is_empty())
        .ok_or_else(|| CommandRefusal::Rejected {
            message: format!(
                "`{}` is not an `owner/name` repository.",
                reference.repository
            ),
        })
}
