//! The `loop_task_failures` rows [`super::loop_failures::LoopFailures`] reads
//! and writes.

use chrono::{DateTime, Utc};
use moatless_core::db::DbPool;
use moatless_types::task::{TaskStatus, TurnStatus};

use super::loop_failures::FailureStreak;
use crate::inbox::InboxStatus;

/// Count one failure on `task_id` when it is an open Loop Task. `false` when
/// it is not, and nothing was written.
pub(super) async fn count_failure(
    pool: &DbPool,
    task_id: &str,
    error: &str,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    let counted = sqlx::query!(
        r#"INSERT INTO loop_task_failures
               (task_id, failures, last_error, first_failed_at, last_failed_at)
           SELECT task_id, 1, $2, $3, $3 FROM tasks
            WHERE task_id = $1 AND loop_id IS NOT NULL AND status <> $4
           ON CONFLICT (task_id) DO UPDATE
              SET failures = loop_task_failures.failures + 1,
                  last_error = EXCLUDED.last_error,
                  last_failed_at = EXCLUDED.last_failed_at"#,
        task_id,
        error,
        now,
        TaskStatus::Closed.as_str(),
    )
    .execute(pool)
    .await?;
    Ok(counted.rows_affected() == 1)
}

/// Delete `task_id`'s streak. `false` when it had none.
pub(super) async fn end_streak(pool: &DbPool, task_id: &str) -> Result<bool, sqlx::Error> {
    let ended = sqlx::query!("DELETE FROM loop_task_failures WHERE task_id = $1", task_id)
        .execute(pool)
        .await?;
    Ok(ended.rows_affected() == 1)
}

/// The streaks of open Tasks, longest first, at most `limit`. Each counts its
/// unhandled messages: pending ones, and those delivered into a turn after
/// the Task's last completed one.
pub(super) async fn open_streaks(
    pool: &DbPool,
    limit: i64,
) -> Result<Vec<FailureStreak>, sqlx::Error> {
    sqlx::query_as!(
        FailureStreak,
        r#"SELECT f.task_id, t.loop_id AS "loop_id!", f.failures, f.last_error,
                  f.first_failed_at,
                  (SELECT COUNT(*) FROM task_inbox i
                    WHERE i.task_id = f.task_id
                      AND (i.status = $3
                           OR (i.status = $4
                               AND i.turn_number > COALESCE(
                                   (SELECT MAX(tt.turn_number) FROM task_turns tt
                                     WHERE tt.task_id = f.task_id AND tt.status = $5), 0)))
                  ) AS "unhandled!"
             FROM loop_task_failures f
             JOIN tasks t ON t.task_id = f.task_id
            WHERE t.status <> $2 AND t.loop_id IS NOT NULL
            ORDER BY f.failures DESC, f.task_id
            LIMIT $1"#,
        limit,
        TaskStatus::Closed.as_str(),
        InboxStatus::Pending.as_str(),
        InboxStatus::Delivered.as_str(),
        TurnStatus::Completed.as_str(),
    )
    .fetch_all(pool)
    .await
}
