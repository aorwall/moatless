//! Methods that read or command the thread listing.

use crate::authentication::viewer_scope;
use crate::dao::ArchiveCursor;
use crate::dao::ConversationBrowse;
use crate::dao::OlderSettledQuery;
use crate::dao::SearchTerms;
use crate::native_child::native_child_work;
use crate::oauth::Scope;
use crate::older_threads::older_settled_matches;
use crate::older_threads::older_settled_page;
use crate::older_threads::thread_family;
use crate::older_threads::worktree_thread_ids;
use crate::projection;
use crate::rpc::envelope::failure_exit;
use crate::rpc::envelope::success_exit;
use crate::rpc::envelope::typed_failure_exit;
use crate::rpc::errors::shell_failure_exit;
use crate::rpc::session::SEARCH_THREADS_LIMIT;
use crate::rpc::session::SEARCH_THREADS_MIN_QUERY;
use crate::rpc::table::MethodTable;
use crate::rpc::table::Request;
use crate::snapshots::archived_shell_page;
use crate::snapshots::browse_snapshot;
use crate::snapshots::thread_shell;
use chrono::DateTime;
use chrono::Utc;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use tracing::error;
use tracing::warn;

/// The thread listing's reads.
pub(super) fn orchestration_methods() -> MethodTable {
    MethodTable::new()
        .detached(
            "orchestration.getArchivedShellSnapshot",
            Scope::OrchestrationRead,
            orchestration_get_archived_shell_snapshot,
        )
        .detached(
            "orchestration.getNativeChildWork",
            Scope::OrchestrationRead,
            orchestration_get_native_child_work,
        )
        .detached(
            "orchestration.getOlderSettledThreads",
            Scope::OrchestrationRead,
            orchestration_get_older_settled_threads,
        )
        .detached(
            "orchestration.getThreadFamily",
            Scope::OrchestrationRead,
            orchestration_get_thread_family,
        )
        .detached(
            "orchestration.getWorktreeThreadIds",
            Scope::OrchestrationRead,
            orchestration_get_worktree_thread_ids,
        )
        .detached(
            "orchestration.searchThreads",
            Scope::OrchestrationRead,
            orchestration_search_threads,
        )
        .detached("threads.browse", Scope::OrchestrationRead, threads_browse)
        .detached(
            "threads.getShell",
            Scope::OrchestrationRead,
            threads_get_shell,
        )
}

/// The contract's `OrchestrationV2SearchThreadsInput`. `environmentLabel` is
/// left unread: the client already matches its own name for this server.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct OrchestrationSearchThreadsInput {
    query: Option<String>,
    limit: Option<i64>,
    older_settled_before: Option<DateTime<Utc>>,
    project_ids: Option<Vec<String>>,
    #[serde(default)]
    titles_only: bool,
}

/// The contract's `OrchestrationV2GetThreadFamilyInput`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GetThreadFamilyInput {
    thread_id: String,
    #[serde(default)]
    compact_shell: bool,
    #[serde(default)]
    compact_ids: bool,
}

/// The contract's `OrchestrationV2GetWorktreeThreadIdsInput`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GetWorktreeThreadIdsInput {
    worktree_path: String,
}

/// The contract's `OrchestrationV2OlderSettledCursor`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct OlderSettledCursorInput {
    settled_at: DateTime<Utc>,
    thread_id: Option<String>,
}

/// The contract's `OrchestrationV2GetOlderSettledThreadsInput`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GetOlderSettledThreadsInput {
    before: OlderSettledCursorInput,
    project_ids: Option<Vec<String>>,
    limit: i64,
    #[serde(default)]
    compact_shell: bool,
    #[serde(default)]
    compact_ids: bool,
}

/// The most rows the contract lets one page of older settled threads ask for.
const OLDER_SETTLED_PAGE_LIMIT: i64 = 50;

/// The contract's `orchestration.getArchivedShellSnapshot` input.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct OrchestrationGetArchivedShellSnapshotInput {
    before: Option<String>,
    #[serde(default)]
    compact_shell: bool,
    #[serde(default)]
    compact_ids: bool,
}

/// The contract's `ThreadShellGetInput`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ThreadShellGetInput {
    thread_id: String,
}

/// The contract's `ThreadBrowseInput`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ThreadBrowseInput {
    owner_user_id: Option<String>,
    tag: Option<String>,
    include_closed: Option<bool>,
}

pub(super) async fn orchestration_search_threads(
    request: Request<OrchestrationSearchThreadsInput>,
) -> Vec<Value> {
    let Request {
        id,
        payload,
        state,
        identity,
        ..
    } = request;
    let query = payload.query.as_deref().map_or("", str::trim);
    // See [`SEARCH_THREADS_MIN_QUERY`]. Answering an empty list is the honest
    // response to "match anything", and it costs nothing.
    if query.chars().count() < SEARCH_THREADS_MIN_QUERY {
        return vec![success_exit(&id, json!({ "matches": [] }))];
    }
    let limit = payload
        .limit
        .filter(|limit| *limit > 0)
        .map_or(SEARCH_THREADS_LIMIT, |limit| {
            limit.min(SEARCH_THREADS_LIMIT)
        });
    let viewer = viewer_scope(&identity);
    let terms = SearchTerms {
        query: query.to_owned(),
        limit,
        workspace_ids: payload.project_ids,
        names_only: payload.titles_only,
    };
    let conversations = state.reads.conversations();
    let found = async {
        // Before the rows, as in `shell_snapshot`.
        let sequence = match payload.older_settled_before {
            Some(_) => Some(conversations.listing_head().await?.position),
            None => None,
        };
        let matches = conversations.search_conversations(&viewer, &terms).await?;
        Ok((sequence, matches))
    };
    let (sequence, matches) = match found.await {
        Ok(found) => found,
        Err(error) => {
            // A timeout is the search's own bound shedding a slow term, counted
            // by `moatless_task_search_timeouts_total`; at ERROR one typeahead
            // session trips the error-burst alert.
            if moatless_core::db::is_statement_timeout(&error) {
                warn!(%error, user_id = %identity.user_id, "T3 UI thread search cancelled by its statement timeout");
            } else {
                error!(%error, user_id = %identity.user_id, "T3 UI thread search failed");
            }
            return vec![typed_failure_exit(
                &id,
                json!({
                    "_tag": "OrchestrationSearchThreadsError",
                    "message": "Failed to search conversations.",
                }),
            )];
        }
    };
    let mut answer = json!({ "matches": projection::thread_matches(&matches, query) });
    if let Some(before) = payload.older_settled_before {
        let ids: Vec<String> = matches.into_iter().map(|matched| matched.task_id).collect();
        let defaults = &state.model_defaults;
        let older = older_settled_matches(&state.reads, defaults, &viewer, &terms, &ids, before);
        match older.await {
            Ok(threads) => {
                answer["snapshotSequence"] = json!(sequence);
                answer["threads"] = json!(threads);
            }
            // The matches still stand: only the older ones go unlisted.
            Err(error) => {
                warn!(%error, user_id = %identity.user_id, "T3 UI thread search could not read its older settled matches");
            }
        }
    }
    vec![success_exit(&id, answer)]
}

pub(super) async fn orchestration_get_thread_family(
    request: Request<GetThreadFamilyInput>,
) -> Vec<Value> {
    let Request {
        id,
        payload,
        state,
        identity,
        ..
    } = request;
    let viewer = viewer_scope(&identity);
    let family = thread_family(
        &state.reads,
        &state.model_defaults,
        &viewer,
        &payload.thread_id,
    );
    match family.await {
        Ok(mut family) => {
            let wire = projection::ShellWire {
                compact: payload.compact_shell,
                intern_ids: payload.compact_ids,
            };
            wire.thread_family(&mut family);
            vec![success_exit(&id, family)]
        }
        Err(error) => vec![shell_failure_exit(&id, &error, &identity)],
    }
}

pub(super) async fn orchestration_get_worktree_thread_ids(
    request: Request<GetWorktreeThreadIdsInput>,
) -> Vec<Value> {
    let Request {
        id,
        payload,
        state,
        identity,
        ..
    } = request;
    let viewer = viewer_scope(&identity);
    match worktree_thread_ids(&state.reads, &viewer, &payload.worktree_path).await {
        Ok(ids) => vec![success_exit(&id, ids)],
        Err(error) => vec![shell_failure_exit(&id, &error, &identity)],
    }
}

pub(super) async fn orchestration_get_older_settled_threads(
    request: Request<GetOlderSettledThreadsInput>,
) -> Vec<Value> {
    let Request {
        id,
        payload,
        state,
        identity,
        ..
    } = request;
    let query = OlderSettledQuery {
        before: payload.before.settled_at,
        after_task_id: payload.before.thread_id,
        workspace_ids: payload.project_ids,
        name_contains: None,
    };
    let limit = payload.limit.clamp(0, OLDER_SETTLED_PAGE_LIMIT);
    let viewer = viewer_scope(&identity);
    match older_settled_page(&state.reads, &state.model_defaults, &viewer, &query, limit).await {
        Ok(mut page) => {
            let wire = projection::ShellWire {
                compact: payload.compact_shell,
                intern_ids: payload.compact_ids,
            };
            wire.older_settled(&mut page);
            vec![success_exit(&id, page)]
        }
        Err(error) => vec![shell_failure_exit(&id, &error, &identity)],
    }
}

/// `threadId` names a provider-native subagent: see [`native_child_work`].
pub(super) async fn orchestration_get_native_child_work(
    request: Request<ThreadShellGetInput>,
) -> Vec<Value> {
    let Request {
        id,
        payload: ThreadShellGetInput { thread_id },
        state,
        identity,
        ..
    } = request;
    match native_child_work(&state.reads, &viewer_scope(&identity), &thread_id).await {
        Ok(work) => vec![success_exit(&id, work)],
        Err(error) => {
            error!(%error, %thread_id, "T3 UI could not read a subagent's work");
            vec![typed_failure_exit(
                &id,
                json!({
                    "_tag": "OrchestrationV2GetNativeChildWorkError",
                    "threadId": thread_id,
                }),
            )]
        }
    }
}

/// `before` is optional: a client that sends none gets the newest page.
pub(super) async fn orchestration_get_archived_shell_snapshot(
    request: Request<OrchestrationGetArchivedShellSnapshotInput>,
) -> Vec<Value> {
    let Request {
        id,
        payload,
        state,
        identity,
        ..
    } = request;
    let viewer = viewer_scope(&identity);
    let before = match payload.before.as_deref() {
        None => None,
        Some(text) => match ArchiveCursor::decode(text) {
            Some(cursor) => Some(cursor),
            None => {
                return vec![failure_exit(
                    &id,
                    "orchestration.getArchivedShellSnapshot: `before` is not a cursor it returned",
                )];
            }
        },
    };
    match archived_shell_page(&state.reads, &state.model_defaults, &viewer, before).await {
        Ok(mut snapshot) => {
            let wire = projection::ShellWire {
                compact: payload.compact_shell,
                intern_ids: payload.compact_ids,
            };
            wire.archived_snapshot(&mut snapshot);
            vec![success_exit(&id, snapshot)]
        }
        Err(error) => vec![shell_failure_exit(&id, &error, &identity)],
    }
}

/// The listings' complement: one row, by id, for a conversation the client is
/// holding and no listing named.
///
/// `null` answers every way it can be absent: the client is already on that
/// page, and a failure would take a rendered transcript off screen to report a
/// missing title.
pub(super) async fn threads_get_shell(request: Request<ThreadShellGetInput>) -> Vec<Value> {
    let Request {
        id,
        payload: ThreadShellGetInput { thread_id: task_id },
        state,
        identity,
        ..
    } = request;
    match thread_shell(
        &state.reads,
        &state.model_defaults,
        &viewer_scope(&identity),
        &task_id,
    )
    .await
    {
        Ok(thread) => vec![success_exit(
            &id,
            json!({ "thread": thread.unwrap_or(Value::Null) }),
        )],
        Err(error) => vec![shell_failure_exit(&id, &error.into(), &identity)],
    }
}

/// The listing rows a filter names, for conversations outside the viewer's own
/// listing.
///
/// Refused when the filter is empty, not when the viewer isn't an
/// administrator: `list_browsable` applies the read rule to everyone alike, and
/// unnarrowed that read is every Task an administrator may read.
pub(super) async fn threads_browse(request: Request<ThreadBrowseInput>) -> Vec<Value> {
    let Request {
        id,
        payload,
        state,
        identity,
        ..
    } = request;
    let viewer = viewer_scope(&identity);
    let Some(filter) = ConversationBrowse::new(
        payload.owner_user_id,
        payload.tag,
        payload.include_closed.unwrap_or(false),
    ) else {
        warn!(
            user_id = %viewer.user_id,
            "T3 UI thread browse refused; it names neither an owner nor a tag"
        );
        return vec![failure_exit(
            &id,
            "threads.browse requires an ownerUserId or a tag",
        )];
    };
    match browse_snapshot(&state.reads, &state.model_defaults, &viewer, &filter).await {
        Ok(threads) => vec![success_exit(&id, threads)],
        Err(error) => vec![shell_failure_exit(&id, &error, &identity)],
    }
}
