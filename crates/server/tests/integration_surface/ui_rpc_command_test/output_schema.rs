//! A turn asking for a result: which schemas are kept, and that its message
//! cannot be steered.

use super::*;

/// A schema nothing can be checked against, or on a command the harness runs
/// itself, would leave a run that can never answer, so neither is stored.
#[sqlx::test]
async fn a_turn_keeps_a_usable_output_schema_and_an_unusable_one_is_refused(pool: PgPool) {
    seed_project(&pool, USER_1).await;
    seed_task(&pool, "t-typed", USER_1).await;
    let asking = |uuid: &str, text: &str, schema: serde_json::Value| ThreadTurn {
        output_schema: Some(schema),
        ..turn("t-typed", uuid, text)
    };
    let schema = serde_json::json!({ "required": ["verdict"] });

    for (text, schema) in [
        ("check it", serde_json::json!({ "type": "nonsense" })),
        ("/compact", schema.clone()),
    ] {
        let refused = sink(&pool)
            .send_turn(
                &viewer(USER_1),
                asking("1f2b1e04-3c7a-4d51-8e66-0a1b2c3d4e5f", text, schema),
            )
            .await;
        assert!(
            matches!(refused, Err(CommandRefusal::Rejected { .. })),
            "{refused:?}"
        );
    }
    let uuid = "9f2b1e04-3c7a-4d51-8e66-0a1b2c3d4e5f";
    sink(&pool)
        .send_turn(&viewer(USER_1), asking(uuid, "check it", schema.clone()))
        .await
        .expect("the turn is accepted");

    let stored: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT delivery_options -> 'outputSchema' FROM task_inbox WHERE task_id = 't-typed'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(stored, [schema]);

    let steered = sink(&pool)
        .steer_queued(&viewer(USER_1), "t-typed", uuid)
        .await;
    assert!(
        matches!(steered, Err(CommandRefusal::Rejected { .. })),
        "{steered:?}"
    );

    let edit = async |text: &str| {
        common::test_app_state(pool.clone())
            .message_send
            .edit_queued("t-typed", uuid, text, None)
            .await
    };
    assert!(edit("/compact").await.is_err());
    assert!(edit("check it twice").await.unwrap());
}
