//! The threads a trimmed shell leaves to on-demand reads: older settled ones
//! page by page, one thread's family, and the threads on one worktree.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use crate::config::AgentModelDefaults;
use crate::dao::{Conversation, ListingError, OlderSettledCount, OlderSettledQuery, SearchTerms};
use crate::nominal_path;
use crate::projection;
use crate::reads::T3Reads;
use moatless_types::access_control::ScopeContext;

/// `getThreadFamily`'s answer: the open threads in `task_id`'s tree that the
/// viewer follows, none for a thread they may not read.
///
/// Followed only, because the client lists every row it is given: an
/// unfollowed relative would sit in the sidebar while the thread is open.
pub(crate) async fn thread_family(
    reads: &T3Reads,
    defaults: &AgentModelDefaults,
    viewer: &ScopeContext,
    task_id: &str,
) -> Result<Value, ListingError> {
    let conversations = reads.conversations();
    // Before the rows, as in `shell_snapshot`.
    let sequence = conversations.listing_head().await?.position;
    let family = conversations.followed_family(viewer, task_id).await?;
    Ok(json!({
        "snapshotSequence": sequence,
        "threads": thread_rows(reads, defaults, viewer, &family).await?,
    }))
}

/// `getOlderSettledThreads`' answer: a page of `limit` rows, or for `0` the
/// counts the rows would add up to.
pub(crate) async fn older_settled_page(
    reads: &T3Reads,
    defaults: &AgentModelDefaults,
    viewer: &ScopeContext,
    query: &OlderSettledQuery,
    limit: i64,
) -> Result<Value, ListingError> {
    let conversations = reads.conversations();
    let sequence = conversations.listing_head().await?.position;
    let (threads, counts) = if limit == 0 {
        let counts = conversations.older_settled_counts(viewer, query).await?;
        (Vec::new(), counts)
    } else {
        let rows = conversations.older_settled(viewer, query, limit).await?;
        let threads = thread_rows(reads, defaults, viewer, &rows).await?;
        (threads, Vec::new())
    };
    Ok(json!({
        "snapshotSequence": sequence,
        "threads": threads,
        "counts": count_rows(&counts),
    }))
}

/// `OrchestrationV2OlderSettledCount` rows.
pub(crate) fn count_rows(counts: &[OlderSettledCount]) -> Vec<Value> {
    counts
        .iter()
        .map(|count| json!({ "projectId": count.workspace_id, "count": count.count }))
        .collect()
}

/// The rows of a search's matches that a trimmed shell cut at `before` may
/// lack: those in `matched`, then those matching by name.
///
/// Names are read apart from `matched`, which stops at the search's limit:
/// enough newer matches would leave no way to find an older thread.
pub(crate) async fn older_settled_matches(
    reads: &T3Reads,
    defaults: &AgentModelDefaults,
    viewer: &ScopeContext,
    terms: &SearchTerms,
    matched: &[String],
    before: DateTime<Utc>,
) -> Result<Vec<Value>, ListingError> {
    let conversations = reads.conversations();
    let named = OlderSettledQuery {
        before,
        after_task_id: None,
        workspace_ids: terms.workspace_ids.clone(),
        name_contains: Some(terms.query.clone()),
    };
    let named = conversations
        .older_settled(viewer, &named, terms.limit)
        .await?;
    let mut rows = conversations.list_followed_by_ids(viewer, matched).await?;
    rows.retain(|row| {
        row.closed_at.is_none()
            && !row.side_chat
            && row.settled_override.as_deref() == Some("settled")
            && row.settled_at.is_some_and(|at| at < before)
    });
    rows.sort_by_key(|row| matched.iter().position(|id| *id == row.task_id));
    let found: HashSet<String> = rows.iter().map(|row| row.task_id.clone()).collect();
    rows.extend(
        named
            .into_iter()
            .filter(|row| !found.contains(&row.task_id)),
    );
    thread_rows(reads, defaults, viewer, &rows).await
}

/// `getWorktreeThreadIds`' answer. Each worktree is one Task's, so the path
/// names the only thread that can be on it.
pub(crate) async fn worktree_thread_ids(
    reads: &T3Reads,
    viewer: &ScopeContext,
    path: &str,
) -> Result<Value, ListingError> {
    let task_id = match nominal_path::split_worktree_path(path.trim_end_matches('/')) {
        // A folder inside the worktree holds no thread: each sits at its root.
        Some((task_id, "")) => task_id,
        _ => return Ok(json!({ "threadIds": [] })),
    };
    let on_it = reads
        .conversations()
        .readable_by_id(viewer, task_id)
        .await?
        .filter(|conversation| projection::worktree_path(conversation).is_string());
    let ids: Vec<String> = on_it.into_iter().map(|row| row.task_id).collect();
    Ok(json!({ "threadIds": ids }))
}

async fn thread_rows(
    reads: &T3Reads,
    defaults: &AgentModelDefaults,
    viewer: &ScopeContext,
    conversations: &[Conversation],
) -> Result<Vec<Value>, ListingError> {
    let referenced: Vec<String> = conversations
        .iter()
        .filter_map(|conversation| conversation.workspace_id.clone())
        .collect();
    let workspaces = reads
        .workspaces()
        .list_readable_including(viewer, &referenced)
        .await?;
    Ok(projection::listed_threads_v2(
        &workspaces,
        conversations,
        defaults,
    ))
}
