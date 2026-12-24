//! A Task's task secrets go when it settles for everyone or closes, on the
//! write that settles or closes it, and not before.

use chrono::{Duration, Utc};
use sqlx::PgPool;

use crate::task::dao::{TaskDao, store_over};
use crate::task::models::{TaskPatch, TaskStatus, Visibility};
use crate::task::test_support::{make_task_row, seed_task};
use moatless_types::access_control::ScopeContext;
use moatless_workspaces::test_support::make_repository_row;

async fn seed(pool: &PgPool, task_id: &str) {
    if task_id == "t1" {
        let repo = make_repository_row("repo-1", "user-1");
        moatless_workspaces::compose::seed_repository(pool, &repo)
            .await
            .unwrap();
    }
    let mut row = make_task_row(task_id, "user-1");
    row.visibility = Visibility::Public;
    seed_task(pool, &row).await.unwrap();
    sqlx::query(
        "INSERT INTO secrets (id, scope, task_id, key, kind, lifetime, value_ciphertext, \
             encryption_nonce, encrypted_data_key, kms_key_id, created_by, updated_by) \
         VALUES ($1, 'task', $2, 'TOKEN', 'env', 'task', '\\x01', '\\x02', '\\x03', 'local', \
                 'user-1', 'user-1')",
    )
    .bind(format!("secret-{task_id}"))
    .bind(task_id)
    .execute(pool)
    .await
    .unwrap();
}

async fn secret_left(pool: &PgPool, task_id: &str) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM secrets WHERE task_id = $1)")
        .bind(task_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn removal_reason(pool: &PgPool, task_id: &str) -> Option<String> {
    sqlx::query_scalar(
        "SELECT result FROM secret_audit_events \
          WHERE scope_type = 'task' AND scope_id = $1 AND action = 'delete'",
    )
    .bind(task_id)
    .fetch_optional(pool)
    .await
    .unwrap()
}

#[sqlx::test]
async fn settling_removes_them_only_once_every_follower_has(pool: PgPool) {
    seed(&pool, "t1").await;
    let tasks = store_over(&pool);
    tasks.follow_task("user-1", "t1").await.unwrap();
    tasks.follow_task("user-2", "t1").await.unwrap();

    tasks.settle_task("user-1", "t1", Utc::now()).await.unwrap();
    assert!(secret_left(&pool, "t1").await, "user-2 still follows it");

    tasks.settle_task("user-2", "t1", Utc::now()).await.unwrap();
    assert!(!secret_left(&pool, "t1").await);
    assert_eq!(
        removal_reason(&pool, "t1").await.as_deref(),
        Some("settled")
    );
}

#[sqlx::test]
async fn the_reaper_settling_an_unfollowed_task_removes_them(pool: PgPool) {
    seed(&pool, "t1").await;
    let tasks = store_over(&pool);

    let now = Utc::now();
    assert!(
        tasks
            .auto_settle_task("t1", now, now - Duration::hours(1))
            .await
            .unwrap()
    );

    assert!(!secret_left(&pool, "t1").await);
}

#[sqlx::test]
async fn an_agents_settle_removes_them_when_it_settles_the_task(pool: PgPool) {
    seed(&pool, "t1").await;
    let tasks = store_over(&pool);
    tasks.follow_task("user-1", "t1").await.unwrap();
    tasks
        .set_auto_settle("user-1", "t1", false, Utc::now())
        .await
        .unwrap();

    tasks.request_agent_settle("t1", Utc::now()).await.unwrap();
    assert!(secret_left(&pool, "t1").await, "user-1 opted out");

    tasks
        .set_auto_settle("user-1", "t1", true, Utc::now())
        .await
        .unwrap();
    tasks.request_agent_settle("t1", Utc::now()).await.unwrap();
    assert!(!secret_left(&pool, "t1").await);
}

#[sqlx::test]
async fn closing_removes_them(pool: PgPool) {
    seed(&pool, "t1").await;
    seed(&pool, "t2").await;
    let tasks = store_over(&pool);
    #[expect(clippy::disallowed_methods, reason = "a test acting as the system")]
    let ctx = ScopeContext::system();

    tasks
        .update_task(
            "t1",
            &TaskPatch {
                status: Some(TaskStatus::Closed),
                ..Default::default()
            },
            &ctx,
        )
        .await
        .unwrap();
    tasks
        .update_status_if_not_closed("t2", TaskStatus::Closed, &ctx)
        .await
        .unwrap();

    for task_id in ["t1", "t2"] {
        assert!(!secret_left(&pool, task_id).await, "{task_id}");
        assert_eq!(
            removal_reason(&pool, task_id).await.as_deref(),
            Some("closed")
        );
    }
}

#[sqlx::test]
async fn a_rename_keeps_them(pool: PgPool) {
    seed(&pool, "t1").await;
    #[expect(clippy::disallowed_methods, reason = "a test acting as the system")]
    let ctx = ScopeContext::system();

    store_over(&pool)
        .update_task(
            "t1",
            &TaskPatch {
                name: Some("renamed".to_string()),
                ..Default::default()
            },
            &ctx,
        )
        .await
        .unwrap();

    assert!(secret_left(&pool, "t1").await);
}
