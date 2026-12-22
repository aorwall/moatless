//! Answering a secret request and saving a pasted key, against a mocked
//! answerer.

use super::fixtures::*;
use super::*;
use crate::ports::{MockSecretRequestAnswerer, SecretRequestAnswerError};
use moatless_tasks::secret_request::service::{Answer, PastedSecret};
use moatless_types::secret::SecretLifetime;

const ACTIVITY: &str = "6f1c2a52-6c9d-4f5e-9a63-3b0b9f0b6c11";

async fn answer(answerer: MockSecretRequestAnswerer, turn_item_id: &str, answer: Value) -> Value {
    let state = UiRpcState {
        secret_requests: Arc::new(answerer),
        ..state()
    };
    let frame = request(
        "1",
        "secrets.answerRequest",
        json!({ "threadId": "task-1", "turnItemId": turn_item_id, "answer": answer }),
    );
    let mut session = session();
    let output = session.handle_json(&frame, &state, &viewer()).await;
    output.frames[0]["exit"].clone()
}

#[tokio::test]
async fn a_saved_answer_carries_the_save_to_my_secrets_choice() {
    let mut answerer = MockSecretRequestAnswerer::new();
    answerer
        .expect_answer()
        .withf(|_, _, _, _, answer| {
            matches!(
                answer,
                Answer::Save {
                    save_to_user: true,
                    ..
                }
            )
        })
        .times(1)
        .returning(|_, _, _, _, _| Ok(()));

    let exit = answer(
        answerer,
        &format!("item:activity:{ACTIVITY}"),
        json!({ "type": "save", "secret": "s3cret", "saveToUserSecrets": true }),
    )
    .await;
    assert_eq!(exit["_tag"], "Success", "{exit}");

    let refused = answer(
        MockSecretRequestAnswerer::new(),
        &format!("item:activity:{ACTIVITY}"),
        json!({ "type": "save", "secret": "s3cret", "saveToUserSecrets": "yes" }),
    )
    .await;
    assert_eq!(refused["_tag"], "Failure", "{refused}");
}

#[tokio::test]
async fn a_saved_answer_carries_the_lifetime_the_person_chose() {
    let mut answerer = MockSecretRequestAnswerer::new();
    answerer
        .expect_answer()
        .withf(|_, _, _, _, answer| {
            matches!(
                answer,
                Answer::Save {
                    lifetime: Some(SecretLifetime::Once),
                    ..
                }
            )
        })
        .times(1)
        .returning(|_, _, _, _, _| Ok(()));

    let exit = answer(
        answerer,
        &format!("item:activity:{ACTIVITY}"),
        json!({ "type": "save", "secret": "s3cret", "lifetime": "once" }),
    )
    .await;
    assert_eq!(exit["_tag"], "Success", "{exit}");

    let refused = answer(
        MockSecretRequestAnswerer::new(),
        &format!("item:activity:{ACTIVITY}"),
        json!({ "type": "save", "secret": "s3cret", "lifetime": "forever" }),
    )
    .await;
    assert_eq!(refused["_tag"], "Failure", "{refused}");
}

#[tokio::test]
async fn a_saved_answer_reaches_the_answerer_with_its_value_and_activity() {
    let mut answerer = MockSecretRequestAnswerer::new();
    answerer
        .expect_answer()
        .withf(|_, _, task_id, activity_id, answer| {
            task_id == "task-1"
                && activity_id.to_string() == ACTIVITY
                && matches!(
                    answer,
                    Answer::Save { value, save_to_user: false, lifetime: None } if value == "s3cret"
                )
        })
        .times(1)
        .returning(|_, _, _, _, _| Ok(()));

    let exit = answer(
        answerer,
        &format!("item:activity:{ACTIVITY}"),
        json!({ "type": "save", "secret": "s3cret", "hosts": ["api.linear.app"] }),
    )
    .await;

    assert_eq!(exit["_tag"], "Success", "{exit}");
}

/// The card turns each `reason` into its own copy; a refusal's message is
/// shown as sent.
#[tokio::test]
async fn each_failure_is_the_error_the_card_reads() {
    for (failure, tag, field, expected) in [
        (
            SecretRequestAnswerError::NotFound,
            "SecretRequestError",
            "reason",
            "not_found",
        ),
        (
            SecretRequestAnswerError::AlreadyAnswered,
            "SecretRequestError",
            "reason",
            "already_answered",
        ),
        (
            SecretRequestAnswerError::Failed("db down".to_string()),
            "SecretRequestError",
            "reason",
            "store_failed",
        ),
        (
            SecretRequestAnswerError::Refused(
                "Only an admin can save a global secret.".to_string(),
            ),
            "EnvironmentAuthorizationError",
            "message",
            "Only an admin can save a global secret.",
        ),
    ] {
        let mut answerer = MockSecretRequestAnswerer::new();
        let mut failure = Some(failure);
        answerer
            .expect_answer()
            .returning(move |_, _, _, _, _| Err(failure.take().expect("called once")));

        let exit = answer(
            answerer,
            &format!("item:activity:{ACTIVITY}"),
            json!({ "type": "decline" }),
        )
        .await;

        let error = &exit["cause"][0]["error"];
        assert_eq!(error["_tag"], tag, "{exit}");
        assert_eq!(error[field], expected, "{exit}");
    }
}

#[tokio::test]
async fn an_item_that_is_not_an_activity_is_not_found_without_asking() {
    let mut answerer = MockSecretRequestAnswerer::new();
    answerer.expect_answer().never();

    let exit = answer(answerer, "item:message:abc", json!({ "type": "decline" })).await;

    assert_eq!(exit["cause"][0]["error"]["reason"], "not_found", "{exit}");
}

/// A typed decode would quote the value it refused, which here is the secret.
#[tokio::test]
async fn a_malformed_answer_is_refused_without_quoting_it() {
    let mut answerer = MockSecretRequestAnswerer::new();
    answerer.expect_answer().never();

    let exit = answer(
        answerer,
        &format!("item:activity:{ACTIVITY}"),
        json!({ "type": "save", "secret": 424_242 }),
    )
    .await;

    assert!(!exit.to_string().contains("424242"), "{exit}");
}

/// No Moatless request carries `fields`, so a `values` answer can match none.
#[tokio::test]
async fn an_answer_with_several_values_is_a_fields_mismatch() {
    let mut answerer = MockSecretRequestAnswerer::new();
    answerer.expect_answer().never();

    let exit = answer(
        answerer,
        &format!("item:activity:{ACTIVITY}"),
        json!({ "type": "save", "values": { "token": "s3cr3t-value" } }),
    )
    .await;

    let error = &exit["cause"][0]["error"];
    assert_eq!(error["_tag"], "SecretRequestError", "{exit}");
    assert_eq!(error["reason"], "fields_mismatch", "{exit}");
    assert!(!exit.to_string().contains("s3cr3t-value"), "{exit}");
}

async fn store_pasted(answerer: MockSecretRequestAnswerer, payload: Value) -> Value {
    let state = UiRpcState {
        secret_requests: Arc::new(answerer),
        ..state()
    };
    let frame = request("1", "secrets.storePasted", payload);
    let mut session = session();
    let output = session.handle_json(&frame, &state, &viewer()).await;
    output.frames[0]["exit"].clone()
}

#[tokio::test]
async fn a_pasted_key_is_saved_for_the_turn_and_answered_with_its_name_alone() {
    let mut answerer = MockSecretRequestAnswerer::new();
    answerer
        .expect_save_pasted()
        .withf(|_, task_id, pasted: &PastedSecret| {
            task_id == "task-1"
                && pasted.key == "API_KEY"
                && pasted.value == "s3cret"
                && pasted.lifetime == SecretLifetime::Turn
                && !pasted.replace
        })
        .times(1)
        .returning(|_, _, _| Ok(()));

    let exit = store_pasted(
        answerer,
        json!({ "threadId": "task-1", "key": "API_KEY", "value": "s3cret" }),
    )
    .await;

    assert_eq!(exit["_tag"], "Success", "{exit}");
    assert_eq!(exit["value"], json!({ "key": "API_KEY" }));
}

#[tokio::test]
async fn a_pasted_key_carries_the_lifetime_and_replace_the_person_chose() {
    let mut answerer = MockSecretRequestAnswerer::new();
    answerer
        .expect_save_pasted()
        .withf(|_, _, pasted: &PastedSecret| {
            pasted.lifetime == SecretLifetime::Task && pasted.replace
        })
        .times(1)
        .returning(|_, _, _| Ok(()));

    let exit = store_pasted(
        answerer,
        json!({
            "threadId": "task-1", "key": "API_KEY", "value": "s3cret",
            "lifetime": "task", "replace": true
        }),
    )
    .await;

    assert_eq!(exit["_tag"], "Success", "{exit}");
}

#[tokio::test]
async fn a_pasted_key_that_cannot_be_saved_says_why() {
    for (failure, tag, field, expected) in [
        (
            SecretRequestAnswerError::KeyTaken,
            "SecretRequestError",
            "reason",
            "key_taken",
        ),
        (
            SecretRequestAnswerError::NotFound,
            "EnvironmentAuthorizationError",
            "message",
            "This thread does not exist, or you cannot open it.",
        ),
        (
            SecretRequestAnswerError::Refused("Pick another name.".to_string()),
            "EnvironmentAuthorizationError",
            "message",
            "Pick another name.",
        ),
    ] {
        let mut answerer = MockSecretRequestAnswerer::new();
        let mut failure = Some(failure);
        answerer
            .expect_save_pasted()
            .returning(move |_, _, _| Err(failure.take().expect("called once")));

        let exit = store_pasted(
            answerer,
            json!({ "threadId": "task-1", "key": "API_KEY", "value": "s3cret" }),
        )
        .await;

        let error = &exit["cause"][0]["error"];
        assert_eq!(error["_tag"], tag, "{exit}");
        assert_eq!(error[field], expected, "{exit}");
        assert!(!exit.to_string().contains("s3cret"), "{exit}");
    }
}

/// A typed decode would quote the field it refused, or the whole payload.
#[tokio::test]
async fn a_malformed_paste_is_refused_without_quoting_it() {
    for payload in [
        json!({ "threadId": "task-1", "key": "API_KEY", "value": 424_242 }),
        json!({ "threadId": "task-1", "value": "424242" }),
        json!({ "threadId": "task-1", "key": "API_KEY", "value": "v", "lifetime": "424242" }),
        json!("424242"),
    ] {
        let mut answerer = MockSecretRequestAnswerer::new();
        answerer.expect_save_pasted().never();

        let exit = store_pasted(answerer, payload).await;

        assert_eq!(exit["_tag"], "Failure", "{exit}");
        assert!(!exit.to_string().contains("424242"), "{exit}");
    }
}
