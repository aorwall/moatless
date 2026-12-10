//! PostgreSQL tests for the viewer's pin and their order keys on `task_follows`.

use chrono::{DateTime, Duration, Utc};
use sqlx::PgPool;

use crate::task::dao::{TaskDao, store_over};
use crate::task::pin_dao::OrderSlot;
use crate::task::test_support::{follow_state, make_task_row, seed_task};
use moatless_workspaces::test_support::make_repository_row;

async fn seed_repo(pool: &PgPool, user_id: &str) {
    moatless_workspaces::compose::seed_repository(pool, &make_repository_row("repo-1", user_id))
        .await
        .expect("seed repo");
}

async fn pin_state(
    pool: &PgPool,
    user_id: &str,
    task_id: &str,
) -> (Option<DateTime<Utc>>, Option<String>, Option<String>) {
    sqlx::query_as(
        r#"SELECT pinned_at, pin_order_key, active_order_key
           FROM task_follows
           WHERE user_id = $1 AND task_id = $2"#,
    )
    .bind(user_id)
    .bind(task_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Pinning puts the thread on top now, so a settle and a snooze it outranks
/// are spent; a repeated pin keeps the slot the user already arranged.
#[sqlx::test]
async fn pin_unsettles_and_unsnoozes_and_a_repin_keeps_its_slot(pool: PgPool) {
    let user = "user-1";
    seed_repo(&pool, user).await;
    seed_task(&pool, &make_task_row("task-pin", user))
        .await
        .unwrap();
    let repo = store_over(&pool);
    repo.follow_task(user, "task-pin").await.unwrap();
    repo.settle_task(user, "task-pin", Utc::now())
        .await
        .unwrap();
    repo.snooze_task(
        user,
        "task-pin",
        Utc::now() + Duration::hours(1),
        Utc::now(),
    )
    .await
    .unwrap();

    repo.pin_task(user, "task-pin", Some("a0".to_string()), Utc::now())
        .await
        .unwrap();
    let (settled_override, settled_at, snoozed_until, snoozed_at) =
        follow_state(&pool, user, "task-pin").await.unwrap();
    assert_eq!(settled_override.as_deref(), Some("active"));
    assert_eq!((settled_at, snoozed_until, snoozed_at), (None, None, None));
    let (pinned_at, pin_order_key, _) = pin_state(&pool, user, "task-pin").await;
    assert!(pinned_at.is_some());
    assert_eq!(pin_order_key.as_deref(), Some("a0"));

    repo.pin_task(user, "task-pin", Some("b0".to_string()), Utc::now())
        .await
        .unwrap();
    assert_eq!(
        pin_state(&pool, user, "task-pin").await,
        (pinned_at, Some("a0".to_string()), None)
    );

    repo.set_order_key(user, "task-pin", OrderSlot::Pinned, "a5")
        .await
        .unwrap();
    repo.set_order_key(user, "task-pin", OrderSlot::Active, "Zz")
        .await
        .unwrap();
    assert_eq!(
        pin_state(&pool, user, "task-pin").await,
        (pinned_at, Some("a5".to_string()), Some("Zz".to_string()))
    );

    repo.unpin_task(user, "task-pin").await.unwrap();
    assert_eq!(
        pin_state(&pool, user, "task-pin").await,
        (None, None, Some("Zz".to_string()))
    );
}

#[sqlx::test]
async fn settle_drops_the_pin_and_both_slots(pool: PgPool) {
    let user = "user-1";
    seed_repo(&pool, user).await;
    seed_task(&pool, &make_task_row("task-pin-settle", user))
        .await
        .unwrap();
    let repo = store_over(&pool);
    repo.follow_task(user, "task-pin-settle").await.unwrap();
    repo.pin_task(user, "task-pin-settle", Some("a0".to_string()), Utc::now())
        .await
        .unwrap();
    repo.set_order_key(user, "task-pin-settle", OrderSlot::Active, "Zz")
        .await
        .unwrap();

    repo.settle_task(user, "task-pin-settle", Utc::now())
        .await
        .unwrap();

    assert_eq!(
        pin_state(&pool, user, "task-pin-settle").await,
        (None, None, None)
    );
    let (settled_override, ..) = follow_state(&pool, user, "task-pin-settle").await.unwrap();
    assert_eq!(settled_override.as_deref(), Some("settled"));
}

async fn active_order_at(pool: &PgPool, user_id: &str, task_id: &str) -> Option<DateTime<Utc>> {
    sqlx::query_scalar(
        "SELECT active_order_at FROM task_follows WHERE user_id = $1 AND task_id = $2",
    )
    .bind(user_id)
    .bind(task_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[sqlx::test]
async fn every_active_move_is_stamped_and_settling_drops_the_stamp(pool: PgPool) {
    let user = "user-1";
    seed_repo(&pool, user).await;
    seed_task(&pool, &make_task_row("task-moved", user))
        .await
        .unwrap();
    let repo = store_over(&pool);
    repo.follow_task(user, "task-moved").await.unwrap();
    assert_eq!(active_order_at(&pool, user, "task-moved").await, None);

    repo.set_order_key(user, "task-moved", OrderSlot::Active, "Zz")
        .await
        .unwrap();
    let first = active_order_at(&pool, user, "task-moved").await.unwrap();
    repo.set_order_key(user, "task-moved", OrderSlot::Active, "Zz")
        .await
        .unwrap();
    assert!(active_order_at(&pool, user, "task-moved").await.unwrap() > first);

    repo.set_order_key(user, "task-moved", OrderSlot::Pinned, "a0")
        .await
        .unwrap();
    repo.settle_task(user, "task-moved", Utc::now())
        .await
        .unwrap();
    assert_eq!(active_order_at(&pool, user, "task-moved").await, None);

    seed_task(&pool, &make_task_row("task-idle", user))
        .await
        .unwrap();
    repo.follow_task(user, "task-idle").await.unwrap();
    repo.set_order_key(user, "task-idle", OrderSlot::Active, "Zz")
        .await
        .unwrap();
    repo.auto_settle_task("task-idle", Utc::now(), Utc::now())
        .await
        .unwrap();
    assert_eq!(active_order_at(&pool, user, "task-idle").await, None);
}
