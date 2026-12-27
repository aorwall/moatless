//! Database tests for the two wakes nobody asked for: `dao::stranded`, which the
//! reaper reads, and `dao::members_awaiting_dispatch`, which the reconciler reads.

use chrono::{Duration, Utc};
use sqlx::PgPool;
use uuid::Uuid;

use super::dao;
use crate::message::test_support::{queue_message, user_item};
use crate::task::test_support::seed_bare_task;

/// Seed an open Task holding one pending item sent `minutes_ago`.
async fn seed_waiting(pool: &PgPool, task_id: &str, minutes_ago: i64) {
    seed_bare_task(pool, task_id, "open").await;
    queue_message(pool, user_item(task_id, Uuid::new_v4(), "hello"))
        .await
        .unwrap()
        .expect("queued");
    sqlx::query(
        "UPDATE task_inbox SET created_at = NOW() - make_interval(mins => $2) WHERE task_id = $1",
    )
    .bind(task_id)
    .bind(i32::try_from(minutes_ago).unwrap())
    .execute(pool)
    .await
    .unwrap();
}

async fn set_sandbox(pool: &PgPool, task_id: &str, desired_state: &str, stop_reason: Option<&str>) {
    sqlx::query("UPDATE sandboxes SET desired_state = $2, stop_reason = $3 WHERE sandbox_id = $1")
        .bind(task_id)
        .bind(desired_state)
        .bind(stop_reason)
        .execute(pool)
        .await
        .unwrap();
}

async fn stranded_ids(pool: &PgPool) -> Vec<String> {
    dao::stranded(pool, Utc::now() - Duration::minutes(10))
        .await
        .unwrap()
        .into_iter()
        .map(|(task_id, _)| task_id)
        .collect()
}

#[sqlx::test]
async fn an_old_item_on_a_live_or_reaped_sandbox_is_stranded(pool: PgPool) {
    seed_waiting(&pool, "t-running", 30).await;
    set_sandbox(&pool, "t-running", "running", None).await;
    seed_waiting(&pool, "t-reaped", 20).await;
    set_sandbox(&pool, "t-reaped", "stopped", Some("idle_reaper")).await;

    assert_eq!(stranded_ids(&pool).await, ["t-running", "t-reaped"]);
}

#[sqlx::test]
async fn a_fresh_item_is_not_stranded(pool: PgPool) {
    seed_waiting(&pool, "t1", 2).await;
    set_sandbox(&pool, "t1", "running", None).await;

    assert!(stranded_ids(&pool).await.is_empty());
}

#[sqlx::test]
async fn an_item_an_open_turn_will_take_is_not_stranded(pool: PgPool) {
    seed_waiting(&pool, "t1", 30).await;
    set_sandbox(&pool, "t1", "running", None).await;
    sqlx::query("INSERT INTO task_turns (task_id, turn_number, status) VALUES ('t1', 1, 'active')")
        .execute(&pool)
        .await
        .unwrap();

    assert!(stranded_ids(&pool).await.is_empty());
}

#[sqlx::test]
async fn a_deliberate_stop_or_an_errored_task_is_left_waiting(pool: PgPool) {
    for (task_id, reason) in [
        ("t-user", "user"),
        ("t-crash", "error"),
        ("t-cleanup", "cleanup"),
    ] {
        seed_waiting(&pool, task_id, 30).await;
        set_sandbox(&pool, task_id, "stopped", Some(reason)).await;
    }
    seed_waiting(&pool, "t-removed", 30).await;
    set_sandbox(&pool, "t-removed", "removed", Some("system")).await;
    seed_waiting(&pool, "t-errored", 30).await;
    set_sandbox(&pool, "t-errored", "running", None).await;
    sqlx::query("UPDATE tasks SET status = 'error' WHERE task_id = 't-errored'")
        .execute(&pool)
        .await
        .unwrap();

    assert!(stranded_ids(&pool).await.is_empty());
}

/// Seed an open Task whose stopped Sandbox cut its only turn off `minutes_ago`.
async fn seed_cut_off(pool: &PgPool, task_id: &str, stop_reason: &str, minutes_ago: i32) {
    seed_bare_task(pool, task_id, "open").await;
    set_sandbox(pool, task_id, "stopped", Some(stop_reason)).await;
    sqlx::query(
        "UPDATE sandboxes SET desired_state_updated_at = NOW() - make_interval(mins => $2, secs => 3) \
         WHERE sandbox_id = $1",
    )
    .bind(task_id)
    .bind(minutes_ago)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO task_turns (task_id, turn_number, status, interrupted_at) \
         VALUES ($1, 1, 'interrupted', NOW() - make_interval(mins => $2))",
    )
    .bind(task_id)
    .bind(minutes_ago)
    .execute(pool)
    .await
    .unwrap();
}

/// Regression: a turn that started as its Sandbox was being stopped stayed
/// `interrupted` until a person wrote again.
#[sqlx::test]
async fn a_turn_a_system_or_idle_stop_cut_off_is_stranded(pool: PgPool) {
    seed_cut_off(&pool, "t-system", "system", 30).await;
    seed_cut_off(&pool, "t-reaped", "idle_reaper", 20).await;

    assert_eq!(stranded_ids(&pool).await, ["t-system", "t-reaped"]);
}

#[sqlx::test]
async fn a_cut_off_turn_nothing_should_resume_is_not_stranded(pool: PgPool) {
    seed_cut_off(&pool, "t-user", "user", 30).await;
    seed_cut_off(&pool, "t-fresh", "system", 2).await;
    seed_cut_off(&pool, "t-ancient", "system", 3 * 24 * 60).await;

    seed_cut_off(&pool, "t-closed", "system", 30).await;
    sqlx::query("UPDATE tasks SET status = 'closed' WHERE task_id = 't-closed'")
        .execute(&pool)
        .await
        .unwrap();

    seed_cut_off(&pool, "t-superseded", "system", 30).await;
    sqlx::query(
        "INSERT INTO task_turns (task_id, turn_number, status) VALUES ('t-superseded', 2, 'completed')",
    )
    .execute(&pool)
    .await
    .unwrap();

    // The pod that was to recover this one came and went.
    seed_cut_off(&pool, "t-stopped-again", "idle_reaper", 30).await;
    sqlx::query(
        "UPDATE sandboxes SET desired_state_updated_at = NOW() WHERE sandbox_id = 't-stopped-again'",
    )
    .execute(&pool)
    .await
    .unwrap();

    assert!(stranded_ids(&pool).await.is_empty());
}

/// Seed an open Task on a running Sandbox whose only turn ended 15 minutes ago
/// as `stopped`, with one `stopped` event per source, and an item sent
/// `minutes_ago`, to the queue or to steer.
async fn seed_stopped(
    pool: &PgPool,
    task_id: &str,
    sources: &[&str],
    queue: bool,
    minutes_ago: i64,
) {
    seed_waiting(pool, task_id, minutes_ago).await;
    set_sandbox(pool, task_id, "running", None).await;
    if queue {
        sqlx::query(
            "UPDATE task_inbox SET delivery_options = delivery_options || '{\"queue\": true}' \
             WHERE task_id = $1",
        )
        .bind(task_id)
        .execute(pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO task_turns (task_id, turn_number, status, ended_at) \
         VALUES ($1, 1, 'stopped', NOW() - INTERVAL '15 minutes')",
    )
    .bind(task_id)
    .execute(pool)
    .await
    .unwrap();
    for (n, source) in sources.iter().enumerate() {
        sqlx::query(
            "INSERT INTO task_events (event_id, task_id, type, sub_type, turn_number, payload, timestamp) \
             VALUES ($1 || $2::text, $1, 'agent', 'stopped', 1, jsonb_build_object('source', $3::text), '')",
        )
        .bind(task_id)
        .bind(n.to_string())
        .bind(source)
        .execute(pool)
        .await
        .unwrap();
    }
}

/// Which of `task_ids` the reaper and the reconciler each wake.
async fn woken(pool: &PgPool, task_ids: &[&str]) -> (Vec<String>, Vec<String>) {
    let mut reconciled = Vec::new();
    for task_id in task_ids {
        reconciled.extend(dao::members_awaiting_dispatch(pool, task_id).await.unwrap());
    }
    let mut reaped = stranded_ids(pool).await;
    reaped.sort();
    reconciled.sort();
    (reaped, reconciled)
}

#[sqlx::test]
async fn a_queue_a_persons_stop_left_waiting_stays_waiting(pool: PgPool) {
    seed_stopped(&pool, "t-user", &["user"], true, 30).await;
    // The idle reaper stopping the Sandbox later logs its own stop.
    seed_stopped(&pool, "t-reaped", &["user", "idle_reaper"], true, 30).await;
    set_sandbox(&pool, "t-reaped", "stopped", Some("idle_reaper")).await;
    // No event names who stopped it.
    seed_stopped(&pool, "t-unnamed", &[], true, 30).await;

    let (reaped, reconciled) = woken(&pool, &["t-user", "t-reaped", "t-unnamed"]).await;
    assert!(reaped.is_empty(), "the reaper wakes {reaped:?}");
    assert!(reconciled.is_empty(), "the reconciler wakes {reconciled:?}");
}

#[sqlx::test]
async fn a_queue_no_person_stopped_is_still_woken_for(pool: PgPool) {
    let tasks = ["t-steer", "t-system", "t-time"];
    seed_stopped(&pool, "t-system", &["system"], true, 30).await;
    seed_stopped(&pool, "t-time", &["time_limit"], true, 30).await;
    // Sent to the running turn, not to wait it out.
    seed_stopped(&pool, "t-steer", &["user"], false, 30).await;

    let (reaped, reconciled) = woken(&pool, &tasks).await;
    assert_eq!(reaped, tasks);
    assert_eq!(reconciled, tasks);
}

#[sqlx::test]
async fn a_message_queued_after_the_stop_is_woken_for(pool: PgPool) {
    seed_stopped(&pool, "t1", &["user"], true, 12).await;

    let (reaped, reconciled) = woken(&pool, &["t1"]).await;
    assert_eq!(reaped, ["t1"]);
    assert_eq!(reconciled, ["t1"]);
}

/// The person sent again and that turn failed, so the Stop is not the last word.
#[sqlx::test]
async fn a_later_turn_ends_the_hold(pool: PgPool) {
    seed_stopped(&pool, "t1", &["user"], true, 30).await;
    sqlx::query(
        "INSERT INTO task_turns (task_id, turn_number, status, ended_at) \
         VALUES ('t1', 2, 'error', NOW())",
    )
    .execute(&pool)
    .await
    .unwrap();

    let (reaped, reconciled) = woken(&pool, &["t1"]).await;
    assert_eq!(reaped, ["t1"]);
    assert_eq!(reconciled, ["t1"]);
}
