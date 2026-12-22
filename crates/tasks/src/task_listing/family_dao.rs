//! The Tasks one tree of parent edges holds.

use sqlx::AssertSqlSafe;

use moatless_core::db::DbPool;
use moatless_types::access_control::{ScopeContext, ScopedEntity};
use moatless_types::task::{TaskRelationType, TaskStatus};

use super::listed_dao::begin_full_listing;

/// The open Tasks the viewer follows in `task_id`'s tree, newest first and at
/// most `limit`: its ancestors and everything below them.
///
/// The walk steps only through Tasks the viewer may read, so it relates two
/// Tasks only where the listing's own parent edges would.
pub(super) async fn followed_family_ids(
    pool: &DbPool,
    viewer: &ScopeContext,
    task_id: &str,
    limit: i64,
) -> Result<Vec<String>, sqlx::Error> {
    let access = moatless_core::db::access_control::access_filter(ScopedEntity::Task, "t.", 1);
    let access = access.sql();
    let parent = TaskRelationType::PARENT_SQL_LIST;
    let open = TaskStatus::Open.as_str();
    // `UNION`, not `UNION ALL`: it drops a Task already reached, which is what
    // ends the walk should two edges ever form a loop.
    let sql = format!(
        "WITH RECURSIVE up AS (
             SELECT t.task_id FROM tasks t WHERE t.task_id = $5 AND {access}
             UNION
             SELECT t.task_id
             FROM up
             JOIN task_relations r
               ON r.from_task_id = up.task_id AND r.relation_type IN {parent}
             JOIN tasks t ON t.task_id = r.to_task_id
             WHERE {access}
         ), tree AS (
             SELECT task_id FROM up
             UNION
             SELECT t.task_id
             FROM tree
             JOIN task_relations r
               ON r.to_task_id = tree.task_id AND r.relation_type IN {parent}
             JOIN tasks t ON t.task_id = r.from_task_id
             WHERE {access}
         )
         SELECT t.task_id
         FROM tree
         JOIN tasks t ON t.task_id = tree.task_id
         JOIN task_follows tf ON tf.task_id = t.task_id AND tf.user_id = $6
         WHERE t.status = '{open}'
         ORDER BY t.updated_at DESC NULLS LAST, t.task_id ASC
         LIMIT $7"
    );
    let mut tx = begin_full_listing(pool).await?;
    let ids = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(viewer.is_admin)
        .bind(&viewer.user_id)
        .bind(viewer.clearance.enforced_reach())
        .bind(viewer.clearance.enforced_isolation())
        .bind(task_id)
        .bind(&viewer.user_id)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(ids)
}
