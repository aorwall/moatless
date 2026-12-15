//! PostgreSQL tests for Loop Task failure streaks.

use chrono::Utc;
use sqlx::PgPool;
use uuid::Uuid;

use super::LoopFailures;
use crate::message::test_support::{queue_message, user_item};
use crate::task::test_support::seed_bare_task;

async fn seed_loop_task(pool: &PgPool, task_id: &str) {
    sqlx::query(
        "INSERT INTO loops (id, name, kind, scope, created_by) \
         VALUES ('loop-1', 'Alerts', 'manual', 'global', 'loop-user') ON CONFLICT DO NOTHING",
    )
    .execute(pool)
    .await
    .unwrap();
    seed_bare_task(pool, task_id, "open").await;
    sqlx::query("UPDATE tasks SET loop_id = 'loop-1' WHERE task_id = $1")
        .bind(task_id)
        .execute(pool)
        .await
        .unwrap();
}

async fn fail(failures: &LoopFailures, task_id: &str, error: &str) -> bool {
    failures
        .record_failure(task_id, error, Utc::now())
        .await
        .unwrap()
}

async fn streak_lengths(failures: &LoopFailures) -> Vec<(String, i32)> {
    failures
        .open_streaks(100)
        .await
        .unwrap()
        .into_iter()
        .map(|s| (s.task_id, s.failures))
        .collect()
}

#[sqlx::test]
async fn failures_count_until_a_turn_completes(pool: PgPool) {
    seed_loop_task(&pool, "t1").await;
    let failures = LoopFailures::new(pool);

    for n in 1..=50 {
        assert!(fail(&failures, "t1", &format!("error {n}")).await);
    }
    let streaks = failures.open_streaks(100).await.unwrap();
    assert_eq!(streaks.len(), 1);
    assert_eq!(streaks[0].failures, 50);
    assert_eq!(streaks[0].loop_id, "loop-1");
    assert_eq!(streaks[0].last_error, "error 50");

    assert!(failures.record_success("t1").await.unwrap());
    assert!(!failures.record_success("t1").await.unwrap());
    assert_eq!(streak_lengths(&failures).await, []);

    fail(&failures, "t1", "again").await;
    assert_eq!(streak_lengths(&failures).await, [("t1".to_string(), 1)]);
}

#[sqlx::test]
async fn a_task_no_loop_opened_or_a_closed_one_has_no_streak(pool: PgPool) {
    seed_bare_task(&pool, "plain", "open").await;
    seed_loop_task(&pool, "closed").await;
    sqlx::query("UPDATE tasks SET status = 'closed' WHERE task_id = 'closed'")
        .execute(&pool)
        .await
        .unwrap();
    let failures = LoopFailures::new(pool.clone());

    assert!(!fail(&failures, "plain", "boom").await);
    assert!(!fail(&failures, "closed", "boom").await);
    assert_eq!(streak_lengths(&failures).await, []);
}

#[sqlx::test]
async fn a_task_closed_mid_streak_drops_out_of_the_open_streaks(pool: PgPool) {
    seed_loop_task(&pool, "t1").await;
    let failures = LoopFailures::new(pool.clone());
    fail(&failures, "t1", "boom").await;

    sqlx::query("UPDATE tasks SET status = 'closed' WHERE task_id = 't1'")
        .execute(&pool)
        .await
        .unwrap();

    assert_eq!(streak_lengths(&failures).await, []);
}

#[sqlx::test]
async fn a_streak_counts_pending_items_and_those_a_failed_turn_took(pool: PgPool) {
    seed_loop_task(&pool, "t1").await;
    for text in ["handled", "failed into turn 2", "still pending"] {
        queue_message(&pool, user_item("t1", Uuid::new_v4(), text))
            .await
            .unwrap()
            .expect("queued");
    }
    for (turn, status, text) in [
        (1, "completed", "handled"),
        (2, "error", "failed into turn 2"),
    ] {
        sqlx::query("INSERT INTO task_turns (task_id, turn_number, status) VALUES ('t1', $1, $2)")
            .bind(turn)
            .bind(status)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE task_inbox SET status = 'delivered', delivered_at = NOW(), turn_number = $1 \
              WHERE task_id = 't1' AND text = $2",
        )
        .bind(turn)
        .bind(text)
        .execute(&pool)
        .await
        .unwrap();
    }
    let failures = LoopFailures::new(pool);
    fail(&failures, "t1", "boom").await;

    let streaks = failures.open_streaks(100).await.unwrap();

    assert_eq!(streaks[0].unhandled, 2);
}
