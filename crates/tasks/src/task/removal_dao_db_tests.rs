//! PostgreSQL tests for what a Task delete removes and which Tasks expire.

use sqlx::PgPool;

use super::expired_task_ids;
use crate::message::test_support::seed_agent_line;
use crate::task::dao::{TaskDao, store_over};
use crate::task::test_support::{make_task_row, seed_task};
use moatless_types::access_control::ScopeContext;
use moatless_workspaces::test_support::make_repository_row;

async fn seed_repo(pool: &PgPool) {
    moatless_workspaces::compose::seed_repository(pool, &make_repository_row("repo-1", "user-1"))
        .await
        .expect("seed repo");
}

/// Seeds `task_id` with an agent line, an event and a turn; returns the line's
/// trajectory event id.
async fn seed_task_with_transcript(pool: &PgPool, task_id: &str) -> uuid::Uuid {
    seed_task(pool, &make_task_row(task_id, "user-1"))
        .await
        .expect("seed task");
    let event = seed_agent_line(
        pool,
        task_id,
        &format!("{task_id}-session"),
        Some(1),
        "done",
    )
    .await;
    sqlx::query(
        "INSERT INTO task_events (event_id, task_id, type, sub_type, \"timestamp\")
         VALUES ($1 || '-ev', $1, 'agent', 'completed', '2026-01-01T00:00:00Z')",
    )
    .bind(task_id)
    .execute(pool)
    .await
    .expect("seed event");
    sqlx::query("INSERT INTO task_turns (task_id, turn_number) VALUES ($1, 1)")
        .bind(task_id)
        .execute(pool)
        .await
        .expect("seed turn");
    event
}

async fn count(pool: &PgPool, sql: &str, task_id: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(task_id)
        .fetch_one(pool)
        .await
        .expect("count")
}

#[sqlx::test]
async fn a_deleted_task_leaves_no_transcript(pool: PgPool) {
    seed_repo(&pool).await;
    seed_task_with_transcript(&pool, "task-1").await;

    let deleted = store_over(&pool)
        .delete_task("task-1", &ScopeContext::user("user-1"))
        .await
        .expect("delete");

    assert!(deleted);
    for sql in [
        "SELECT count(*) FROM task_events WHERE task_id = $1",
        "SELECT count(*) FROM task_turns WHERE task_id = $1",
        "SELECT count(*) FROM conversation_messages WHERE task_id = $1",
        "SELECT count(*) FROM trajectory_sessions WHERE task_id = $1",
        "SELECT count(*) FROM trajectory_events e JOIN trajectory_sessions s
           ON s.id = e.session_id WHERE s.task_id = $1",
    ] {
        assert_eq!(count(&pool, sql, "task-1").await, 0, "{sql}");
    }
    let orphans: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM trajectory_events e
          WHERE NOT EXISTS (SELECT 1 FROM trajectory_sessions s WHERE s.id = e.session_id)",
    )
    .fetch_one(&pool)
    .await
    .expect("orphans");
    assert_eq!(orphans, 0);
}

/// The savepoint branch: a fork's session points into the deleted task's
/// trajectory, so the trajectory stays and the task delete still commits.
#[sqlx::test]
async fn a_forked_trajectory_survives_its_source_task(pool: PgPool) {
    seed_repo(&pool).await;
    let source_event = seed_task_with_transcript(&pool, "task-1").await;
    seed_task_with_transcript(&pool, "task-fork").await;
    sqlx::query(
        "UPDATE trajectory_sessions SET forked_from_event_id = $1 WHERE task_id = 'task-fork'",
    )
    .bind(source_event)
    .execute(&pool)
    .await
    .expect("fork");

    let deleted = store_over(&pool)
        .delete_task("task-1", &ScopeContext::user("user-1"))
        .await
        .expect("delete");

    assert!(deleted);
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM tasks WHERE task_id = $1",
            "task-1"
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM task_events WHERE task_id = $1",
            "task-1"
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM trajectory_sessions WHERE task_id = $1",
            "task-1"
        )
        .await,
        1
    );
}

async fn seed_aged(pool: &PgPool, task_id: &str, status: &str, closed_days_ago: Option<i32>) {
    seed_task(pool, &make_task_row(task_id, "user-1"))
        .await
        .expect("seed task");
    sqlx::query(
        "UPDATE tasks SET status = $2,
                closed_at = now() - make_interval(days => $3)
          WHERE task_id = $1",
    )
    .bind(task_id)
    .bind(status)
    .bind(closed_days_ago)
    .execute(pool)
    .await
    .expect("age task");
}

#[sqlx::test]
async fn only_tasks_closed_past_the_retention_expire(pool: PgPool) {
    seed_repo(&pool).await;
    seed_aged(&pool, "closed-old", "closed", Some(400)).await;
    seed_aged(&pool, "closed-recent", "closed", Some(10)).await;
    seed_aged(&pool, "open-old", "open", Some(400)).await;
    seed_aged(&pool, "closed-no-time", "closed", None).await;
    seed_aged(&pool, "closed-failing", "closed", Some(500)).await;

    let ids = expired_task_ids(&pool, 365, 100, &["closed-failing".to_string()])
        .await
        .expect("list");

    assert_eq!(ids, vec!["closed-old".to_string()]);
}
