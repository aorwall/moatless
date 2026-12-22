//! The reads behind [`super::older_settled`]: the open Tasks one viewer
//! settled, which are key lookups off that viewer's `task_follows` rows.

use sqlx::{AssertSqlSafe, FromRow, postgres::PgRow};

use moatless_core::db::DbPool;
use moatless_types::access_control::{ScopeContext, ScopedEntity};
use moatless_types::task::{TaskRelationType, TaskStatus, TurnStatus};

use super::listed_dao::{begin_full_listing, listed_parent_join};
use super::older_settled::{OlderSettledCount, OlderSettledQuery, SettledTask};
use crate::inbox::InboxStatus;
use crate::search::escape_like;
use crate::task_request::dao::{HeldStatus, TaskRequestStatus};

/// `settled_at` as the wire carries it. A client's cursor holds milliseconds,
/// so comparing it with the stored microseconds would repeat or skip a row.
const SETTLED_AT: &str = "date_trunc('milliseconds', tf.settled_at)";

/// The viewer's settled open Tasks they may read, as the `FROM` and `WHERE` of
/// each read here: `$1` to `$4` the access filter, `$5` the viewer.
///
/// A side chat is left out, and so is a Task with no Workspace, which
/// `projection::listed_threads_v2` cannot list: counted, it would never load.
fn settled_from() -> String {
    let access = moatless_core::db::access_control::access_filter(ScopedEntity::Task, "t.", 1);
    let access = access.sql();
    let parent = listed_parent_join();
    let open = TaskStatus::Open.as_str();
    format!(
        "FROM task_follows tf
         JOIN tasks t ON t.task_id = tf.task_id
         {parent}
         WHERE tf.user_id = $5
           AND tf.settled_override = 'settled'
           AND tf.settled_at IS NOT NULL
           AND t.status = '{open}'
           AND t.workspace_id IS NOT NULL
           AND parent.side_chat IS NOT TRUE
           AND {access}"
    )
}

/// Every Task [`settled_from`] names. `held` keeps a row the shell needs
/// outside the Settled shelf: pinned and snoozed sections, group edits that
/// write to every member the client holds, working and pending badges, and the
/// parent an unsettled child or side chat is listed under.
pub(super) async fn settled(
    pool: &DbPool,
    viewer: &ScopeContext,
) -> Result<Vec<SettledTask>, sqlx::Error> {
    fetch(pool, viewer, settled_sql(), |query| query).await
}

/// The SQL of [`settled`].
pub(super) fn settled_sql() -> String {
    let settled = settled_from();
    let created_by = TaskRelationType::CreatedBy.as_str();
    let forked_from = TaskRelationType::ForkedFrom.as_str();
    let open = TaskStatus::Open.as_str();
    let open_turn = TurnStatus::OPEN_SQL_LIST;
    let inbox_pending = InboxStatus::Pending.as_str();
    let request_pending = TaskRequestStatus::Pending.as_str();
    let request_approving = TaskRequestStatus::Approving.as_str();
    let held = HeldStatus::Held.as_str();
    format!(
        "SELECT t.task_id, t.workspace_id, {SETTLED_AT} AS settled_at,
                CASE WHEN parent.relation_type = '{created_by}' THEN parent.task_id END
                    AS spawned_by,
                (tf.pinned_at IS NOT NULL
                 OR tf.group_id IS NOT NULL
                 OR COALESCE(tf.snoozed_until > now(), false)
                 OR t.task_id IN (SELECT tt.task_id FROM task_turns tt
                                  WHERE tt.status IN {open_turn})
                 OR t.task_id IN (SELECT rc.task_id FROM task_running_commands rc
                                  WHERE rc.running > 0)
                 OR EXISTS (SELECT 1 FROM task_inbox i
                            WHERE i.task_id = t.task_id AND i.status = '{inbox_pending}')
                 OR EXISTS (SELECT 1 FROM task_requests r
                            WHERE r.requester_task_id = t.task_id
                              AND r.status IN ('{request_pending}', '{request_approving}'))
                 OR t.task_id IN (SELECT h.target_task_id FROM held_answers h
                                  WHERE h.status = '{held}')
                 OR EXISTS (SELECT 1 FROM action_requests a
                            WHERE a.requester_task_id = t.task_id
                              AND a.answered_at IS NULL
                              AND a.expires_at > now())
                 OR EXISTS (SELECT 1
                            FROM task_relations r
                            JOIN task_follows cf
                              ON cf.task_id = r.from_task_id AND cf.user_id = $5
                            JOIN tasks c ON c.task_id = r.from_task_id
                            WHERE r.to_task_id = t.task_id
                              AND c.status = '{open}'
                              AND ((r.relation_type = '{created_by}'
                                    AND cf.settled_override IS DISTINCT FROM 'settled')
                                   OR (r.relation_type = '{forked_from}'
                                       AND r.context -> 'side_chat' = 'true'::jsonb)))
                ) AS held
         {settled}"
    )
}

/// The ids of one page: the settled Tasks `wanted` names, newest first.
pub(super) async fn page_ids(
    pool: &DbPool,
    viewer: &ScopeContext,
    wanted: &OlderSettledQuery,
    limit: i64,
) -> Result<Vec<String>, sqlx::Error> {
    let sql = format!(
        "SELECT t.task_id {} {}
         ORDER BY {SETTLED_AT} DESC, t.task_id COLLATE \"C\" ASC
         LIMIT $10",
        settled_from(),
        below_cursor(),
    );
    let rows: Vec<(String,)> = fetch(pool, viewer, sql, |query| {
        bind_wanted(query, wanted).bind(limit)
    })
    .await?;
    Ok(rows.into_iter().map(|row| row.0).collect())
}

/// How many of the settled Tasks `wanted` names each Workspace has.
pub(super) async fn counts(
    pool: &DbPool,
    viewer: &ScopeContext,
    wanted: &OlderSettledQuery,
) -> Result<Vec<OlderSettledCount>, sqlx::Error> {
    let sql = format!(
        "SELECT t.workspace_id, count(*) AS count {} {}
         GROUP BY t.workspace_id
         ORDER BY t.workspace_id",
        settled_from(),
        below_cursor(),
    );
    fetch(pool, viewer, sql, |query| bind_wanted(query, wanted)).await
}

/// `$6` and `$7` the cursor, `$8` the Workspaces and `$9` the name pattern,
/// each `NULL` for all. The id compares under the byte order the page sorts
/// by, which is the client's.
fn below_cursor() -> String {
    format!(
        "AND ({SETTLED_AT} < $6::timestamptz
              OR ({SETTLED_AT} = $6::timestamptz AND t.task_id COLLATE \"C\" > $7::text))
         AND ($8::text[] IS NULL OR t.workspace_id = ANY($8))
         AND ($9::text IS NULL OR t.name ILIKE $9 ESCAPE '\\')"
    )
}

type SettledQuery<'q, O> = sqlx::query::QueryAs<'q, sqlx::Postgres, O, sqlx::postgres::PgArguments>;

fn bind_wanted<'q, O>(
    query: SettledQuery<'q, O>,
    wanted: &OlderSettledQuery,
) -> SettledQuery<'q, O> {
    query
        .bind(wanted.before)
        .bind(wanted.after_task_id.clone())
        .bind(wanted.workspace_ids.clone())
        .bind(
            wanted
                .name_contains
                .as_deref()
                .map(|name| format!("%{}%", escape_like(name))),
        )
}

async fn fetch<O>(
    pool: &DbPool,
    viewer: &ScopeContext,
    sql: String,
    bind: impl for<'q> FnOnce(SettledQuery<'q, O>) -> SettledQuery<'q, O>,
) -> Result<Vec<O>, sqlx::Error>
where
    O: for<'r> FromRow<'r, PgRow> + Send + Unpin,
{
    let query = sqlx::query_as::<_, O>(AssertSqlSafe(sql))
        .bind(viewer.is_admin)
        .bind(&viewer.user_id)
        .bind(viewer.clearance.enforced_reach())
        .bind(viewer.clearance.enforced_isolation())
        .bind(&viewer.user_id);
    let mut tx = begin_full_listing(pool).await?;
    let rows = bind(query).fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(rows)
}
