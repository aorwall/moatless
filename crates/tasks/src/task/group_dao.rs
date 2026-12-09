//! The viewer's thread group, on their `task_follows` rows. Each write is
//! gated on their T3 `threadGroupsEnabled` setting and records a listing change
//! only for a row that moved.

use moatless_core::db::DbPool;
use sqlx::PgConnection;

use super::group::{GroupChange, GroupExpectation, TaskGroup};

/// Whether `user_id` turned thread groups on. The path is T3's
/// `threadGroupsEnabled` under the `users.settings` entry `T3_SETTINGS_KEY`
/// (`moatless_t3code::owners`) names, which this crate cannot import.
/// An id that is not a UUID names no user, so reads as off.
async fn groups_enabled(conn: &mut PgConnection, user_id: &str) -> Result<bool, sqlx::Error> {
    let Ok(id) = uuid::Uuid::parse_str(user_id) else {
        return Ok(false);
    };
    sqlx::query_scalar(
        r#"SELECT EXISTS (
               SELECT 1 FROM users
                WHERE id = $1
                  AND settings->'t3'->'threadGroupsEnabled' = 'true'::jsonb)"#,
    )
    .bind(id)
    .fetch_one(conn)
    .await
}

fn group_of(id: Option<String>, name: Option<String>) -> Option<TaskGroup> {
    Some(TaskGroup::stored(id?, name?))
}

/// See [`super::dao::TaskDao::set_task_group`].
pub(crate) async fn set_group(
    pool: &DbPool,
    user_id: &str,
    task_id: &str,
    group: Option<&TaskGroup>,
    expected: &GroupExpectation,
) -> Result<GroupChange, sqlx::Error> {
    let mut tx = pool.begin().await?;
    if !groups_enabled(&mut tx, user_id).await? {
        return Ok(GroupChange::Disabled);
    }
    let row: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        r#"SELECT group_id, group_name FROM task_follows
            WHERE user_id = $1 AND task_id = $2
              FOR UPDATE"#,
    )
    .bind(user_id)
    .bind(task_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((id, name)) = row else {
        return Ok(GroupChange::NotFollowed);
    };
    let current = group_of(id, name);
    if !expected.holds_for(current.as_ref()) {
        return Ok(GroupChange::Conflict);
    }
    if group == current.as_ref() {
        return Ok(GroupChange::Unchanged);
    }
    sqlx::query(
        r#"UPDATE task_follows SET group_id = $3, group_name = $4
            WHERE user_id = $1 AND task_id = $2"#,
    )
    .bind(user_id)
    .bind(task_id)
    .bind(group.map(TaskGroup::id))
    .bind(group.map(TaskGroup::name))
    .execute(&mut *tx)
    .await?;
    moatless_core::change_feed::listing::record_change(&mut tx, task_id).await?;
    tx.commit().await?;
    Ok(GroupChange::Changed)
}

/// See [`super::dao::TaskDao::group_with_parent`].
pub(crate) async fn group_with_parent(
    pool: &DbPool,
    user_id: &str,
    task_id: &str,
    parent_task_id: &str,
) -> Result<Option<TaskGroup>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    if !groups_enabled(&mut tx, user_id).await? {
        return Ok(None);
    }
    // The parent's row is locked first, so two children spawned at once
    // share the one group the first of them made.
    let parent: Option<(Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
        r#"SELECT tf.group_id, tf.group_name, t.name
             FROM task_follows tf
             JOIN tasks t ON t.task_id = tf.task_id
            WHERE tf.user_id = $1 AND tf.task_id = $2
              FOR UPDATE OF tf"#,
    )
    .bind(user_id)
    .bind(parent_task_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((id, name, title)) = parent else {
        return Ok(None);
    };
    let (group, made) = match group_of(id, name) {
        Some(group) => (group, false),
        None => (TaskGroup::named_after(title.as_deref()), true),
    };
    let joined = sqlx::query(
        r#"UPDATE task_follows SET group_id = $3, group_name = $4
            WHERE user_id = $1 AND task_id = $2 AND group_id IS NULL"#,
    )
    .bind(user_id)
    .bind(task_id)
    .bind(group.id())
    .bind(group.name())
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    // A child the viewer does not follow, or one already grouped, leaves the
    // parent as it was rather than in a group of one.
    if !joined {
        return Ok(None);
    }
    if made {
        sqlx::query(
            r#"UPDATE task_follows SET group_id = $3, group_name = $4
                WHERE user_id = $1 AND task_id = $2"#,
        )
        .bind(user_id)
        .bind(parent_task_id)
        .bind(group.id())
        .bind(group.name())
        .execute(&mut *tx)
        .await?;
        moatless_core::change_feed::listing::record_change(&mut tx, parent_task_id).await?;
    }
    moatless_core::change_feed::listing::record_change(&mut tx, task_id).await?;
    tx.commit().await?;
    Ok(Some(group))
}

#[cfg(all(test, feature = "db-tests"))]
#[path = "group_dao_db_tests.rs"]
mod group_dao_db_tests;
