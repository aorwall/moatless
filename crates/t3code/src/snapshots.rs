use crate::config::AgentModelDefaults;
use crate::dao::ArchiveCursor;
use crate::dao::Conversation;
use crate::dao::ConversationBrowse;
use crate::dao::ConversationDao;
use crate::dao::ListingError;
use crate::lineage;
use crate::older_threads;
use crate::ports::TaskRelationSource;
use crate::projection;
use crate::projection::ThreadBaseline;
use crate::reads::T3Reads;
use crate::state::Deployment;
use crate::transcript::Transcript;
use moatless_core::change_feed::conversation::ConversationHead;
use moatless_core::change_feed::listing::EnvironmentIdentity;
use moatless_types::access_control::ScopeContext;
use moatless_types::task::TaskRelationType;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use tracing::warn;

/// What a shell client leaves for later, so every listing its subscription is
/// sent leaves out the same rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShellOmissions {
    /// `omitOlderSettled`: older settled threads arrive as counts, and
    /// `getOlderSettledThreads` pages the rows.
    ///
    /// `omitIdleSubagents` has no counterpart here: the sidebar lists a
    /// followed child Task beside its parent, so an idle one it left out would
    /// be gone from the list until its parent was opened.
    pub older_settled: bool,
}

/// Assemble the shell listing one viewer sees.
///
/// Conversations are followed, readable, and open; a conversation whose
/// workspace is missing from the viewer's readable set is silently dropped.
/// `archivedThreads` is always empty: the archive is its own paged listing.
pub async fn shell_snapshot(
    reads: &T3Reads,
    model_defaults: &AgentModelDefaults,
    viewer: &ScopeContext,
    omit: ShellOmissions,
) -> Result<ShellSnapshot, ListingError> {
    let conversations = reads.conversations();
    let workspaces = reads.workspaces();
    // Read position before rows: reading after risks the client discarding a
    // live change as stale. Read first, worst case is one change delivered twice.
    let head = conversations.listing_head().await?;
    let sequence = head.position;
    let (conversations, older) = if omit.older_settled {
        let (rows, older) = conversations
            .list_followed_without_older_settled(viewer)
            .await?;
        (rows, Some(older))
    } else {
        (conversations.list_followed(viewer).await?, None)
    };
    let referenced_workspace_ids: Vec<String> = conversations
        .iter()
        .filter_map(|conversation| conversation.workspace_id.clone())
        .collect();
    let workspaces = workspaces
        .list_readable_including(viewer, &referenced_workspace_ids)
        .await?;
    let mut value =
        projection::shell_snapshot_v2(&workspaces, &conversations, &[], model_defaults, sequence);
    if let Some(older) = &older {
        value["olderSettled"] = json!({
            "before": projection::instant(older.before),
            "asOfSequence": sequence,
            "counts": older_threads::count_rows(&older.counts),
        });
    }
    Ok(ShellSnapshot {
        value,
        sequence,
        identity: head.identity,
        omitted: older.map_or_default(|older| older.omitted),
    })
}

/// One conversation this viewer may read, with the project a client would file
/// it under — or nothing.
///
/// `Ok(None)` collapses every way it can be absent into one answer;
/// distinguishing them would disclose which.
pub(crate) async fn readable_under_a_project(
    reads: &T3Reads,
    viewer: &ScopeContext,
    task_id: &str,
) -> Result<Option<(Conversation, String)>, sqlx::Error> {
    let Some(conversation) = reads
        .conversations()
        .readable_by_id(viewer, task_id)
        .await?
    else {
        return Ok(None);
    };
    let referenced: Vec<String> = conversation.workspace_id.clone().into_iter().collect();
    let workspaces = reads
        .workspaces()
        .list_readable_including(viewer, &referenced)
        .await?;
    let project_id = conversation
        .workspace_id
        .as_deref()
        .filter(|id| workspaces.iter().any(|listed| listed.workspace.id == *id))
        .map(str::to_string);
    let Some(project_id) = project_id else {
        // Mirrors the shell's drop of the same conversation, with the same warning.
        warn!(
            task_id = %conversation.task_id,
            workspace_id = ?conversation.workspace_id,
            "Conversation has no listable workspace; not opening it in the T3 UI"
        );
        return Ok(None);
    };
    Ok(Some((conversation, project_id)))
}

/// One conversation's listing row, by id.
///
/// Resolved by access, not Follow, like [`thread_detail_v2`]: the two are the
/// same conversation at two levels of detail, so they must open together.
pub async fn thread_shell(
    reads: &T3Reads,
    defaults: &AgentModelDefaults,
    viewer: &ScopeContext,
    task_id: &str,
) -> Result<Option<Value>, sqlx::Error> {
    Ok(readable_under_a_project(reads, viewer, task_id)
        .await?
        .map(|(conversation, project_id)| {
            projection::thread_shell_v2(
                &conversation,
                &project_id,
                defaults,
                &projection::Lineage::listed(&conversation, &Default::default()),
            )
        }))
}

/// [`thread_detail_v2`]'s snapshot alone, as the thread bootstrap answers it.
pub async fn thread_snapshot(
    reads: &T3Reads,
    deployment: &Deployment<'_>,
    relations: &dyn TaskRelationSource,
    viewer: &ScopeContext,
    task_id: &str,
) -> Result<Option<Value>, sqlx::Error> {
    Ok(
        thread_detail_v2(reads, deployment, relations, viewer, task_id)
            .await?
            .map(|detail| detail.snapshot),
    )
}

/// One conversation as an `OrchestrationV2ThreadDetailSnapshot`, with the
/// position it was built at.
///
/// The whole transcript window, never a bounded page: `hasMoreHistory` is
/// always `false`. [`ThreadDetailV2::take_shaped`] cuts the window.
pub(crate) async fn thread_detail_v2(
    reads: &T3Reads,
    deployment: &Deployment<'_>,
    relations: &dyn TaskRelationSource,
    viewer: &ScopeContext,
    task_id: &str,
) -> Result<Option<ThreadDetailV2>, sqlx::Error> {
    let lineage = lineage::resolve(reads, relations, viewer, task_id).await;
    thread_detail_v2_under(reads, deployment, relations, viewer, task_id, lineage).await
}

/// [`thread_detail_v2`] with the thread's lineage already resolved, which never
/// changes for a thread once it exists.
pub(crate) async fn thread_detail_v2_under(
    reads: &T3Reads,
    deployment: &Deployment<'_>,
    relations: &dyn TaskRelationSource,
    viewer: &ScopeContext,
    task_id: &str,
    lineage: projection::Lineage,
) -> Result<Option<ThreadDetailV2>, sqlx::Error> {
    let conversations = reads.conversations();
    let head = conversations.conversation_head(task_id).await?;
    let Some((conversation, project_id)) = readable_under_a_project(reads, viewer, task_id).await?
    else {
        return Ok(None);
    };
    let transcript = conversations.transcript(task_id).await?;
    let delegated = delegated_tasks(conversations, relations, viewer, task_id).await;
    let projection = projection::thread_projection(
        &conversation,
        &project_id,
        deployment.model_defaults,
        &transcript,
        &projection::OriginContext {
            frontend_url: deployment.frontend_url,
            source_task_names: &source_task_names(conversations, viewer, &transcript).await,
        },
        &lineage,
        &delegated,
    );
    Ok(Some(ThreadDetailV2 {
        snapshot: json!({
            "snapshotSequence": snapshot_sequence(head),
            "projection": projection,
            "historyCursor": Value::Null,
            "hasMoreHistory": false
        }),
        head,
        lineage,
        truncated: transcript.truncated,
    }))
}

/// [`thread_detail_v2`]'s answer.
pub(crate) struct ThreadDetailV2 {
    /// The `OrchestrationV2ThreadDetailSnapshot`: `snapshotSequence`,
    /// `projection` and the history keys.
    pub(crate) snapshot: Value,
    pub(crate) head: ConversationHead,
    pub(crate) lineage: projection::Lineage,
    /// See [`Transcript::truncated`].
    pub(crate) truncated: bool,
}

/// Raised when this projection numbers or names a thread's records otherwise
/// than the last did.
///
/// A client holding the old records would misplace events made for the new
/// ones; with another sequence at the same head it is sent a snapshot instead.
const PROJECTION_REVISION: i64 = 1;

/// The sequence a client that holds a thread as it was at `head` reports.
pub(crate) fn snapshot_sequence(head: ConversationHead) -> i64 {
    head.sequence() + PROJECTION_REVISION
}

/// How a client asked one V2 thread snapshot to be cut and compacted.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SnapshotShape {
    /// Cut to the newest window, with the history keys saying where the
    /// older rows resume.
    pub(crate) bounded: bool,
    /// Let a bounded window that starts inside a turn lead with its prompt.
    pub(crate) history_gap: bool,
    pub(crate) compactions: projection::Compactions,
}

impl ThreadDetailV2 {
    /// `fields` with this snapshot's `snapshotSequence` and `projection`
    /// added, shaped as `shape` asks.
    ///
    /// Takes the projection, so it is called once per detail: unbounded, the
    /// history keys stay off, which a client reads as a whole projection.
    pub(crate) fn take_shaped(&mut self, fields: Value, shape: SnapshotShape) -> Value {
        self.take_shaped_for(fields, shape, None)
    }

    /// [`Self::take_shaped`] for a subscriber, narrowing `held` to the window
    /// the snapshot was cut to.
    pub(crate) fn take_shaped_for(
        &mut self,
        mut fields: Value,
        shape: SnapshotShape,
        held: Option<&mut ThreadBaseline>,
    ) -> Value {
        let sequence = self.snapshot["snapshotSequence"].take();
        let mut projection = self.snapshot["projection"].take();
        if shape.bounded {
            let window = projection::bound_projection(
                &mut projection,
                sequence.as_u64().unwrap_or(0),
                shape.history_gap,
            );
            fields["historyCursor"] = json!(window.history_cursor);
            fields["hasMoreHistory"] = json!(window.has_more_history);
            fields["latestLocalTurnOrdinal"] = json!(window.latest_local_turn_ordinal);
            // Absent rather than null: the contract's key is optional only.
            if let Some(cursor) = window.history_gap_cursor {
                fields["historyGapCursor"] = json!(cursor);
            }
            if let Some(held) = held {
                held.bounded_to(&projection);
            }
        }
        fields["snapshotSequence"] = sequence;
        fields["projection"] = projection;
        projection::compact_snapshot(&mut fields, shape.compactions);
        fields
    }
}

/// The Tasks `task_id` delegated to (its `created_by` children) that this
/// viewer may read, in no particular order.
///
/// Like [`source_task_names`], a failure costs the reader only the subagents:
/// it is logged and answered with none.
async fn delegated_tasks(
    conversations: &dyn ConversationDao,
    relations: &dyn TaskRelationSource,
    viewer: &ScopeContext,
    task_id: &str,
) -> Vec<Conversation> {
    let children = match relations.children(task_id).await {
        Ok(children) => children,
        Err(error) => {
            warn!(%error, task_id, "T3 UI could not read a thread's child tasks; showing no subagents");
            return Vec::new();
        }
    };
    let ids: Vec<String> = children
        .into_iter()
        .filter(|child| child.relation == TaskRelationType::CreatedBy)
        .map(|child| child.task_id)
        .collect();
    match conversations.readable_by_ids(viewer, &ids).await {
        Ok(rows) => rows,
        Err(error) => {
            warn!(%error, task_id, "T3 UI could not read a thread's child tasks; showing no subagents");
            Vec::new()
        }
    }
}

/// The names of the Tasks a window's Messages came from, by task id.
///
/// A failure here must not cost the reader the conversation: logged, and
/// answered with an empty map instead of propagated.
pub(crate) async fn source_task_names(
    conversations: &dyn ConversationDao,
    viewer: &ScopeContext,
    window: &Transcript,
) -> std::collections::HashMap<String, String> {
    let mut ids: Vec<String> = window
        .messages
        .iter()
        .flat_map(|message| [&message.source_task_id, &message.sender_task_id])
        .chain(
            window
                .turn_outcomes
                .iter()
                .map(|outcome| &outcome.stopped_by_task_id),
        )
        .flatten()
        .cloned()
        .collect();
    if ids.is_empty() {
        return std::collections::HashMap::new();
    }
    ids.sort();
    ids.dedup();
    match conversations.source_task_names(viewer, &ids).await {
        Ok(names) => names,
        Err(error) => {
            warn!(%error, "T3 UI could not resolve the names of source tasks; origins go unlabelled");
            std::collections::HashMap::new()
        }
    }
}

/// A shell listing, the position it was read at, and the database it was read
/// from. Bundled together so a caller can't split them and read the position in
/// the wrong order relative to the listing.
pub struct ShellSnapshot {
    pub value: Value,
    pub sequence: i64,
    pub identity: EnvironmentIdentity,
    /// The threads left out for the client to page in.
    omitted: Vec<String>,
}

/// The workspace root a file request addresses.
///
/// Refused, not defaulted: any substitute for a missing `cwd` would name
/// somebody else's conversation.
pub(crate) fn workspace_cwd(cwd: Option<&str>) -> Option<String> {
    cwd.map(str::trim)
        .filter(|cwd| !cwd.is_empty())
        .map(str::to_owned)
}

/// The position a client says it already holds, as a `deserialize_with` for
/// an `afterSequence` field.
///
/// Invalid input reads as absent, not a position: rebuilding the client is
/// safe, resuming from an unallocated number is not.
pub(crate) fn after_sequence<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<i64>, D::Error> {
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(value
        .as_ref()
        .and_then(Value::as_i64)
        .filter(|sequence| *sequence >= 0))
}

impl ShellSnapshot {
    /// The conversation ids this listing puts in front of the viewer.
    ///
    /// Read from the projected listing, not the source rows: a row dropped
    /// during projection was never sent, so a feed off the rows would try to
    /// remove one the client never held.
    pub fn thread_ids(&self) -> Vec<String> {
        self.ids("threads", "id")
    }

    /// The threads the client may come to hold through this listing: those in
    /// it, and those it left to be paged in, which a removal must reach too.
    pub fn held_ids(&self) -> Vec<String> {
        let mut held = self.thread_ids();
        held.extend(self.omitted.iter().cloned());
        held
    }

    /// The project ids this listing puts in front of the viewer.
    pub fn project_ids(&self) -> Vec<String> {
        self.ids("projects", "id")
    }

    pub(crate) fn ids(&self, collection: &str, key: &str) -> Vec<String> {
        self.value[collection].as_array().map_or_default(|rows| {
            rows.iter()
                .filter_map(|row| row[key].as_str().map(str::to_owned))
                .collect()
        })
    }
}

/// The listing rows a browse filter names — conversations the viewer may read,
/// not necessarily follows.
///
/// No sequence travels with these; a client re-asks to stay current.
/// `truncated` is decided on the raw rows, before projection can drop any.
pub async fn browse_snapshot(
    reads: &T3Reads,
    defaults: &AgentModelDefaults,
    viewer: &ScopeContext,
    filter: &ConversationBrowse,
) -> Result<Value, ListingError> {
    let mut conversations = reads.conversations().list_browsable(viewer, filter).await?;
    let truncated = conversations.len() as i64 > crate::dao::BROWSE_LIMIT;
    conversations.truncate(usize::try_from(crate::dao::BROWSE_LIMIT).unwrap_or(usize::MAX));
    let workspaces = reads
        .workspaces()
        .list_readable_including(viewer, &[])
        .await?;
    let threads = projection::listed_threads_v2(&workspaces, &conversations, defaults);
    Ok(json!({
        "threads": threads,
        "truncated": truncated,
    }))
}

/// The newest page of the archived half of the listing: see
/// [`archived_shell_page`].
pub async fn archived_shell_snapshot(
    reads: &T3Reads,
    defaults: &AgentModelDefaults,
    viewer: &ScopeContext,
) -> Result<Value, ListingError> {
    archived_shell_page(reads, defaults, viewer, None).await
}

/// One page of closed conversations the viewer follows, newest first.
///
/// At most [`crate::dao::ARCHIVED_LIMIT`], older than `before`; `nextCursor`
/// resumes after the page and is `null` on the last. Projects come whole: the
/// client groups an archived row under a project it must already hold.
pub(crate) async fn archived_shell_page(
    reads: &T3Reads,
    defaults: &AgentModelDefaults,
    viewer: &ScopeContext,
    before: Option<ArchiveCursor>,
) -> Result<Value, ListingError> {
    let conversations = reads.conversations();
    let workspaces = reads.workspaces();
    let sequence = conversations.listing_head().await?.position;
    let workspaces = workspaces.list_readable_including(viewer, &[]).await?;
    let mut archived = conversations.list_followed_closed(viewer, before).await?;
    let truncated = archived.len() as i64 > crate::dao::ARCHIVED_LIMIT;
    archived.truncate(usize::try_from(crate::dao::ARCHIVED_LIMIT).unwrap_or(usize::MAX));
    // Taken from the raw rows, as `truncated` is in `browse_snapshot`: a row
    // projection drops still holds its place in the order.
    let next_cursor = archived
        .last()
        .filter(|_| truncated)
        .map(|last| ArchiveCursor::after(last).encode());
    let mut snapshot =
        projection::archived_shell_snapshot_v2(&workspaces, &archived, defaults, sequence);
    snapshot["nextCursor"] = json!(next_cursor);
    Ok(snapshot)
}

#[cfg(test)]
#[path = "snapshots_tests.rs"]
mod tests;
