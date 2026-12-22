//! The Task listing: what a sidebar of followed Tasks, its archive, a browse
//! and a re-read by id each return, as one [`ListedTask`] row per Task.

use std::collections::HashMap;
use std::sync::Arc;

use moatless_core::db::DbPool;
use moatless_types::access_control::ScopeContext;
use moatless_types::task::TaskStatus;
use tokio::sync::Semaphore;

use super::listed::{ListedTask, ListingCursor, PressuredSandbox};
use super::listed_dao::{
    self, FULL_LISTING_CONCURRENCY, LISTING_DURATION, LISTING_REJECTIONS, Page, Reach,
};
use super::older_settled::{self, OlderSettled, OlderSettledCount, OlderSettledQuery};
use super::{family_dao, names_dao, older_settled_dao, pressure_dao};

/// Why a full listing read returned no rows.
#[derive(Debug, thiserror::Error)]
pub enum ListingError {
    /// Another full listing held this replica's permit for the whole queue
    /// wait. Backpressure, not a database failure: nothing reached the pool,
    /// and asking again shortly is expected to succeed.
    #[error("another full listing held this replica's permit for the whole wait")]
    AtCapacity,
    /// The full listing's own `statement_timeout` cancelled it: shed load, as
    /// [`ListingError::AtCapacity`] is, not a broken read.
    #[error("the full listing ran past its statement timeout")]
    TimedOut,
    /// The pool or the database failed the read.
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

/// Reads the Task listing for one viewer.
///
/// A read that is not narrowed by task id scans the deployment, so one runs
/// per replica at a time; another queues without a connection and is refused
/// as [`ListingError::AtCapacity`] after `FULL_LISTING_QUEUE_WAIT`, leaving
/// pool capacity for task control, ingress and reconciliation.
#[derive(Clone)]
pub struct TaskListing {
    pool: DbPool,
    full_listing: Arc<Semaphore>,
}

impl TaskListing {
    pub fn new(pool: DbPool) -> Self {
        metrics::describe_histogram!(
            LISTING_DURATION,
            "Full T3 shell listing duration by kind and outcome"
        );
        metrics::describe_counter!(
            LISTING_REJECTIONS,
            "Full T3 shell listings rejected before completion by reason and kind"
        );
        Self {
            pool,
            full_listing: Arc::new(Semaphore::new(FULL_LISTING_CONCURRENCY)),
        }
    }

    /// The open Tasks the viewer follows and may read, newest first: at most
    /// [`FOLLOWED_LIMIT`].
    pub async fn followed(&self, viewer: &ScopeContext) -> Result<Vec<ListedTask>, ListingError> {
        listed_dao::list(
            &self.pool,
            &self.full_listing,
            viewer,
            Reach::Followed,
            &[TaskStatus::Open],
            None,
            Page {
                cap: FOLLOWED_LIMIT,
                before: None,
                omit: &[],
            },
        )
        .await
    }

    /// [`Self::followed`] without the older settled Tasks nothing else in the
    /// listing needs, and where it cut them. The cap counts what is left.
    pub async fn followed_without_older_settled(
        &self,
        viewer: &ScopeContext,
    ) -> Result<(Vec<ListedTask>, OlderSettled), ListingError> {
        let reads = async {
            let settled = older_settled_dao::settled(&self.pool, viewer).await?;
            let older = older_settled::cut(&settled, chrono::Utc::now());
            let page = Page {
                cap: FOLLOWED_LIMIT,
                before: None,
                omit: &older.omitted,
            };
            let rows = listed_dao::followed_open(&self.pool, viewer, page).await?;
            Ok((rows, older))
        };
        listed_dao::permitted(
            &self.full_listing,
            viewer,
            "listing",
            &[TaskStatus::Open],
            reads,
        )
        .await
    }

    /// The open Tasks the viewer settled that `query` names, at most `limit`.
    pub async fn older_settled(
        &self,
        viewer: &ScopeContext,
        query: &OlderSettledQuery,
        limit: i64,
    ) -> Result<Vec<ListedTask>, ListingError> {
        let reads = async {
            let ids = older_settled_dao::page_ids(&self.pool, viewer, query, limit).await?;
            self.open_in_order(viewer, &ids).await
        };
        listed_dao::permitted(
            &self.full_listing,
            viewer,
            "older_settled",
            &[TaskStatus::Open],
            reads,
        )
        .await
    }

    /// How many Tasks [`Self::older_settled`] would page through, by
    /// Workspace.
    pub async fn older_settled_counts(
        &self,
        viewer: &ScopeContext,
        query: &OlderSettledQuery,
    ) -> Result<Vec<OlderSettledCount>, ListingError> {
        listed_dao::permitted(
            &self.full_listing,
            viewer,
            "older_settled",
            &[TaskStatus::Open],
            older_settled_dao::counts(&self.pool, viewer, query),
        )
        .await
    }

    /// The open Tasks the viewer follows and may read in `task_id`'s tree of
    /// spawned and forked Tasks, newest first: at most [`FOLLOWED_LIMIT`], and
    /// none when the viewer may not read `task_id`.
    pub async fn followed_family(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
    ) -> Result<Vec<ListedTask>, sqlx::Error> {
        let ids =
            family_dao::followed_family_ids(&self.pool, viewer, task_id, FOLLOWED_LIMIT).await?;
        self.open_in_order(viewer, &ids).await
    }

    /// The followed, readable and open Tasks among `ids`, in the order given.
    async fn open_in_order(
        &self,
        viewer: &ScopeContext,
        ids: &[String],
    ) -> Result<Vec<ListedTask>, sqlx::Error> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut rows = listed_dao::list_by_ids(
            &self.pool,
            viewer,
            Reach::Followed,
            &[TaskStatus::Open],
            ids,
        )
        .await?;
        let place: HashMap<&str, usize> = ids
            .iter()
            .enumerate()
            .map(|(place, id)| (id.as_str(), place))
            .collect();
        rows.sort_by_key(|row| place.get(row.task_id.as_str()).copied());
        Ok(rows)
    }

    /// The newest closed Tasks the viewer follows and may read, older than
    /// `before`: at most [`ARCHIVED_LIMIT`] plus one.
    pub async fn followed_closed(
        &self,
        viewer: &ScopeContext,
        before: Option<ListingCursor>,
    ) -> Result<Vec<ListedTask>, ListingError> {
        listed_dao::list(
            &self.pool,
            &self.full_listing,
            viewer,
            Reach::Followed,
            &[TaskStatus::Closed],
            None,
            Page {
                cap: ARCHIVED_LIMIT + 1,
                before: before.as_ref(),
                omit: &[],
            },
        )
        .await
    }

    /// Every Task the viewer may read that `filter` names, followed or not: at
    /// most [`BROWSE_LIMIT`] plus one.
    pub async fn browsable(
        &self,
        viewer: &ScopeContext,
        filter: &ListingFilter,
    ) -> Result<Vec<ListedTask>, ListingError> {
        listed_dao::list(
            &self.pool,
            &self.full_listing,
            viewer,
            Reach::Readable,
            filter.statuses(),
            Some(filter),
            Page {
                cap: BROWSE_LIMIT + 1,
                before: None,
                omit: &[],
            },
        )
        .await
    }

    /// The named Tasks the viewer follows and may read, at either listed
    /// status.
    pub async fn followed_by_ids(
        &self,
        viewer: &ScopeContext,
        task_ids: &[String],
    ) -> Result<Vec<ListedTask>, sqlx::Error> {
        if task_ids.is_empty() {
            return Ok(Vec::new());
        }
        listed_dao::list_by_ids(
            &self.pool,
            viewer,
            Reach::Followed,
            LISTED_STATUSES,
            task_ids,
        )
        .await
    }

    /// Every running Sandbox whose pod reports memory or disk near its limit,
    /// with its open Tasks oldest first. Applies no viewer's access: narrow
    /// the Tasks with [`Self::followed_by_ids`] before showing them.
    pub async fn pressured_sandboxes(&self) -> Result<Vec<PressuredSandbox>, sqlx::Error> {
        pressure_dao::pressured_sandboxes(&self.pool).await
    }

    /// The ids of every Task the viewer follows, at any status and whether or
    /// not they may still read it: ids the viewer already knows.
    pub async fn followed_ids(&self, viewer: &ScopeContext) -> Result<Vec<String>, sqlx::Error> {
        listed_dao::followed_ids(&self.pool, &viewer.user_id).await
    }

    /// One Task the viewer may read, followed or not, at [`READABLE_STATUSES`].
    pub async fn readable_by_id(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
    ) -> Result<Option<ListedTask>, sqlx::Error> {
        Ok(listed_dao::list_by_ids(
            &self.pool,
            viewer,
            Reach::Readable,
            READABLE_STATUSES,
            &[task_id.to_string()],
        )
        .await?
        .into_iter()
        .next())
    }

    /// [`Self::readable_by_id`] over a set of Tasks, in one query and in no
    /// specified order.
    pub async fn readable_by_ids(
        &self,
        viewer: &ScopeContext,
        task_ids: &[String],
    ) -> Result<Vec<ListedTask>, sqlx::Error> {
        if task_ids.is_empty() {
            return Ok(Vec::new());
        }
        listed_dao::list_by_ids(
            &self.pool,
            viewer,
            Reach::Readable,
            READABLE_STATUSES,
            task_ids,
        )
        .await
    }

    /// The names of the named Tasks the viewer may read, at any status, by
    /// task id. An unreadable or missing Task has no entry.
    pub async fn readable_names(
        &self,
        viewer: &ScopeContext,
        task_ids: &[String],
    ) -> Result<HashMap<String, String>, sqlx::Error> {
        names_dao::readable_names(&self.pool, viewer, task_ids).await
    }
}

/// What narrows a browse of conversations the viewer does **not** follow.
///
/// At least one of `owner_user_id` and `tag` is always set — enforced by the
/// only constructor, [`ListingFilter::new`] — since [`TaskListing::browsable`]
/// reads past the follow join, and unfiltered would be every Task an
/// administrator may read: the whole deployment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListingFilter {
    /// Whose Tasks, as `COALESCE(owner_user_id, created_by)` — the same
    /// expression the listing resolves `owner_name` against, so picking a name
    /// off a row finds the rest of that person's rows.
    pub owner_user_id: Option<String>,
    /// A tag by `tags.name`, the handle the REST listing filters on
    /// (`ListTasksQuery::tag`).
    pub tag: Option<String>,
    /// Whether closed Tasks come back alongside open ones. Closing is what T3
    /// calls archiving, so this is the archived half folded into the same read.
    pub include_closed: bool,
}

impl ListingFilter {
    /// `None` where neither filter is set — see the type's own doc.
    ///
    /// A value is trimmed before being judged empty, as
    /// `snapshots::workspace_cwd` does for the same kind of client-typed field:
    /// whitespace around a tag matches nothing, and the refusal says so where
    /// an empty listing would not.
    pub fn new(
        owner_user_id: Option<String>,
        tag: Option<String>,
        include_closed: bool,
    ) -> Option<Self> {
        let trimmed = |value: String| {
            let trimmed = value.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        };
        let owner_user_id = owner_user_id.and_then(trimmed);
        let tag = tag.and_then(trimmed);
        if owner_user_id.is_none() && tag.is_none() {
            return None;
        }
        Some(Self {
            owner_user_id,
            tag,
            include_closed,
        })
    }

    pub(crate) fn statuses(&self) -> &'static [TaskStatus] {
        if self.include_closed {
            LISTED_STATUSES
        } else {
            &[TaskStatus::Open]
        }
    }
}

/// How many rows a browse returns: the newest, since unlike the follow-bounded
/// listings a browse is bounded only by the filter and has no natural ceiling.
///
/// The query asks for one extra row past this so `snapshots::browse_snapshot`
/// can tell a cut list from one that ends exactly on the cap, rather than
/// calling a complete 200-row list truncated.
pub const BROWSE_LIMIT: i64 = 200;

/// How many rows the open listing returns: the newest.
///
/// A ceiling on what one shell snapshot reads and sends, not a page: an older
/// open Task past it reaches the sidebar when it next changes, through the
/// shell feed's re-read by id.
pub const FOLLOWED_LIMIT: i64 = 500;

/// How many rows the archived listing returns: the newest.
///
/// Unlike the open half, which shrinks as work closes, the archive only grows, so every close
/// would otherwise add a row to every later read. Asked for plus one, as
/// [`BROWSE_LIMIT`] is.
pub const ARCHIVED_LIMIT: i64 = 200;

/// The statuses a Task can be listed under: the sidebar and the archive.
///
/// A Task at any other status is in neither, and comes back absent
/// from a re-read the same way one the viewer no longer follows does.
pub const LISTED_STATUSES: &[TaskStatus] = &[TaskStatus::Open, TaskStatus::Closed];

/// The statuses a Task opens at by id: [`LISTED_STATUSES`] plus `error`.
///
/// An errored Task stays out of the sidebar but must open from a link, since
/// its agent can still be running and the error is what its owner came to see.
pub const READABLE_STATUSES: &[TaskStatus] =
    &[TaskStatus::Open, TaskStatus::Closed, TaskStatus::Error];

/// `statuses` as the operand of an `IN`, in the enum's own spelling.
pub fn status_list(statuses: &[TaskStatus]) -> String {
    statuses
        .iter()
        .map(|status| format!("'{}'", status.as_str()))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use sqlx::postgres::PgPoolOptions;

    use super::*;

    /// Never dials out until a read asks for a connection, which then fails.
    fn unreachable_listing() -> TaskListing {
        let pool = PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(100))
            .connect_lazy("postgres://listing:listing@127.0.0.1:1/listing")
            .expect("connect_lazy only parses the URL");
        TaskListing::new(pool)
    }

    fn viewer() -> ScopeContext {
        ScopeContext::user("user-1".to_string())
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_listing_queued_past_the_wait_is_refused_at_capacity() {
        let listing = unreachable_listing();
        let _held = listing.full_listing.acquire().await.expect("open");

        let open = listing.followed(&viewer()).await;
        let archive = listing.followed_closed(&viewer(), None).await;

        assert!(matches!(open, Err(ListingError::AtCapacity)), "{open:?}");
        assert!(
            matches!(archive, Err(ListingError::AtCapacity)),
            "{archive:?}"
        );
    }

    #[tokio::test]
    async fn a_full_listing_the_pool_cannot_serve_is_a_database_failure() {
        let listing = unreachable_listing();

        let open = listing.followed(&viewer()).await;

        assert!(matches!(open, Err(ListingError::Database(_))), "{open:?}");
    }
}
