//! The task-response projection of Sandbox intent, read from `sandboxes`.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use moatless_core::db::DbPool;
use moatless_core::db_enum::decode_optional;

use super::models::{SandboxDesiredState, SandboxIntentView, sandbox_intent_epoch};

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
