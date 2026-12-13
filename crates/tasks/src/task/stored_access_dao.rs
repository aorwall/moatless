//! The SQL behind each Task's stored Task access, `tasks.access`.

use moatless_types::task::{TaskRelationType, TaskStatus};
use sqlx::PgPool;

use super::access::{NewAccess, stored_form};

/// Writes `access` and its parent to the Task `task_id` unless it has an
/// access. Only creation and the backfill write the column: a gate trusts it
/// as compiled from the Task's sources, which another writer could widen.
/// `access-column-owner` admits `insert_task`, in the Task's own transaction.
pub(crate) async fn store_access(
    db: impl sqlx::PgExecutor<'_>,
    task_id: &str,
    access: &NewAccess,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE tasks SET access = $2, access_parent_task_id = $3
          WHERE task_id = $1 AND access IS NULL",
    )
    .bind(task_id)
    .bind(stored_form(&access.access, &access.config_hash))
    .bind(&access.parent_task_id)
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

/// A Task the backfill compiles, with its access parent and the access it
/// stores now.
#[derive(sqlx::FromRow)]
pub(super) struct Subject {
    pub(super) task_id: String,
    pub(super) created_at: String,
    pub(super) workspace_id: String,
    pub(super) owner: Option<String>,
    pub(super) run_as_user_id: Option<String>,
    pub(super) loop_id: Option<String>,
    pub(super) visibility: String,
    pub(super) parent: Option<String>,
    pub(super) closed: bool,
    pub(super) access: Option<serde_json::Value>,
}

/// A [`Subject`]'s columns over `tasks t`, each with its access parent: the
/// stored one, else, on a row from before `0310`, its first `created_by`
/// parent, its fork source, or the founding Task of the Sandbox it joined.
/// Binds `$1` to `$3` through [`bind_subject`].
const SUBJECT: &str = "SELECT t.task_id, t.created_at, t.workspace_id,
                COALESCE(t.owner_user_id, t.created_by) AS owner,
                t.run_as_user_id, t.loop_id, t.visibility,
                COALESCE(t.access_parent_task_id, p.to_task_id, f.to_task_id,
                         NULLIF(t.sandbox_id, t.task_id)) AS parent,
                t.status = $1 AS closed, t.access
           FROM tasks t
           LEFT JOIN LATERAL (
                SELECT r.to_task_id FROM task_relations r
                 WHERE r.from_task_id = t.task_id AND r.relation_type = $2
                 ORDER BY r.created_at LIMIT 1
           ) p ON true
           LEFT JOIN LATERAL (
                SELECT r.to_task_id FROM task_relations r
                 WHERE r.from_task_id = t.task_id AND r.relation_type = $3
                 ORDER BY r.created_at LIMIT 1
           ) f ON true";

/// Binds [`SUBJECT`]'s `$1` to `$3`, which a statement built on it leaves
/// to this rather than numbering its own parameters from `$1`.
fn bind_subject<O>(
    query: sqlx::query::QueryAs<'_, sqlx::Postgres, O, sqlx::postgres::PgArguments>,
) -> sqlx::query::QueryAs<'_, sqlx::Postgres, O, sqlx::postgres::PgArguments> {
    query
        .bind(TaskStatus::Closed.as_str())
        .bind(TaskRelationType::CreatedBy.as_str())
        .bind(TaskRelationType::ForkedFrom.as_str())
}

/// Up to `limit` Tasks with a Workspace, closed or not as `closed` says,
/// oldest first, after the `(created_at, task_id)` key `after`, so a parent
/// comes before its children.
pub(super) async fn subjects_after(
    pool: &PgPool,
    closed: bool,
    after: Option<&(String, String)>,
    limit: i64,
) -> Result<Vec<Subject>, sqlx::Error> {
    let sql = format!(
        "{SUBJECT}
          WHERE t.workspace_id IS NOT NULL AND (t.status = $1) = $4
            AND ($5::text IS NULL OR (t.created_at, t.task_id) > ($5, $6))
          ORDER BY t.created_at ASC, t.task_id ASC
          LIMIT $7"
    );
    let (created_at, task_id) = after.cloned().unzip();
    bind_subject(sqlx::query_as(sqlx::AssertSqlSafe(sql)))
        .bind(closed)
        .bind(created_at)
        .bind(task_id)
        .bind(limit)
        .fetch_all(pool)
        .await
}

/// The Task `task_id`, if it has a Workspace.
pub(super) async fn subject(pool: &PgPool, task_id: &str) -> Result<Option<Subject>, sqlx::Error> {
    let sql = format!("{SUBJECT} WHERE t.task_id = $4 AND t.workspace_id IS NOT NULL");
    bind_subject(sqlx::query_as(sqlx::AssertSqlSafe(sql)))
        .bind(task_id)
        .fetch_optional(pool)
        .await
}

/// Replaces the Task `task_id`'s stored access with `access`, NULL for none,
/// while it still holds `current`, the value the caller compiled from: a
/// value written meanwhile is never overwritten. `false` when one was.
pub(super) async fn replace_access(
    pool: &PgPool,
    task_id: &str,
    current: Option<&serde_json::Value>,
    access: Option<&serde_json::Value>,
) -> Result<bool, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE tasks SET access = $3 WHERE task_id = $1 AND access IS NOT DISTINCT FROM $2",
    )
    .bind(task_id)
    .bind(current)
    .bind(access)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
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
