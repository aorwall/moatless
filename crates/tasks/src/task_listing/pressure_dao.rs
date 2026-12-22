//! The Sandboxes under memory or disk pressure, with the open Tasks in each.

use chrono::{DateTime, Utc};

use moatless_core::db::DbPool;
use moatless_types::sandbox::{
    ResourcePressure, SANDBOX_PRESSURE_LEASE, SandboxDesiredState, SandboxPressure,
};
use moatless_types::task::TaskStatus;

use super::PressuredSandbox;

#[derive(sqlx::FromRow)]
struct Row {
    sandbox_id: String,
    task_ids: Vec<String>,
    memory_since: Option<DateTime<Utc>>,
    memory_used_bytes: Option<i64>,
    memory_limit_bytes: Option<i64>,
    oom_killed_at: Option<DateTime<Utc>>,
    disk_since: Option<DateTime<Utc>>,
    disk_used_bytes: Option<i64>,
    disk_limit_bytes: Option<i64>,
}

fn resource(
    since: Option<DateTime<Utc>>,
    used_bytes: Option<i64>,
    limit_bytes: Option<i64>,
) -> Option<ResourcePressure> {
    Some(ResourcePressure {
        since: since?,
        used_bytes: used_bytes?,
        limit_bytes: limit_bytes?,
    })
}

pub(super) async fn pressured_sandboxes(
    pool: &DbPool,
) -> Result<Vec<PressuredSandbox>, sqlx::Error> {
    let rows: Vec<Row> = sqlx::query_as(
        r#"SELECT p.sandbox_id,
                  array_agg(t.task_id ORDER BY t.created_at, t.task_id) AS task_ids,
                  p.memory_since, p.memory_used_bytes, p.memory_limit_bytes,
                  p.oom_killed_at,
                  p.disk_since, p.disk_used_bytes, p.disk_limit_bytes
           FROM sandbox_pressure p
           JOIN sandboxes s ON s.sandbox_id = p.sandbox_id
           JOIN tasks t ON t.sandbox_id = p.sandbox_id
           WHERE p.reported_at > NOW() - make_interval(secs => $1)
             AND s.desired_state = $2
             AND t.status = $3
           GROUP BY p.sandbox_id
           ORDER BY p.sandbox_id"#,
    )
    .bind(SANDBOX_PRESSURE_LEASE.as_secs_f64())
    .bind(SandboxDesiredState::Running.as_str())
    .bind(TaskStatus::Open.as_str())
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| PressuredSandbox {
            sandbox_id: row.sandbox_id,
            task_ids: row.task_ids,
            pressure: SandboxPressure {
                memory: resource(
                    row.memory_since,
                    row.memory_used_bytes,
                    row.memory_limit_bytes,
                ),
                oom_killed_at: row.oom_killed_at,
                disk: resource(row.disk_since, row.disk_used_bytes, row.disk_limit_bytes),
            },
        })
        .collect())
}
