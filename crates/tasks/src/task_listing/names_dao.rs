//! The names of Tasks a viewer may read, by id.

use std::collections::HashMap;

use sqlx::AssertSqlSafe;

use moatless_core::db::DbPool;
use moatless_types::access_control::{ScopeContext, ScopedEntity};

pub(crate) async fn readable_names(
    pool: &DbPool,
    viewer: &ScopeContext,
    task_ids: &[String],
) -> Result<HashMap<String, String>, sqlx::Error> {
    // `$1` is the id set; the access filter's parameters start at `$2`.
    let access = moatless_core::db::access_control::access_filter(ScopedEntity::Task, "", 2);
    let sql = format!(
        "SELECT task_id, name FROM tasks WHERE task_id = ANY($1) AND {}",
        access.sql()
    );
    let rows: Vec<(String, String)> = sqlx::query_as(AssertSqlSafe(sql))
        .bind(task_ids)
        .bind(viewer.is_admin)
        .bind(&viewer.user_id)
        .bind(viewer.clearance.enforced_reach())
        .bind(viewer.clearance.enforced_breadth())
        .fetch_all(pool)
        .await?;
    let ids: Vec<&str> = rows.iter().map(|(id, _)| id.as_str()).collect();
    moatless_core::clearance::log_unreached(viewer, "task_names", &ids);
    Ok(rows.into_iter().collect())
}
