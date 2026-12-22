//! The pressured-Sandbox read against a real database: which rows still count
//! and which Tasks each names.

use moatless_workspaces::test_support::make_repository_row;
use sqlx::PgPool;

use super::TaskListing;
use crate::task::test_support::{make_task_row, seed_task};

const USER_1: &str = "11111111-1111-1111-1111-111111111111";

async fn seed(pool: &PgPool, task_ids: &[&str]) {
    let repo = make_repository_row("repo-1", USER_1);
    moatless_workspaces::compose::seed_repository(pool, &repo)
        .await
        .expect("seed repo");
    for task_id in task_ids {
        seed_task(pool, &make_task_row(task_id, USER_1))
            .await
            .expect("seed task");
    }
    run(pool, "UPDATE sandboxes SET desired_state = 'running'").await;
}

async fn run(pool: &PgPool, sql: &'static str) {
    sqlx::query(sql).execute(pool).await.expect(sql);
}

/// Each pressured Sandbox's Tasks, and whether memory and disk are short.
async fn read(pool: &PgPool) -> Vec<(Vec<String>, bool, bool)> {
    TaskListing::new(pool.clone())
        .pressured_sandboxes()
        .await
        .expect("read")
        .into_iter()
        .map(|found| {
            let pressure = found.pressure;
            (
                found.task_ids,
                pressure.memory.is_some(),
                pressure.disk.is_some(),
            )
        })
        .collect()
}

#[sqlx::test]
async fn a_shared_sandbox_is_one_entry_naming_its_open_tasks(pool: PgPool) {
    seed(&pool, &["a", "b", "calm", "closed"]).await;
    run(
        &pool,
        "UPDATE tasks SET sandbox_id = 'a' WHERE task_id IN ('b', 'closed')",
    )
    .await;
    run(
        &pool,
        "UPDATE tasks SET status = 'closed' WHERE task_id = 'closed'",
    )
    .await;
    run(
        &pool,
        "INSERT INTO sandbox_pressure (sandbox_id, disk_since, disk_used_bytes, disk_limit_bytes)
         VALUES ('a', NOW(), 95, 100)",
    )
    .await;

    let mut found = read(&pool).await;
    found[0].0.sort();
    assert_eq!(
        found,
        [(vec!["a".to_string(), "b".to_string()], false, true)]
    );
}

#[sqlx::test]
async fn a_stopped_sandbox_and_one_that_went_silent_stop_counting(pool: PgPool) {
    seed(&pool, &["a"]).await;
    run(
        &pool,
        "INSERT INTO sandbox_pressure
             (sandbox_id, memory_since, memory_used_bytes, memory_limit_bytes)
         VALUES ('a', NOW(), 95, 100)",
    )
    .await;
    assert_eq!(read(&pool).await, [(vec!["a".to_string()], true, false)]);

    run(&pool, "UPDATE sandboxes SET desired_state = 'stopped'").await;
    assert_eq!(read(&pool).await, []);

    run(&pool, "UPDATE sandboxes SET desired_state = 'running'").await;
    run(
        &pool,
        "UPDATE sandbox_pressure SET reported_at = NOW() - INTERVAL '4 minutes'",
    )
    .await;
    assert_eq!(read(&pool).await, []);
}
