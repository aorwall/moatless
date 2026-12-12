//! Rows a Task delete removes outside the tables that cascade from `tasks`,
//! and the Tasks past their retention.

use sqlx::PgConnection;
use sqlx::error::ErrorKind;
use tracing::warn;

/// Record a deleted Task on the listing feed, and each of its `parents` (read
/// before the delete) so their child counts and Waiting state are re-read.
/// Last in the transaction, per `record_change`'s rule.
pub(super) async fn record_deletion(
    tx: &mut PgConnection,
    task_id: &str,
    parents: &[String],
) -> Result<(), sqlx::Error> {
    moatless_core::change_feed::listing::record_change(tx, task_id).await?;
    for parent in parents {
        moatless_core::change_feed::listing::record_change(tx, parent).await?;
    }
    Ok(())
}

/// Delete `task_id`'s events and turns, and its
/// trajectory unless another Task's fork still points into it.
pub(super) async fn delete_transcript(
    tx: &mut PgConnection,
    task_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM task_events WHERE task_id = $1")
        .bind(task_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM task_turns WHERE task_id = $1")
        .bind(task_id)
        .execute(&mut *tx)
        .await?;

    // A savepoint: a fork's session and `task_forks` row reference this
    // Task's trajectory events, and that history is the fork's too.
    let mut savepoint = sqlx::Connection::begin(&mut *tx).await?;
    match delete_trajectory(&mut savepoint, task_id).await {
        Ok(()) => savepoint.commit().await,
        Err(sqlx::Error::Database(e)) if e.kind() == ErrorKind::ForeignKeyViolation => {
            savepoint.rollback().await?;
            warn!(
                task_id,
                "Kept the trajectory of a deleted task: a fork points into it"
            );
            Ok(())
        }
        Err(e) => Err(e),
    }
}

async fn delete_trajectory(tx: &mut PgConnection, task_id: &str) -> Result<(), sqlx::Error> {
    // The sessions point at their own events.
    sqlx::query(
        "UPDATE trajectory_sessions
            SET last_event_id = NULL, parent_event_id = NULL,
                forked_from_event_id = NULL, transcoded_from_event_id = NULL
          WHERE task_id = $1",
    )
    .bind(task_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "DELETE FROM trajectory_events
          WHERE session_id IN (SELECT id FROM trajectory_sessions WHERE task_id = $1)",
    )
    .bind(task_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM trajectory_sessions WHERE task_id = $1")
        .bind(task_id)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

/// Closed Tasks whose `closed_at` is more than `retention_days` days ago,
/// oldest first, at most `limit`, leaving out `skip`.
pub(super) async fn expired_task_ids(
    pool: &moatless_core::db::DbPool,
    retention_days: u64,
    limit: i64,
    skip: &[String],
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT task_id FROM tasks
          WHERE status = $4 AND closed_at < now() - make_interval(days => $1)
            AND task_id <> ALL($3)
          ORDER BY closed_at
          LIMIT $2",
    )
    .bind(i32::try_from(retention_days).unwrap_or(i32::MAX))
    .bind(limit)
    .bind(skip)
    .bind(moatless_types::task::TaskStatus::Closed.as_str())
    .fetch_all(pool)
    .await
}

#[cfg(all(test, feature = "db-tests"))]
#[path = "removal_dao_db_tests.rs"]
mod removal_dao_db_tests;
