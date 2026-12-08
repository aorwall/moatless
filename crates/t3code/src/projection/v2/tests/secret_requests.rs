//! A secret request's card, pending until its answer names it.

use super::*;

fn secret_requested(activity_id: &str, request_id: &str) -> Activity {
    let mut row = activity(
        activity_id,
        None,
        ActivityKind::SecretRequested,
        ActivityStatus::Completed,
    );
    row.payload = json!({
        "requestId": request_id,
        "key": "STAGING_API_KEY",
        "scope": "user",
        "kind": "env",
        "label": "Staging API key",
        "reason": "To call the staging API",
        "requestedBy": "user-1",
    });
    row
}

/// A request stays pending whatever the turn does, unlike a question: the
/// agent ends its turn and is woken by the answer.
#[test]
fn a_secret_request_is_pending_until_its_answer_names_it() {
    let conversation = open_turn(conversation("task-1"), 1, "completed");
    let card = |activities: Vec<Activity>| {
        let transcript = Transcript {
            activities,
            ..Transcript::default()
        };
        let (items, _) =
            turn_items_and_messages(&conversation, &transcript, &origins(&HashMap::new()));
        let cards: Vec<Value> = items
            .into_iter()
            .filter(|item| item["type"] == json!("secret_request"))
            .collect();
        assert_eq!(cards.len(), 1, "the answer renders no item of its own");
        cards[0].clone()
    };

    let pending = card(vec![secret_requested("act-1", "req-1")]);
    assert_eq!(pending["secretStatus"], json!("pending"));
    assert_eq!(pending["label"], json!("Staging API key"));
    assert_eq!(pending["storage"]["key"], json!("STAGING_API_KEY"));

    let mut answered = activity(
        "act-2",
        None,
        ActivityKind::SecretRequestAnswered,
        ActivityStatus::Completed,
    );
    answered.payload = json!({
        "requestId": "req-1",
        "outcome": "declined",
        "answeredBy": "user-1",
        "answeredByLogin": "alice",
    });
    let declined = card(vec![secret_requested("act-1", "req-1"), answered]);
    assert_eq!(declined["secretStatus"], json!("declined"));
    assert_eq!(declined["id"], pending["id"]);
}

/// A task request carries its lifetime for the card's choice, and no request
/// carries hosts, even one made before task secrets.
#[test]
fn a_task_request_carries_its_lifetime_and_none_carries_hosts() {
    let conversation = open_turn(conversation("task-1"), 1, "completed");
    let card = |row: Activity| {
        let transcript = Transcript {
            activities: vec![row],
            ..Transcript::default()
        };
        let (items, _) =
            turn_items_and_messages(&conversation, &transcript, &origins(&HashMap::new()));
        items
            .into_iter()
            .find(|item| item["type"] == json!("secret_request"))
            .unwrap()
    };

    let mut task = secret_requested("act-1", "req-1");
    task.payload["scope"] = json!("task");
    task.payload["lifetime"] = json!("once");
    let task = card(task);
    assert_eq!(task["secretStatus"], json!("pending"));
    assert_eq!(
        task["storage"],
        json!({"key": "STAGING_API_KEY", "scope": "task", "kind": "env", "lifetime": "once"})
    );

    let mut older = secret_requested("act-1", "req-1");
    older.payload["hosts"] = json!(["api.example.com"]);
    let older = card(older);
    assert_eq!(
        older["storage"],
        json!({"key": "STAGING_API_KEY", "scope": "user", "kind": "env"})
    );
}
