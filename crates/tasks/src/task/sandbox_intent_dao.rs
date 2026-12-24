//! What a Task's `sandboxes` row says: the intent its response shows, and
//! whether a finished run releases it.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use moatless_core::db::DbPool;
use moatless_core::db_enum::decode_optional;

use super::models::{SandboxDesiredState, SandboxIntentView, TaskStatus, sandbox_intent_epoch};
use crate::inbox::InboxStatus;
use moatless_types::task::TurnStatus;

#[derive(sqlx::FromRow)]
struct SandboxIntentViewRow {
    task_id: String,
    started_at: Option<DateTime<Utc>>,
    desired_state: Option<String>,
    stop_reason: Option<String>,
    desired_state_updated_at: Option<DateTime<Utc>>,
}

/// Batch-load the task-response projection of Sandbox intent. A Task with no
/// Sandbox row returns converged Stopped at the no-intent epoch; `Lifecycle`
/// remains the sole *writer*.
pub(super) async fn load(
    pool: &DbPool,
    task_ids: &[String],
) -> Result<HashMap<String, SandboxIntentView>, sqlx::Error> {
    if task_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let rows: Vec<SandboxIntentViewRow> = sqlx::query_as(
        r#"SELECT t.task_id, s.started_at, s.desired_state, s.stop_reason,
                  s.desired_state_updated_at
           FROM tasks t
           LEFT JOIN sandboxes s ON s.sandbox_id = t.sandbox_id
           WHERE t.task_id = ANY($1)"#,
    )
    .bind(task_ids)
    .fetch_all(pool)
    .await?;

    rows.into_iter()
        .map(|row| {
            Ok((
                row.task_id,
                SandboxIntentView {
                    started_at: row.started_at,
                    desired_state: decode_optional("desired_state", row.desired_state)?
                        .unwrap_or(SandboxDesiredState::Stopped),
                    stop_reason: decode_optional("stop_reason", row.stop_reason)?,
                    desired_state_updated_at: row
                        .desired_state_updated_at
                        .unwrap_or_else(sandbox_intent_epoch),
                },
            ))
        })
        .collect()
}

/// See [`super::dao::TaskDao::sandbox_to_stop_when_done`].
pub(super) async fn to_stop_when_done(
    pool: &DbPool,
    task_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    // Three busy axes, read in one statement so none opens between
    // checks: any Member's running commands (idle reaper defers), an
    // `active` turn (redelivered completion racing a newer run), and a
    // message owed a turn. A `pending` one is owed whatever its age: one
    // queued behind the finished turn predates that turn's `ended_at`.
    sqlx::query_scalar(
        r#"
        SELECT s.sandbox_id
        FROM tasks t
        JOIN sandboxes s ON s.sandbox_id = t.sandbox_id
        WHERE t.task_id = $1
          AND (
                s.stop_when_done
                OR (
                      t.agent_settle_turn IS NOT NULL
                      AND t.auto_settled_at IS NOT NULL
                      AND NOT EXISTS (
                            SELECT 1 FROM task_follows f
                            WHERE f.task_id = t.task_id
                              AND f.settled_override IS DISTINCT FROM 'settled'
                      )
                )
          )
          AND NOT EXISTS (
                SELECT 1
                FROM task_running_commands r
                JOIN tasks m ON m.task_id = r.task_id
                WHERE m.sandbox_id = s.sandbox_id
                  AND r.running > 0
          )
          AND NOT EXISTS (
                SELECT 1
                FROM task_turns tt
                WHERE tt.task_id = t.task_id
                  AND tt.status = ANY($2)
          )
          AND NOT EXISTS (
                SELECT 1
                FROM task_inbox m
                WHERE m.task_id = t.task_id
                  AND (
                        m.status = $4
                        OR (m.status = $5 AND NOT EXISTS (
                              SELECT 1 FROM task_turns tt WHERE tt.task_id = t.task_id
                        ))
                        OR (m.status = $5 AND m.created_at > (
                              SELECT tt.ended_at
                              FROM task_turns tt
                              WHERE tt.task_id = t.task_id
                              ORDER BY tt.turn_number DESC
                              LIMIT 1
                        ))
                  )
          )
          AND NOT EXISTS (
                SELECT 1
                FROM tasks peer
                WHERE peer.sandbox_id = s.sandbox_id
                  AND peer.task_id <> t.task_id
                  AND peer.status = ANY($3)
          )
        "#,
    )
    .bind(task_id)
    .bind(&TurnStatus::OPEN_WIRE[..])
    .bind(&TaskStatus::LIVE_WIRE[..])
    .bind(InboxStatus::Pending.as_str())
    .bind(InboxStatus::Delivered.as_str())
    .fetch_optional(pool)
    .await
}
