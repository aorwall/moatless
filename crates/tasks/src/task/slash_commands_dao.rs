//! The `task_slash_commands` rows [`super::slash_commands::SlashCommandReports`]
//! reads and writes.

use moatless_core::db::DbPool;
use moatless_types::agent::Harness;
use serde_json::Value;
use sqlx::types::Json;

use super::slash_commands::ReportedSlashCommand;

/// How long [`newest`] may run: it serves every provider refresh, and a menu
/// that times out falls back to its baseline rather than stalling the refresh.
const NEWEST_STATEMENT_TIMEOUT: &str = "2s";

pub(super) async fn upsert(
    pool: &DbPool,
    task_id: &str,
    harness: Harness,
    commands: &[ReportedSlashCommand],
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO task_slash_commands (task_id, harness, commands, reported_at) \
             VALUES ($1, $2, $3, now()) \
             ON CONFLICT (task_id, harness) DO UPDATE \
             SET commands = EXCLUDED.commands, reported_at = EXCLUDED.reported_at",
    )
    .bind(task_id)
    .bind(harness.as_str())
    .bind(Json(commands))
    .execute(pool)
    .await?;
    Ok(())
}

/// One row per harness: `task_id`'s own when it has one, else the newest of
/// `user_id`'s Tasks in `workspace_id`.
pub(super) async fn newest(
    pool: &DbPool,
    workspace_id: &str,
    task_id: Option<&str>,
    user_id: &str,
) -> Result<Vec<(String, Value)>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT set_config('statement_timeout', $1, true)")
        .bind(NEWEST_STATEMENT_TIMEOUT)
        .execute(&mut *tx)
        .await?;
    let rows = sqlx::query_as(
        "SELECT DISTINCT ON (s.harness) s.harness, s.commands \
           FROM task_slash_commands s JOIN tasks t ON t.task_id = s.task_id \
          WHERE t.workspace_id = $1 \
            AND (s.task_id = $2 OR COALESCE(t.owner_user_id, t.created_by) = $3) \
          ORDER BY s.harness, s.task_id IS NOT DISTINCT FROM $2 DESC, s.reported_at DESC",
    )
    .bind(workspace_id)
    .bind(task_id)
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(rows)
}
