//! A question answered from two tabs.

use super::*;
use moatless_t3code::ports::QuestionAnswer;

#[sqlx::test]
async fn a_second_answer_is_refused_and_told_why(pool: PgPool) {
    seed_project(&pool, USER_1).await;
    seed_task(&pool, "t-asked", USER_1).await;
    let answer = async |store: &str| {
        sink(&pool)
            .answer_question(
                &viewer(USER_1),
                QuestionAnswer {
                    task_id: "t-asked".to_string(),
                    tool_use_id: "toolu_1".to_string(),
                    tool_name: "AskUserQuestion".to_string(),
                    payload: Some(serde_json::json!({ "answers": { "Which store?": store } })),
                },
            )
            .await
    };

    answer("Postgres").await.expect("the first answer");
    answer("Postgres").await.expect("a retry of it");
    let second = answer("MySQL").await;

    let Err(CommandRefusal::Rejected { message }) = second else {
        panic!("a second answer is refused: {second:?}");
    };
    assert_eq!(message, "That request has already been answered.");
}
