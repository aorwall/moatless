//! `pullRequests.list`: the pull requests of every repository each readable
//! project places on a host serving the page, read with the viewer's
//! credentials for that host.

use std::collections::{BTreeMap, HashSet};

use futures::StreamExt;
use moatless_types::access_control::ScopeContext;
use moatless_types::source_control::{SourceControlProviderKind, SourceControlRepo};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::ports::{
    PullRequestError, PullRequestListItem, PullRequestListPage, PullRequestListQuery,
    PullRequestReviewSource,
};
use crate::pull_request_review::{PullRequestReviewError, ReviewPorts, non_empty_or};
use crate::workspace_listing::WorkspaceListing;

/// Rows per repository when the page names no limit, as upstream's server.
const DEFAULT_LIMIT: u32 = 99;
const MAX_LIMIT: u32 = 500;
/// Repositories read at once.
const CONCURRENCY: usize = 8;
/// Why `involvement` cannot be served: it names the viewer's own login on
/// the host.
const NO_OWN_LOGIN: &str = "Connect or reconnect your account on this host to list the pull requests you author or review.";

/// One project's repository, and where its listing resumes.
struct Source {
    project_id: String,
    project_title: String,
    repo: SourceControlRepo,
    cursor: Option<String>,
}

impl Source {
    /// The key its `nextCursors` entry is under: `"<host> <repository>"`.
    fn cursor_key(&self) -> String {
        cursor_key(&self.repo)
    }
}

fn cursor_key(repo: &SourceControlRepo) -> String {
    format!("{} {repo}", repo.host())
}

/// The contract's `PullRequestListInput`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PullRequestListInput {
    state: Option<String>,
    involvement: Option<String>,
    filters: Option<PullRequestListFilters>,
    project_id: Option<String>,
    project_ids: Option<Vec<String>>,
    host: Option<String>,
    limit: Option<u64>,
    /// Keyed `"<host> <repository>"`.
    cursors: Option<BTreeMap<String, String>>,
    query: Option<String>,
}

/// The contract's `PullRequestListFilters`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequestListFilters {
    draft: Option<String>,
    review: Option<String>,
    checks: Option<String>,
    labels: Option<Vec<Vec<String>>>,
    excluded_labels: Option<Vec<String>>,
    author: Option<String>,
}

/// The listing `input` asks for.
pub(crate) async fn list(
    ports: &ReviewPorts<'_>,
    viewer: &ScopeContext,
    input: &PullRequestListInput,
) -> Result<Value, PullRequestReviewError> {
    let host_named = text(input.host.as_deref()).map(|host| host.to_ascii_lowercase());
    let query = list_query(input);
    let limit = input.limit.map_or(DEFAULT_LIMIT, |limit| {
        u32::try_from(limit.clamp(1, u64::from(MAX_LIMIT))).unwrap_or(MAX_LIMIT)
    });
    let Sources {
        read: mut sources,
        mut errors,
        unresolved,
    } = sources(
        ports.workspaces,
        ports.host,
        viewer,
        &projects_named(input),
        input.cursors.as_ref(),
    )
    .await?;
    if let Some(host) = &host_named {
        sources.retain(|source| source.repo.host().eq_ignore_ascii_case(host));
    }
    let hosts = hosts(ports.host, viewer, &sources).await;
    let reads = futures::stream::iter(
        sources
            .iter()
            .map(|source| {
                let host = hosts.iter().find(|host| host.covers(&source.repo));
                read(
                    ports.host,
                    viewer,
                    &query,
                    host.and_then(|host| host.viewer_login.as_deref()),
                    limit,
                    source,
                )
            })
            .collect::<Vec<_>>(),
    )
    .buffer_unordered(CONCURRENCY)
    .collect::<Vec<_>>()
    .await;

    let mut entries = Vec::new();
    // Where a repository that was not read resumes, so it is asked for that
    // page again.
    let mut next_cursors: Map<String, Value> = unresolved
        .into_iter()
        .map(|(key, cursor)| (key, json!(cursor)))
        .collect();
    for (source, page) in reads {
        match page {
            Ok(PullRequestListPage { items, next_cursor }) => {
                let viewer_login = hosts
                    .iter()
                    .find(|host| host.covers(&source.repo))
                    .and_then(|host| host.viewer_login.as_deref());
                entries.extend(
                    items
                        .into_iter()
                        .filter_map(|item| entry(source, &item, viewer_login)),
                );
                if let Some(cursor) = next_cursor {
                    next_cursors.insert(source.cursor_key(), json!(cursor));
                }
            }
            Err(error) => {
                errors.push(source_error(
                    &source.project_id,
                    &source.project_title,
                    &error,
                ));
                if let Some(cursor) = &source.cursor {
                    next_cursors.insert(source.cursor_key(), json!(cursor));
                }
            }
        }
    }
    entries.sort_by(|a, b| b["updatedAt"].as_str().cmp(&a["updatedAt"].as_str()));
    let viewers = hosts
        .iter()
        .filter_map(|host| Some((host.name.clone(), host.viewer_login.clone()?)))
        .collect();
    Ok(result(&viewers, &hosts, entries, errors, next_cursors))
}

/// One host the listing reads, and what it knows of it.
struct Host {
    kind: SourceControlProviderKind,
    name: String,
    /// Pull requests can be searched across its repositories in one call.
    searches: bool,
    repositories: usize,
    viewer_login: Option<String>,
}

impl Host {
    fn covers(&self, repo: &SourceControlRepo) -> bool {
        self.kind == repo.provider() && self.name.eq_ignore_ascii_case(repo.host())
    }
}

/// Each host `sources` reads, in their order, with the viewer's login there.
/// A host the viewer has no login on still lists, without `involvement`.
async fn hosts(
    reviews: &dyn PullRequestReviewSource,
    viewer: &ScopeContext,
    sources: &[Source],
) -> Vec<Host> {
    let mut hosts: Vec<(Host, SourceControlRepo)> = Vec::new();
    for source in sources {
        match hosts.iter_mut().find(|(host, _)| host.covers(&source.repo)) {
            Some((host, _)) => host.repositories += 1,
            None => hosts.push((
                Host {
                    kind: source.repo.provider(),
                    name: source.repo.host().to_ascii_lowercase(),
                    searches: false,
                    repositories: 1,
                    viewer_login: None,
                },
                source.repo.clone(),
            )),
        }
    }
    futures::stream::iter(
        hosts
            .into_iter()
            .map(|(host, repo)| described(reviews, viewer, host, repo)),
    )
    .buffered(CONCURRENCY)
    .collect()
    .await
}

/// `host` with what its driver offers and the viewer's login there, read
/// through `repo`. Named, as [`read`] is.
async fn described(
    reviews: &dyn PullRequestReviewSource,
    viewer: &ScopeContext,
    mut host: Host,
    repo: SourceControlRepo,
) -> Host {
    let (definition, login) = futures::join!(
        reviews.definition(&repo),
        reviews.viewer_login(viewer, &repo)
    );
    host.searches = definition.is_ok_and(|definition| definition.capabilities.search);
    host.viewer_login = login
        .inspect_err(|error| tracing::warn!(?error, host = %host.name, "Viewer login read failed"))
        .ok()
        .flatten()
        .filter(|login| !login.trim().is_empty());
    host
}

/// One repository's page. A named function rather than a closure, so the
/// future's borrows are not inferred per call (`FnOnce` is not general enough).
async fn read<'a>(
    host: &dyn PullRequestReviewSource,
    viewer: &ScopeContext,
    query: &PullRequestListQuery,
    viewer_login: Option<&str>,
    limit: u32,
    source: &'a Source,
) -> (&'a Source, Result<PullRequestListPage, PullRequestError>) {
    if query.involvement.is_some() && viewer_login.is_none() {
        let refusal = PullRequestError::Unavailable(NO_OWN_LOGIN.to_string());
        return (source, Err(refusal));
    }
    let query = PullRequestListQuery {
        viewer_login: viewer_login.map(str::to_string),
        ..query.clone()
    };
    let page = host
        .list(
            viewer,
            &source.repo,
            &query,
            limit,
            source.cursor.as_deref(),
        )
        .await;
    (source, page)
}

/// The `projectIds` and `projectId` the listing is narrowed to; empty for
/// every readable project.
fn projects_named(input: &PullRequestListInput) -> Vec<String> {
    let mut named = input.project_ids.clone().unwrap_or_default();
    named.extend(text(input.project_id.as_deref()));
    named
}

/// What a listing reads.
struct Sources {
    read: Vec<Source>,
    /// An `errors` entry for each project whose placed repositories could not
    /// be resolved.
    errors: Vec<Value>,
    /// A continuation's cursors for repositories no project was seen to name,
    /// while some project's repositories could not all be resolved.
    unresolved: BTreeMap<String, String>,
}

/// The repositories to read — each project's placed ones, then those its
/// readable Tasks work in, as [`crate::pull_request_review::reach`] opens —
/// each under the first project naming it. A continuation reads only the
/// repositories it names.
async fn sources(
    workspaces: &dyn WorkspaceListing,
    host: &dyn PullRequestReviewSource,
    viewer: &ScopeContext,
    named: &[String],
    cursors: Option<&BTreeMap<String, String>>,
) -> Result<Sources, PullRequestReviewError> {
    let projects: Vec<(String, String)> = workspaces
        .list_readable_including(viewer, &[])
        .await?
        .into_iter()
        .filter(|listed| listed.readable)
        .filter(|listed| named.is_empty() || named.contains(&listed.workspace.id))
        .map(|listed| {
            let title = listed.workspace.name.trim().to_string();
            (listed.workspace.id, title)
        })
        .collect();
    // `buffered` keeps the projects' order, so the first project naming a
    // repository is the one that lists it.
    let resolved = futures::stream::iter(projects.into_iter().map(|(project_id, title)| async {
        let mut complete = true;
        let repositories = match host.project_repositories(viewer, &project_id).await {
            // A failed Task lookup costs only the Tasks' repositories, never
            // the placed ones.
            Ok(mut repositories) => match host.task_repositories(viewer, &project_id).await {
                Ok(worked_in) => {
                    repositories.extend(worked_in);
                    Ok(repositories)
                }
                Err(error) => {
                    tracing::warn!(?error, project_id, "Task repositories read failed");
                    complete = false;
                    Ok(repositories)
                }
            },
            Err(error) => Err(error),
        };
        (project_id, title, repositories, complete)
    }))
    .buffered(CONCURRENCY)
    .collect::<Vec<_>>()
    .await;

    let mut seen = HashSet::new();
    let mut sources = Vec::new();
    let mut errors = Vec::new();
    let mut all_resolved = true;
    let mut unresolved = cursors.cloned().unwrap_or_default();
    for (project_id, title, repositories, complete) in resolved {
        all_resolved &= complete && repositories.is_ok();
        let repositories = match repositories {
            Ok(repositories) => repositories,
            Err(error) => {
                errors.push(source_error(&project_id, &title, &error));
                continue;
            }
        };
        for repo in repositories {
            let key = cursor_key(&repo);
            if !seen.insert(key.to_ascii_lowercase()) {
                continue;
            }
            let cursor = match cursors {
                Some(_) => match unresolved.remove(&key) {
                    Some(cursor) => Some(cursor),
                    None => continue,
                },
                None => None,
            };
            sources.push(Source {
                project_title: if title.is_empty() {
                    repo.to_string()
                } else {
                    title.clone()
                },
                project_id: project_id.clone(),
                repo,
                cursor,
            });
        }
    }
    if all_resolved {
        unresolved.clear();
    }
    Ok(Sources {
        read: sources,
        errors,
        unresolved,
    })
}

fn list_query(input: &PullRequestListInput) -> PullRequestListQuery {
    let filters = input.filters.as_ref();
    let filter = |field: fn(&PullRequestListFilters) -> Option<&str>| text(filters.and_then(field));
    PullRequestListQuery {
        state: text(input.state.as_deref()).unwrap_or_else(|| "open".to_string()),
        involvement: text(input.involvement.as_deref()),
        viewer_login: None,
        text: text(input.query.as_deref()),
        draft: filter(|filters| filters.draft.as_deref()),
        review: filter(|filters| filters.review.as_deref()),
        checks: filter(|filters| filters.checks.as_deref()),
        labels: filters
            .and_then(|filters| filters.labels.clone())
            .unwrap_or_default(),
        excluded_labels: filters
            .and_then(|filters| filters.excluded_labels.clone())
            .unwrap_or_default(),
        author: filter(|filters| filters.author.as_deref()),
    }
}

/// `item` as a `PullRequestListEntry`, or `None` when the host left out a
/// field the contract requires.
fn entry(source: &Source, item: &PullRequestListItem, viewer: Option<&str>) -> Option<Value> {
    if item.number == 0 || item.url.trim().is_empty() || item.created_at.trim().is_empty() {
        return None;
    }
    let author = item.author_login.as_deref();
    let viewer_review_requested = viewer.is_some_and(|viewer| {
        author != Some(viewer)
            && item
                .requested_reviewers
                .iter()
                .any(|login| login.eq_ignore_ascii_case(viewer))
    });
    let mut entry = json!({
        "provider": source.repo.provider().as_str(),
        "host": source.repo.host(),
        "projectId": source.project_id,
        "projectTitle": source.project_title,
        "repository": source.repo.to_string(),
        "number": item.number,
        "title": non_empty_or(&item.title, &format!("#{}", item.number)),
        "url": item.url,
        "author": author.map(|login| json!({
            "login": login,
            "name": null,
            "avatarUrl": item.author_avatar_url,
            "isBot": item.author_is_bot,
        })),
        "headBranch": non_empty_or(&item.head_ref, "unknown"),
        "baseBranch": non_empty_or(&item.base_ref, "unknown"),
        "state": item.state,
        "isDraft": item.is_draft,
        "mergeability": item.mergeability,
        "additions": item.additions,
        "deletions": item.deletions,
        "createdAt": item.created_at,
        "updatedAt": non_empty_or(&item.updated_at, &item.created_at),
        "viewerReviewRequested": viewer_review_requested,
        "labels": item.labels.iter().map(|(name, color)| json!({
            "name": name,
            "color": color,
        })).collect::<Vec<_>>(),
    });
    if let Some(decision) = &item.review_decision {
        entry["reviewDecision"] = json!(decision);
    }
    if let Some(checks) = &item.checks_state {
        entry["checksState"] = json!(checks);
    }
    Some(entry)
}

fn result(
    viewers: &BTreeMap<String, String>,
    hosts: &[Host],
    entries: Vec<Value>,
    errors: Vec<Value>,
    next_cursors: Map<String, Value>,
) -> Value {
    let providers: Vec<Value> = hosts
        .iter()
        .map(|host| {
            json!({
                "host": host.name,
                "kind": host.kind.as_str(),
                "searchesOnHost": host.searches,
                "actions": [],
                "projectCount": host.repositories,
                "configured": true,
                "detail": null,
            })
        })
        .collect();
    json!({
        "viewers": viewers,
        "providers": providers,
        "entries": entries,
        "errors": errors,
        "truncated": !next_cursors.is_empty(),
        "nextCursors": next_cursors,
    })
}

/// An `errors` entry for a project whose pull requests could not be read.
fn source_error(project_id: &str, project_title: &str, error: &PullRequestError) -> Value {
    let message = match error {
        PullRequestError::Unavailable(message) => message.clone(),
        PullRequestError::NotFound => "The repository was not found.".to_string(),
        PullRequestError::Failed(cause) => {
            tracing::error!(%cause, project_id, "Pull request listing failed");
            "The repository's pull requests could not be read.".to_string()
        }
    };
    json!({
        "projectId": project_id,
        "projectTitle": project_title,
        "message": message,
    })
}

/// `value` trimmed, or `None` when that leaves nothing.
fn text(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
#[path = "pull_request_list_tests.rs"]
pub(crate) mod tests;
