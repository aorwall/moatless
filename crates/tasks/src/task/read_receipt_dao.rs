//! The viewer's read marker on a Task, in `task_read_receipts`.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use moatless_core::db::DbPool;

/// See [`super::dao::TaskDao::mark_task_read`].
pub(crate) async fn mark_read(
    pool: &DbPool,
    user_id: &str,
    task_id: &str,
    read_at: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    let moved = sqlx::query(
        r#"INSERT INTO task_read_receipts (user_id, task_id, last_read_at)
           VALUES ($1, $2, $3)
           ON CONFLICT (user_id, task_id)
           DO UPDATE SET last_read_at = EXCLUDED.last_read_at
           WHERE task_read_receipts.last_read_at < EXCLUDED.last_read_at"#,
    )
    .bind(user_id)
    .bind(task_id)
    .bind(read_at)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    // The T3 shell carries the marker as `lastVisitedAt`.
    if moved > 0 {
        moatless_core::change_feed::listing::record_change(&mut tx, task_id).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// See [`super::dao::TaskDao::mark_task_unread`].
pub(crate) async fn mark_unread(
    pool: &DbPool,
    user_id: &str,
    task_id: &str,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    let ended: Option<DateTime<Utc>> =
        sqlx::query_scalar("SELECT max(ended_at) FROM task_turns WHERE task_id = $1")
            .bind(task_id)
            .fetch_one(&mut *tx)
            .await?;
    let changed = match ended {
        Some(ended) => sqlx::query(
            r#"INSERT INTO task_read_receipts (user_id, task_id, last_read_at)
               VALUES ($1, $2, $3)
               ON CONFLICT (user_id, task_id)
               DO UPDATE SET last_read_at = EXCLUDED.last_read_at
               WHERE task_read_receipts.last_read_at > EXCLUDED.last_read_at"#,
        )
        .bind(user_id)
        .bind(task_id)
        .bind(ended - chrono::Duration::milliseconds(1))
        .execute(&mut *tx)
        .await?
        .rows_affected(),
        None => sqlx::query("DELETE FROM task_read_receipts WHERE user_id = $1 AND task_id = $2")
            .bind(user_id)
            .bind(task_id)
            .execute(&mut *tx)
            .await?
            .rows_affected(),
    };
    if changed > 0 {
        moatless_core::change_feed::listing::record_change(&mut tx, task_id).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// See [`super::dao::TaskDao::get_read_receipts`].
pub(crate) async fn read_receipts(
    pool: &DbPool,
    user_id: &str,
    task_ids: &[String],
) -> Result<HashMap<String, DateTime<Utc>>, sqlx::Error> {
    if task_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let rows: Vec<(String, DateTime<Utc>)> = sqlx::query_as(
        r#"SELECT task_id, last_read_at
           FROM task_read_receipts
           WHERE user_id = $1 AND task_id = ANY($2)"#,
    )
    .bind(user_id)
    .bind(task_ids)
    .fetch_all(pool)
    .await?;

    Ok(rows.into_iter().collect())
}
