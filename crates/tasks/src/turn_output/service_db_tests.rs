//! PostgreSQL tests for asking a Turn for a result: the ask reaching the Turn,
//! and what a submission stores or refuses.

use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::*;
use crate::inbox::{DeliveryOptions, NewInboxItem};
use crate::message::test_support::{acknowledge_messages, queue_message, user_item};
use crate::task::test_support::{make_task_row, seed_task};

const OWNER: &str = "user-1";

async fn outputs(pool: &PgPool) -> TurnOutputs {
    seed_task(pool, &make_task_row("t1", OWNER)).await.unwrap();
    let tasks = Arc::new(TaskCommands::new(Arc::new(crate::task::dao::store_over(
        pool,
    ))));
    TurnOutputs::new(pool.clone(), tasks)
}

fn owner() -> ScopeContext {
    ScopeContext::user(OWNER)
}

fn verdict_schema() -> Value {
    json!({
        "type": "object",
        "properties": { "verdict": { "enum": ["pass", "fail"] } },
        "required": ["verdict"],
        "additionalProperties": false
    })
}

async fn send(pool: &PgPool, name: &str, options: DeliveryOptions) -> Uuid {
    let id = Uuid::new_v5(&Uuid::NAMESPACE_OID, name.as_bytes());
    queue_message(
        pool,
        NewInboxItem {
            options,
            ..user_item("t1", id, "check it")
        },
    )
    .await
    .unwrap()
    .expect("a new item");
    id
}

/// Open Turn `turn_number` on message `id`.
async fn deliver(pool: &PgPool, id: Uuid, turn_number: i32) {
    sqlx::query(
        "INSERT INTO task_turns (task_id, turn_number, status) VALUES ('t1', $1, 'active')",
    )
    .bind(turn_number)
    .execute(pool)
    .await
    .unwrap();
    acknowledge_messages(pool, "t1", &[id.to_string()], "sess-1", turn_number)
        .await
        .unwrap();
}

async fn end(pool: &PgPool, turn_number: i32, status: &str) {
    sqlx::query("UPDATE task_turns SET status = $2 WHERE task_id = 't1' AND turn_number = $1")
        .bind(turn_number)
        .bind(status)
        .execute(pool)
        .await
        .unwrap();
}

fn asking() -> DeliveryOptions {
    DeliveryOptions {
        output_schema: Some(verdict_schema()),
        queue: true,
        ..DeliveryOptions::default()
    }
}

async fn asked_turn(pool: &PgPool, turn_number: i32) {
    let id = send(pool, &format!("ask-{turn_number}"), asking()).await;
    deliver(pool, id, turn_number).await;
}

async fn plain_turn(pool: &PgPool, turn_number: i32, start_fresh: bool) {
    let options = DeliveryOptions {
        start_fresh,
        ..DeliveryOptions::default()
    };
    let id = send(pool, &format!("plain-{turn_number}"), options).await;
    deliver(pool, id, turn_number).await;
}

async fn status(outputs: &TurnOutputs) -> TurnOutputStatus {
    outputs.latest("t1").await.unwrap().unwrap().status
}

#[sqlx::test]
async fn a_value_that_fits_is_stored_on_the_turn_that_was_asked(pool: PgPool) {
    let outputs = outputs(&pool).await;
    assert_eq!(outputs.latest("t1").await.unwrap(), None);
    let id = send(&pool, "ask", asking()).await;
    let waiting = outputs.latest("t1").await.unwrap().unwrap();
    assert_eq!(
        (waiting.status, waiting.turn_number),
        (TurnOutputStatus::Pending, None)
    );
    deliver(&pool, id, 1).await;

    let value = json!({ "verdict": "pass" });
    outputs.submit(&owner(), "t1", &value).await.unwrap();
    end(&pool, 1, "completed").await;

    let stored = outputs.latest_for(&owner(), "t1").await.unwrap().unwrap();
    assert_eq!(stored.status, TurnOutputStatus::Submitted);
    assert_eq!(stored.turn_number, Some(1));
    assert_eq!(stored.value, Some(value));
}

#[sqlx::test]
async fn a_value_that_does_not_fit_is_refused_and_reported(pool: PgPool) {
    let outputs = outputs(&pool).await;
    asked_turn(&pool, 1).await;

    let refused = outputs
        .submit(&owner(), "t1", &json!({ "verdict": "maybe" }))
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("/verdict"), "{refused}");
    end(&pool, 1, "completed").await;

    let left = outputs.latest("t1").await.unwrap().unwrap();
    assert_eq!(left.status, TurnOutputStatus::Missing);
    assert_eq!(left.value, None);
    assert_eq!(left.refusal, Some(refused.to_string()));
    let owed = outputs.owed_at("t1", Some(1)).await.unwrap().unwrap();
    assert_eq!((owed.turn_number, owed.submitted), (1, false));
    assert_eq!(owed.refusal, Some(refused.to_string()));
}

#[sqlx::test]
async fn a_running_turn_may_correct_its_value_and_an_ended_one_may_not(pool: PgPool) {
    let outputs = outputs(&pool).await;
    asked_turn(&pool, 1).await;
    for verdict in ["pass", "fail"] {
        outputs
            .submit(&owner(), "t1", &json!({ "verdict": verdict }))
            .await
            .unwrap();
    }
    end(&pool, 1, "completed").await;

    let late = outputs
        .submit(&owner(), "t1", &json!({ "verdict": "pass" }))
        .await;
    assert!(matches!(late, Err(TurnOutputError::AlreadySubmitted(1))));
    let kept = outputs.latest("t1").await.unwrap().unwrap().value;
    assert_eq!(kept, Some(json!({ "verdict": "fail" })));
}

/// A background command can finish after the asked Turn ends, so the wake Turn
/// that reads it is where the result is known.
#[sqlx::test]
async fn a_later_turn_in_the_session_submits_a_late_result(pool: PgPool) {
    let outputs = outputs(&pool).await;
    asked_turn(&pool, 1).await;
    end(&pool, 1, "completed").await;
    assert_eq!(status(&outputs).await, TurnOutputStatus::Missing);
    plain_turn(&pool, 2, false).await;
    assert_eq!(status(&outputs).await, TurnOutputStatus::Pending);

    let stored = outputs
        .submit(&owner(), "t1", &json!({ "verdict": "pass" }))
        .await
        .unwrap();
    assert_eq!(stored.turn_number, Some(1));
    assert!(
        outputs
            .owed_at("t1", Some(2))
            .await
            .unwrap()
            .unwrap()
            .submitted
    );
}

#[sqlx::test]
async fn a_fresh_session_drops_an_unanswered_ask(pool: PgPool) {
    let outputs = outputs(&pool).await;
    asked_turn(&pool, 1).await;
    end(&pool, 1, "completed").await;
    plain_turn(&pool, 2, true).await;

    let refused = outputs
        .submit(&owner(), "t1", &json!({ "verdict": "pass" }))
        .await;
    assert!(matches!(refused, Err(TurnOutputError::NotAsked)));
    assert_eq!(status(&outputs).await, TurnOutputStatus::Missing);
    assert_eq!(outputs.owed_at("t1", Some(2)).await.unwrap(), None);
}

#[sqlx::test]
async fn a_stopped_turn_and_an_unasked_one_take_no_result(pool: PgPool) {
    let outputs = outputs(&pool).await;
    let value = json!({ "verdict": "pass" });
    plain_turn(&pool, 1, false).await;
    let unasked = outputs.submit(&owner(), "t1", &value).await;
    assert!(matches!(unasked, Err(TurnOutputError::NotAsked)));

    end(&pool, 1, "completed").await;
    asked_turn(&pool, 2).await;
    end(&pool, 2, "stopped").await;
    let stopped = outputs.submit(&owner(), "t1", &value).await;
    assert!(matches!(stopped, Err(TurnOutputError::NotAsked)));
    assert_eq!(status(&outputs).await, TurnOutputStatus::Missing);
}

#[sqlx::test]
async fn a_person_who_cannot_change_the_task_submits_nothing(pool: PgPool) {
    let outputs = outputs(&pool).await;
    asked_turn(&pool, 1).await;
    let refused = outputs
        .submit(
            &ScopeContext::user("stranger"),
            "t1",
            &json!({ "verdict": "pass" }),
        )
        .await;
    assert!(matches!(refused, Err(TurnOutputError::TaskNotFound(_))));
    assert_eq!(status(&outputs).await, TurnOutputStatus::Pending);
}

/// Steering would put the ask into a Turn that was never asked.
#[sqlx::test]
async fn a_waiting_ask_cannot_be_steered_into_the_running_turn(pool: PgPool) {
    let _outputs = outputs(&pool).await;
    let id = send(&pool, "ask", asking()).await;
    assert!(!crate::inbox::dao::steer(&pool, "t1", id).await.unwrap());
}
