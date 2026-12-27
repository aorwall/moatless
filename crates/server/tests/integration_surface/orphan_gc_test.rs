#![cfg(feature = "db-tests")]
#![expect(clippy::unwrap_used, reason = "tests fail by panicking")]
//! The reaper's orphan pass over a Sandbox whose Members are deleted one by one.

use std::collections::HashSet;

use moatless_backend::reaper::orphaned_sandbox_ids;
use moatless_backend::state::AppState;
use moatless_tasks::task::test_support as task_fixtures;
use moatless_types::access_control::ScopeContext;
use moatless_workspaces::compose;
use sqlx::PgPool;

use crate::common::{make_repository_row, make_task_row, test_app_state};

async fn orphans(state: &AppState) -> Vec<String> {
    orphaned_sandbox_ids(&state.tasks, HashSet::from(["task-founder".to_string()])).await
}

async fn delete(state: &AppState, task_id: &str) {
    let owner = ScopeContext::user("user-1");
    assert!(state.tasks.delete_task(task_id, &owner).await.unwrap());
}

/// Regression: the pass read the Sandbox's id as a Task's, so deleting the Task
/// that created a Sandbox took the resources its other Members ran on.
#[sqlx::test]
async fn resources_outlive_the_founding_task_until_the_last_member_goes(pool: PgPool) {
    compose::seed_repository(&pool, &make_repository_row("repo-1", "user-1"))
        .await
        .unwrap();
    task_fixtures::seed_task(&pool, &make_task_row("task-founder", "user-1"))
        .await
        .unwrap();
    let mut joined = make_task_row("task-joined", "user-1");
    joined.sandbox_id = Some("task-founder".to_string());
    task_fixtures::seed_task(&pool, &joined).await.unwrap();
    let state = test_app_state(pool);
    assert!(orphans(&state).await.is_empty());

    delete(&state, "task-founder").await;
    assert!(
        orphans(&state).await.is_empty(),
        "the joined Member still runs in the Sandbox"
    );

    delete(&state, "task-joined").await;
    assert_eq!(orphans(&state).await, ["task-founder"]);
}

#[sqlx::test]
async fn a_failed_lookup_orphans_nothing(pool: PgPool) {
    let state = test_app_state(pool.clone());
    pool.close().await;
    assert!(orphans(&state).await.is_empty());
}
