#![cfg(feature = "db-tests")]
#![expect(clippy::unwrap_used, reason = "tests fail by panicking")]
//! The reaper's auto-close leaves a Task as every other close does.

use moatless_backend::reaper::auto_close_task;
use moatless_tasks::task::relations::{TaskRelation, TaskRelationType};
use moatless_tasks::task::test_support as task_fixtures;
use moatless_workspaces::compose;
use sqlx::PgPool;

use crate::common::{make_repository_row, make_task_row, test_app_state};

async fn status(pool: &PgPool, task_id: &str) -> String {
    sqlx::query_scalar("SELECT status FROM tasks WHERE task_id = $1")
        .bind(task_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn auto_close_takes_the_side_chats_and_the_pending_messages(pool: PgPool) {
    compose::seed_repository(&pool, &make_repository_row("repo-1", "user-1"))
        .await
        .unwrap();
    for task_id in ["task-settled", "task-side", "task-fork"] {
        task_fixtures::seed_task(&pool, &make_task_row(task_id, "user-1"))
            .await
            .unwrap();
    }
    for (fork, side_chat) in [("task-side", true), ("task-fork", false)] {
        let relation = TaskRelation::new(
            fork,
            "task-settled",
            TaskRelationType::ForkedFrom,
            serde_json::json!({ "side_chat": side_chat }),
        );
        task_fixtures::seed_relation(&pool, &relation)
            .await
            .unwrap();
    }
    sqlx::query(
        "INSERT INTO task_inbox (id, task_id, text, origin) \
         VALUES (gen_random_uuid(), 'task-settled', 'unread', 'system')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let state = test_app_state(pool.clone());

    assert!(auto_close_task(&state.task_closer, "task-settled").await);

    assert_eq!(status(&pool, "task-settled").await, "closed");
    assert_eq!(status(&pool, "task-side").await, "closed");
    assert_eq!(status(&pool, "task-fork").await, "open");
    let message: String =
        sqlx::query_scalar("SELECT status FROM task_inbox WHERE task_id = 'task-settled'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(message, "cancelled");
}

/// The reaper goes on to the next Task, so a failure answers `false` rather
/// than propagating.
#[sqlx::test]
async fn a_failed_auto_close_is_only_reported(pool: PgPool) {
    let state = test_app_state(pool.clone());
    assert!(!auto_close_task(&state.task_closer, "task-vanished").await);

    pool.close().await;
    assert!(!auto_close_task(&state.task_closer, "task-unreadable").await);
}
