//! A pull request read from its git host: `pullRequests.detail` and its diff.
//!
//! Every read is authorized through the project it names, which must place
//! the pull request's repository, or else through a Task the viewer
//! may read that is bound to it: an arbitrary reference answers not found.

use chrono::{DateTime, Utc};
use moatless_types::access_control::ScopeContext;
use moatless_types::pull_request_conversation::{
    MergeQueueEntry, MergeQueueRemoval, PullRequestArtifact, PullRequestArtifactPage,
    PullRequestStatus, PullRequestViewerRights,
};
use moatless_types::source_control::{Capabilities, Definition, SourceControlRepo};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::dao::{Conversation, ConversationDao};
use crate::nominal_path;
use crate::ports::{
    BoundPullRequestSource, PullRequestError, PullRequestOverview, PullRequestReviewSource,
};
use crate::pull_request_conversation::{actor_json, check_json, label_json};
use crate::review::PullRequestSummaryError;
use crate::workspace_listing::WorkspaceListing;

/// Why a pull request could not be read or written.
#[derive(Debug)]
pub(crate) enum PullRequestReviewError {
    /// No readable Task is bound to the reference. One answer for every cause,
    /// as [`PullRequestSummaryError::Unknown`] is.
    Unknown,
    Store(sqlx::Error),
    Host(PullRequestError),
    /// The write cannot be made; the message says why.
    Refused(String),
}

impl From<PullRequestSummaryError> for PullRequestReviewError {
    fn from(error: PullRequestSummaryError) -> Self {
        match error {
            PullRequestSummaryError::Unknown => Self::Unknown,
            PullRequestSummaryError::Store(error) => Self::Store(error),
        }
    }
}

impl From<sqlx::Error> for PullRequestReviewError {
    fn from(error: sqlx::Error) -> Self {
        Self::Store(error)
    }
}

impl From<PullRequestError> for PullRequestReviewError {
    fn from(error: PullRequestError) -> Self {
        match error {
            PullRequestError::NotFound => Self::Unknown,
            other => Self::Host(other),
        }
    }
}

/// What a request names: the project it was opened in and the pull request.
pub(crate) struct PullRequestTarget<'a> {
    pub(crate) project_id: &'a str,
    /// The git host, when the client named it; GitHub's otherwise.
    pub(crate) host: Option<&'a str>,
    pub(crate) repository: &'a str,
    pub(crate) number: u64,
}

/// [`PullRequestTarget`], owned as a request decoded it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct NamedPullRequest {
    pub(crate) project_id: String,
    pub(crate) host: Option<String>,
    pub(crate) repository: String,
    pub(crate) number: u64,
}

impl NamedPullRequest {
    pub(crate) fn target(&self) -> PullRequestTarget<'_> {
        PullRequestTarget {
            project_id: &self.project_id,
            host: self.host.as_deref(),
            repository: &self.repository,
            number: self.number,
        }
    }
}

/// The ports and reads every function here takes.
pub(crate) struct ReviewPorts<'a> {
    pub(crate) conversations: &'a dyn ConversationDao,
    pub(crate) workspaces: &'a dyn WorkspaceListing,
    pub(crate) bound: &'a dyn BoundPullRequestSource,
    pub(crate) host: &'a dyn PullRequestReviewSource,
}

/// The contract's `PullRequestRef`, as far as it names a pull request.
///
/// Every field is optional here so that a missing one is answered with the
/// caller's typed refusal rather than refused by the decode as a defect.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PullRequestRef {
    project_id: Option<String>,
    host: Option<String>,
    repository: Option<String>,
    number: Option<u64>,
}

impl PullRequestRef {
    /// The pull request named, or `None` when the project, repository or
    /// number is missing, blank or zero.
    pub(crate) fn target(&self) -> Option<NamedPullRequest> {
        let text = |value: &Option<String>| {
            value
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        let number = self.number.filter(|number| *number != 0)?;
        Some(NamedPullRequest {
            project_id: text(&self.project_id)?,
            host: text(&self.host).map(|host| host.to_ascii_lowercase()),
            repository: text(&self.repository)?,
            number,
        })
    }
}

/// The pull request a `PullRequestRef`-shaped body names; see
/// [`PullRequestRef::target`].
pub(crate) fn pull_request_ref(payload: &Value) -> Option<NamedPullRequest> {
    PullRequestRef::deserialize(payload).ok()?.target()
}

/// The ports a request answers from.
pub(crate) fn review_ports(state: &crate::state::UiRpcState) -> ReviewPorts<'_> {
    ReviewPorts {
        conversations: state.reads.conversations(),
        workspaces: state.reads.workspaces(),
        bound: state.pull_requests.as_ref(),
        host: state.pull_request_reviews.as_ref(),
    }
}

/// The repository `target` is in, reached through the named project when it
/// places the repository or a readable Task in it works in, else through a
/// readable Task bound to the pull request.
pub(crate) async fn reach(
    ports: &ReviewPorts<'_>,
    viewer: &ScopeContext,
    target: &PullRequestTarget<'_>,
) -> Result<SourceControlRepo, PullRequestReviewError> {
    reach_through(ports.host, ports.conversations, ports.bound, viewer, target).await
}

/// Have the next read of `target` ask its host, once the viewer reaches it.
pub(crate) async fn expire_reads(
    ports: &ReviewPorts<'_>,
    viewer: &ScopeContext,
    target: &PullRequestTarget<'_>,
) -> Result<(), PullRequestReviewError> {
    let repo = reach(ports, viewer, target).await?;
    Ok(ports.host.expire_reads(&repo, target.number).await?)
}

/// [`reach`], over only the ports it reads.
async fn reach_through(
    host: &dyn PullRequestReviewSource,
    conversations: &dyn ConversationDao,
    bound: &dyn BoundPullRequestSource,
    viewer: &ScopeContext,
    target: &PullRequestTarget<'_>,
) -> Result<SourceControlRepo, PullRequestReviewError> {
    if let Some(repo) = matching(
        host.project_repositories(viewer, target.project_id).await?,
        target,
    ) {
        return Ok(repo);
    }
    if let Some(repo) = matching(
        host.task_repositories(viewer, target.project_id).await?,
        target,
    ) {
        return Ok(repo);
    }
    // Deliberately not `readable_binding`: its `bound_pull_requests` refreshes
    // every cold binding on the Task from its host, one at a time, and this
    // needs only one readable Task. `tasks_bound_to` already matched an
    // active binding on this exact pull request.
    let bound = bound
        .tasks_bound_to(
            target.host.map(str::to_string),
            target.repository,
            target.number,
        )
        .await
        .ok_or(PullRequestReviewError::Unknown)?;
    let readable: Vec<Conversation> = conversations
        .readable_by_ids(viewer, &bound.task_ids)
        .await?;
    if readable.is_empty() {
        return Err(PullRequestReviewError::Unknown);
    }
    Ok(bound.repo)
}

/// The one of `repositories` `target` names: `owner/name` in any case, on
/// the host it names when it names one.
fn matching(
    repositories: Vec<SourceControlRepo>,
    target: &PullRequestTarget<'_>,
) -> Option<SourceControlRepo> {
    repositories.into_iter().find(|repo| {
        repo.to_string().eq_ignore_ascii_case(target.repository)
            && target
                .host
                .is_none_or(|host| repo.host().eq_ignore_ascii_case(host))
    })
}

/// `pullRequests.detail`: the pull request as its host reports it, and what
/// the viewer may do to it.
pub(crate) async fn detail(
    ports: &ReviewPorts<'_>,
    viewer: &ScopeContext,
    target: &PullRequestTarget<'_>,
) -> Result<Value, PullRequestReviewError> {
    let repo = reach(ports, viewer, target).await?;
    let (definition, overview, status) = futures::join!(
        ports.host.definition(&repo),
        ports.host.overview(viewer, &repo, target.number),
        ports.host.status(viewer, &repo, target.number),
    );
    let (definition, overview) = (definition?, overview?);
    // The pull request reads without its labels, reviewers and checks rather
    // than not at all.
    let status = status.unwrap_or_else(|error| {
        tracing::warn!(?error, repository = %target.repository, number = target.number, "Pull request status read failed");
        PullRequestStatus::default()
    });
    let project_title = ports
        .workspaces
        .list_readable_including(viewer, &[target.project_id.to_string()])
        .await?
        .into_iter()
        .find(|listed| listed.workspace.id == target.project_id)
        .map(|listed| listed.workspace.name)
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| target.repository.to_string());
    Ok(detail_json(
        target,
        &definition,
        &project_title,
        &overview,
        &status,
    ))
}

fn detail_json(
    target: &PullRequestTarget<'_>,
    definition: &Definition,
    project_title: &str,
    pr: &PullRequestOverview,
    status: &PullRequestStatus,
) -> Value {
    let now = now_rfc3339();
    let created_at = pr.created_at.clone().unwrap_or_else(|| now.clone());
    let capabilities = &definition.capabilities;
    let mut detail = json!({
        "provider": definition.kind.as_str(),
        "capabilities": capabilities_json(capabilities),
        "viewerPermissions": viewer_permissions_json(capabilities, status.viewer.as_ref()),
        "projectId": target.project_id,
        "projectTitle": project_title,
        "workspaceRoot": nominal_path::nominal_root(target.project_id),
        // The reference the caller asked with, as `pullRequests.summary` does.
        "repository": target.repository,
        "number": pr.number,
        "title": non_empty_or(&pr.title, &format!("#{}", pr.number)),
        "body": pr.body,
        "url": pr.url,
        "author": pr.author_login.as_ref().map(|login| json!({
            "login": login,
            "name": null,
            "avatarUrl": pr.author_avatar_url,
        })),
        "state": pr.state,
        "isDraft": pr.is_draft,
        "mergeability": match pr.mergeable {
            Some(true) => "mergeable",
            Some(false) => "conflicting",
            None => "unknown",
        },
        "additions": pr.additions,
        "deletions": pr.deletions,
        "changedFiles": pr.changed_files,
        "headBranch": non_empty_or(&pr.head_ref, &pr.head_sha),
        "headRepositoryNameWithOwner": pr.head_repository,
        "baseBranch": non_empty_or(&pr.base_ref, &pr.base_sha),
        "updatedAt": pr.updated_at.clone().unwrap_or_else(|| created_at.clone()),
        "createdAt": created_at,
        "mergedAt": pr.merged_at,
        "closedAt": pr.closed_at,
        "reviewers": status.requested_reviewers.iter().map(actor_json).collect::<Vec<_>>(),
        "labels": status.labels.iter().map(label_json).collect::<Vec<_>>(),
        "checks": status.checks.iter().map(check_json).collect::<Vec<_>>(),
        "mergeCapabilities": {
            "merge": status.viewer.as_ref().is_some_and(|viewer| viewer.merge_commit_allowed),
            "squash": status.viewer.as_ref().is_some_and(|viewer| viewer.squash_merge_allowed),
            "rebase": status.viewer.as_ref().is_some_and(|viewer| viewer.rebase_merge_allowed),
        },
    });
    if !pr.head_sha.trim().is_empty() {
        detail["headSha"] = json!(pr.head_sha);
    }
    add_merge_state(&mut detail, status);
    if let Some(removal) = &status.merge_queue_removal {
        detail["mergeQueueRemoval"] = merge_queue_removal_json(removal);
    }
    detail
}

/// Set `value`'s `autoMergeEnabled`, `autoMergeMethod` and `mergeQueue`, each
/// left out where `status` does not report it.
///
/// A queued pull request counts as armed: T3 shows its place in the queue, and
/// the way out of it, only then.
pub(crate) fn add_merge_state(value: &mut Value, status: &PullRequestStatus) {
    if let Some(viewer) = &status.viewer {
        value["autoMergeEnabled"] =
            json!(viewer.auto_merge_method.is_some() || status.merge_queue.is_some());
        if let Some(method) = &viewer.auto_merge_method {
            value["autoMergeMethod"] = json!(method);
        }
    }
    if let Some(entry) = &status.merge_queue {
        value["mergeQueue"] = merge_queue_json(entry);
    }
}

/// T3's `PullRequestMergeQueueEntry`.
pub(crate) fn merge_queue_json(entry: &MergeQueueEntry) -> Value {
    json!({ "state": entry.state.as_str(), "position": entry.position })
}

/// T3's `PullRequestMergeQueueRemoval`.
fn merge_queue_removal_json(removal: &MergeQueueRemoval) -> Value {
    json!({
        "id": removal.id,
        "removedAt": removal.removed_at,
        "reason": removal.reason,
    })
}

/// The actions `capabilities` let the page offer at all.
fn actions(capabilities: &Capabilities) -> Vec<&'static str> {
    let mut actions = vec!["merge"];
    if capabilities.draft {
        actions.extend(["ready", "draft"]);
    }
    actions.extend(["close", "reopen"]);
    if capabilities.delete_branch {
        actions.push("delete-branch");
    }
    actions.push("update-branch");
    if capabilities.auto_merge {
        actions.extend(["enable-auto-merge", "disable-auto-merge"]);
    }
    actions
}

/// What this backend can do to the host's pull requests at all, whoever
/// asks: `crate::pull_request_writes` serves each of these. Not `revert`,
/// `approve-workflows`, stacks or viewed files, which it does not serve.
fn capabilities_json(capabilities: &Capabilities) -> Value {
    json!({
        "diff": true,
        "comment": true,
        "actions": actions(capabilities),
        "mergeMethods": ["merge", "squash", "rebase"],
        "deleteBranch": capabilities.delete_branch,
        "updateMethods": ["merge", "rebase"],
        "search": false,
        "reactions": true,
        "review": {
            "inlineComment": true,
            "rangeComment": capabilities.range_comments,
            "reply": capabilities.reply_in_thread,
            "resolve": capabilities.resolve_thread,
            "verdicts": ["comment", "approve", "request-changes"],
        },
        "reviewers": {
            "request": true,
            "listCandidates": true,
            "searchCandidates": capabilities.reviewer_search,
        },
        "edit": { "changeRequest": true, "comment": true },
        "stacks": false,
        "labels": true,
        "artifacts": capabilities.artifacts,
    })
}

/// What `viewer` may do, as upstream's `gitHubViewerPermissions` decides it,
/// within what `capabilities` offer; nothing where the read did not say.
fn viewer_permissions_json(
    capabilities: &Capabilities,
    viewer: Option<&PullRequestViewerRights>,
) -> Value {
    let Some(viewer) = viewer else {
        return json!({
            "actions": [],
            "comment": false,
            "resolve": false,
            "verdicts": [],
            "requestReviewers": false,
        });
    };
    let mut actions = Vec::new();
    if viewer.can_delete_branch {
        actions.push("delete-branch");
    }
    if viewer.can_write {
        actions.push("merge");
        if viewer.auto_merge_allowed && !viewer.can_merge_now {
            actions.push("enable-auto-merge");
        }
        // Kept where the repository has since turned auto-merge off.
        actions.push("disable-auto-merge");
    }
    if viewer.can_update {
        actions.extend(["ready", "draft", "close", "reopen"]);
    }
    if viewer.can_update_branch {
        actions.push("update-branch");
    }
    let offered = self::actions(capabilities);
    actions.retain(|action| offered.contains(action));
    let mut permissions = json!({
        "actions": actions,
        "comment": true,
        "resolve": capabilities.resolve_thread && (viewer.can_write || viewer.did_author),
        // GitHub and Forgejo refuse an author's own approval or change request.
        "verdicts": if viewer.did_author {
            json!(["comment"])
        } else {
            json!(["comment", "approve", "request-changes"])
        },
        "requestReviewers": viewer.can_write,
        "labels": viewer.can_triage,
        "editChangeRequest": viewer.can_update,
    });
    if viewer.can_update_branch {
        permissions["updateMethods"] = if viewer.rebase_update_allowed {
            json!(["merge", "rebase"])
        } else {
            json!(["merge"])
        };
    }
    permissions
}

/// The HTTP `pull-requests/diff` route: one page of the change, or of its
/// `commit`. `cursor` is the page number a previous page handed out.
pub(crate) async fn diff(
    ports: &ReviewPorts<'_>,
    viewer: &ScopeContext,
    target: &PullRequestTarget<'_>,
    commit: Option<&str>,
    cursor: Option<&str>,
) -> Result<Value, PullRequestReviewError> {
    let repo = reach(ports, viewer, target).await?;
    let page = cursor.and_then(|cursor| cursor.parse().ok()).unwrap_or(1);
    let page = match commit {
        Some(sha) => {
            ports
                .host
                .commit_patch_page(viewer, &repo, sha, page)
                .await?
        }
        None => {
            ports
                .host
                .patch_page(viewer, &repo, target.number, page)
                .await?
        }
    };
    Ok(json!({
        "patch": page.patch,
        "truncated": page.omitted_files > 0,
        "nextCursor": page.next_page.map(|page| page.to_string()),
    }))
}

/// The contract's `PullRequestArtifactsInput`, optional as
/// [`PullRequestRef`]'s fields are.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PullRequestArtifactsInput {
    #[serde(flatten)]
    pub(crate) reference: PullRequestRef,
    pub(crate) page: Option<u32>,
    pub(crate) head_sha: Option<String>,
    pub(crate) html: Option<ArtifactVersion>,
}

/// The one artifact `pullRequests.artifacts` is asked for the HTML of, at the
/// version its row listed.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ArtifactVersion {
    number: u64,
    updated_at: String,
}

/// `pullRequests.artifacts`: a page of the pull request's artifacts, or the
/// HTML of `html`, which must be on that page.
///
/// A listed HTML artifact names its version and never carries its page, which
/// is up to 2 MiB each and untrusted: T3 fetches one when it is opened.
pub(crate) async fn artifacts(
    ports: &ReviewPorts<'_>,
    viewer: &ScopeContext,
    target: &PullRequestTarget<'_>,
    page: u32,
    head_sha: Option<&str>,
    html: Option<&ArtifactVersion>,
) -> Result<Value, PullRequestReviewError> {
    let repo = reach(ports, viewer, target).await?;
    let page = ports
        .host
        .artifacts(viewer, &repo, target.number, page, head_sha)
        .await?;
    Ok(artifacts_json(page, html))
}

fn artifacts_json(page: PullRequestArtifactPage, html: Option<&ArtifactVersion>) -> Value {
    let Some(wanted) = html else {
        return json!({
            "items": page.items.iter().map(artifact_json).collect::<Vec<_>>(),
            "hasNextPage": page.has_next_page,
        });
    };
    let mut result = json!({ "items": [], "hasNextPage": page.has_next_page });
    // Changed since it was listed, or gone: no `html`, which T3 says.
    if let Some(html) = page
        .items
        .into_iter()
        .find(|item| item.number == wanted.number && item.updated_at == wanted.updated_at)
        .and_then(|item| item.html)
    {
        result["html"] = json!(html);
    }
    result
}

fn artifact_json(artifact: &PullRequestArtifact) -> Value {
    let mut item = json!({
        "number": artifact.number,
        "name": artifact.name,
        "author": artifact.author,
        "commitSha": artifact.commit_sha,
        "markdown": artifact.markdown,
    });
    if artifact.html.is_some() {
        item["htmlUpdatedAt"] = json!(artifact.updated_at);
    }
    item
}

pub(crate) fn non_empty_or(value: &str, fallback: &str) -> String {
    if value.trim().is_empty() {
        fallback.to_string()
    } else {
        value.to_string()
    }
}

pub(crate) fn rfc3339(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub(crate) fn now_rfc3339() -> String {
    rfc3339(Utc::now())
}

#[cfg(test)]
#[path = "pull_request_review_tests.rs"]
pub(crate) mod tests;
