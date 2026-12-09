//! The SQL behind each Task's stored Task access, `tasks.access`.

use moatless_access::TaskAccess;
use sqlx::PgPool;

/// Writes `access` to the Task `task_id` unless it has one: a gate trusts
/// the column as compiled at creation, so it is never widened in place.
/// `access-column-owner` admits only `insert_task`, inside the Task's own
/// transaction, and [`super::access::TaskAccesses::backfill`] as callers.
pub(crate) async fn store_access(
    db: impl sqlx::PgExecutor<'_>,
    task_id: &str,
    access: &TaskAccess,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE tasks SET access = $2 WHERE task_id = $1 AND access IS NULL")
        .bind(task_id)
        .bind(access.to_stored())
        .execute(db)
        .await?;
    Ok(())
}

/// The stored access of the Task `task_id`; `None` for no such Task or one
/// not yet compiled.
pub(super) async fn of_task(
    pool: &PgPool,
    task_id: &str,
) -> Result<Option<serde_json::Value>, sqlx::Error> {
    let stored: Option<Option<serde_json::Value>> =
        sqlx::query_scalar("SELECT access FROM tasks WHERE task_id = $1")
            .bind(task_id)
            .fetch_optional(pool)
            .await?;
    Ok(stored.flatten())
}

/// A Task the backfill compiles, with its `created_by` parent.
#[derive(sqlx::FromRow)]
pub(super) struct Uncompiled {
    pub(super) task_id: String,
    pub(super) workspace_id: String,
    pub(super) owner: Option<String>,
    pub(super) run_as_user_id: Option<String>,
    pub(super) loop_id: Option<String>,
    pub(super) visibility: String,
    pub(super) parent: Option<String>,
}

/// An [`Uncompiled`]'s columns over `tasks t`, each with its first
/// `created_by` parent.
const SUBJECT: &str =
    "SELECT t.task_id, t.workspace_id, COALESCE(t.owner_user_id, t.created_by) AS owner,
                t.run_as_user_id, t.loop_id, t.visibility, p.to_task_id AS parent
           FROM tasks t
           LEFT JOIN (
                SELECT DISTINCT ON (from_task_id) from_task_id, to_task_id
                  FROM task_relations
                 WHERE relation_type = 'created_by'
                 ORDER BY from_task_id, created_at
           ) p ON p.from_task_id = t.task_id";

/// Up to `limit` Tasks, closed or not as `closed` says, whose access is not
/// compiled, oldest first, skipping the `skip` ids an earlier batch could not
/// compile.
pub(super) async fn uncompiled(
    pool: &PgPool,
    closed: bool,
    skip: &[String],
    limit: i64,
) -> Result<Vec<Uncompiled>, sqlx::Error> {
    let sql = format!(
        "{SUBJECT}
          WHERE t.access IS NULL AND t.workspace_id IS NOT NULL AND (t.status = 'closed') = $3
            AND NOT (t.task_id = ANY($1))
          ORDER BY t.created_at ASC, t.task_id ASC
          LIMIT $2"
    );
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(skip)
        .bind(limit)
        .bind(closed)
        .fetch_all(pool)
        .await
}

/// The Tasks `task_ids` names that have a Workspace, oldest first, so a
/// parent compiles before its children.
pub(super) async fn subjects(
    pool: &PgPool,
    task_ids: &[String],
) -> Result<Vec<Uncompiled>, sqlx::Error> {
    let sql = format!(
        "{SUBJECT}
          WHERE t.task_id = ANY($1) AND t.workspace_id IS NOT NULL
          ORDER BY t.created_at ASC, t.task_id ASC"
    );
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(task_ids)
        .fetch_all(pool)
        .await
}

/// Up to `limit` stored accesses by Task id, after `after`.
pub(super) async fn stored_after(
    pool: &PgPool,
    after: &str,
    limit: i64,
) -> Result<Vec<(String, serde_json::Value)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT task_id, access FROM tasks
          WHERE access IS NOT NULL AND task_id > $1
          ORDER BY task_id LIMIT $2",
    )
    .bind(after)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// Replaces the Task `task_id`'s stored access with `access` while it still
/// holds `unreadable`, the value the backfill could not read: a readable one
/// written meanwhile is never overwritten.
pub(super) async fn replace_unreadable(
    pool: &PgPool,
    task_id: &str,
    unreadable: &serde_json::Value,
    access: &TaskAccess,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE tasks SET access = $3 WHERE task_id = $1 AND access = $2")
        .bind(task_id)
        .bind(unreadable)
        .bind(access.to_stored())
        .execute(pool)
        .await?;
    Ok(())
}

/// Takes the session advisory lock `key` on `conn`; `false` when another
/// session holds it.
pub(super) async fn try_lock_backfill(
    conn: &mut sqlx::PgConnection,
    key: i64,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(key)
        .fetch_one(conn)
        .await
}

/// Releases the session advisory lock `key` that `conn` holds.
pub(super) async fn unlock_backfill(
    conn: &mut sqlx::PgConnection,
    key: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(key)
        .execute(conn)
        .await?;
    Ok(())
}
