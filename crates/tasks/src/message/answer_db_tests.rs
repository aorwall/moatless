//! Database tests for `send::queue_answer`: one question takes one answer.

use serde_json::json;
use sqlx::PgPool;

use super::db_tests::sender;
use super::{MessageError, MessageSendService};
use crate::task::test_support::seed_bare_task;

/// A person's answer to the question `tu-1` on `t1`.
async fn answer(send: &MessageSendService, store: &str) -> Result<(), MessageError> {
    send.send_tool_response_flow(
        "t1",
        "tu-1",
        crate::activities::mapping::QUESTION_TOOL,
        Some(&json!({ "answers": { "Which store?": store } })),
        None,
        Some("user-1"),
    )
    .await
}

async fn answers_stored(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM task_inbox WHERE answers_tool_use_id = 'tu-1'")
        .fetch_one(pool)
        .await
        .expect("count the answers")
}

#[sqlx::test]
async fn a_question_takes_one_answer(pool: PgPool) {
    seed_bare_task(&pool, "t1", "open").await;
    let send = sender(&pool);

    answer(&send, "Postgres").await.expect("the first answer");
    let second = answer(&send, "MySQL").await;

    assert!(
        matches!(second, Err(MessageError::AlreadyAnswered)),
        "{second:?}"
    );
    assert_eq!(answers_stored(&pool).await, 1);
}

#[sqlx::test]
async fn a_retried_answer_is_not_a_second_one(pool: PgPool) {
    seed_bare_task(&pool, "t1", "open").await;
    let send = sender(&pool);

    answer(&send, "Postgres").await.expect("the answer");
    answer(&send, "Postgres").await.expect("its retry");
    sqlx::query(
        "UPDATE task_inbox SET status = 'delivered', delivered_at = now(), turn_number = 1",
    )
    .execute(&pool)
    .await
    .expect("deliver the answer");
    answer(&send, "Postgres").await.expect("a late retry");

    assert_eq!(answers_stored(&pool).await, 1);
}

/// The question `tu-1` on `t1`, asked in turn 1. Returns the line that asked.
async fn seed_question(pool: &PgPool) -> uuid::Uuid {
    seed_bare_task(pool, "t1", "open").await;
    sqlx::query(
        "INSERT INTO task_turns (task_id, turn_number, status) \
         VALUES ('t1', 1, 'completed'), ('t1', 2, 'completed')",
    )
    .execute(pool)
    .await
    .expect("seed the turns");
    crate::message::test_support::seed_agent_blocks(
        pool,
        "t1",
        "session-1",
        Some(1),
        json!([{ "type": "tool_use", "id": "tu-1", "name": "AskUserQuestion", "input": {} }]),
    )
    .await
}

#[sqlx::test]
async fn a_cancelled_answer_leaves_the_question_open(pool: PgPool) {
    seed_question(&pool).await;
    let send = sender(&pool);

    answer(&send, "Postgres").await.expect("the first answer");
    send.dispose_pending(&["t1".to_string()])
        .await
        .expect("cancel it");
    answer(&send, "MySQL").await.expect("a new answer");

    let third = answer(&send, "Redis").await;
    assert!(
        matches!(third, Err(MessageError::AlreadyAnswered)),
        "{third:?}"
    );
}

#[sqlx::test]
async fn a_rewound_answer_leaves_the_question_open(pool: PgPool) {
    seed_question(&pool).await;
    let send = sender(&pool);

    answer(&send, "Postgres").await.expect("the first answer");
    sqlx::query(
        "UPDATE task_inbox SET status = 'delivered', delivered_at = now(), turn_number = 2",
    )
    .execute(&pool)
    .await
    .expect("deliver it in the next turn");
    crate::task::rewind_dao::truncate_conversation(&pool, "t1", 1, None)
        .await
        .expect("rewind that turn");

    answer(&send, "MySQL").await.expect("a new answer");
}

#[sqlx::test]
async fn a_question_the_agent_settled_takes_no_answer(pool: PgPool) {
    let line = seed_question(&pool).await;
    let mut tx = pool.begin().await.expect("begin");
    crate::conversation::dao::settle(
        &mut tx,
        &crate::activities::mapping::ToolOutcome {
            task_id: "t1".to_string(),
            tool_use_id: "tu-1".to_string(),
            status: moatless_types::activity::ActivityStatus::Failed,
            result: json!("interrupted"),
            typed_result: None,
            is_error: true,
        },
        Some(line),
    )
    .await
    .expect("settle the call");
    tx.commit().await.expect("commit");

    let late = answer(&sender(&pool), "Postgres").await;
    assert!(
        matches!(late, Err(MessageError::AlreadyAnswered)),
        "{late:?}"
    );
}

/// Two people answer at once; the read and the write must be one step.
#[sqlx::test]
async fn answers_that_arrive_together_still_leave_one(pool: PgPool) {
    seed_bare_task(&pool, "t1", "open").await;
    let send = sender(&pool);

    let (a, b, c, d) = tokio::join!(
        answer(&send, "Postgres"),
        answer(&send, "MySQL"),
        answer(&send, "Redis"),
        answer(&send, "SQLite"),
    );
    let sent = [a, b, c, d];

    let taken = sent.iter().filter(|result| result.is_ok()).count();
    assert_eq!(taken, 1, "{sent:?}");
    assert_eq!(answers_stored(&pool).await, 1);
}
