//! Task request and held answer cards: approval panels the server answers, so
//! each stays pending past its turn until its answering row names it.

use super::*;

fn row(id: &str, kind: ActivityKind, payload: Value) -> Activity {
    let mut row = activity(id, None, kind, ActivityStatus::Completed);
    row.payload = payload;
    row
}

fn task_requested() -> Activity {
    row(
        "act-1",
        ActivityKind::TaskRequested,
        json!({
            "requestId": "11111111-1111-1111-1111-111111111111",
            "workspace": "prod-logs",
            "message": "Why did checkout fail at 09:00?",
            "reason": "Prod logs are out of this task's reach",
            "requestedBy": "bot",
        }),
    )
}

fn answer_held() -> Activity {
    row(
        "act-3",
        ActivityKind::AnswerHeld,
        json!({
            "answerId": "22222222-2222-2222-2222-222222222222",
            "requestId": "11111111-1111-1111-1111-111111111111",
            "requesterTaskId": "req-1",
            "turnNumber": 1,
        }),
    )
}

fn approval(transcript: &Transcript) -> (Value, Value) {
    let conversation = open_turn(conversation("task-1"), 1, "completed");
    let (items, _) = turn_items_and_messages(&conversation, transcript, &origins(&HashMap::new()));
    let cards: Vec<Value> = items
        .into_iter()
        .filter(|item| item["type"] == json!("approval_request"))
        .collect();
    assert_eq!(cards.len(), 1, "the answer renders no item of its own");
    let requests = runtime_requests(&conversation, transcript);
    assert_eq!(requests.len(), 1);
    (cards[0].clone(), requests[0].clone())
}

fn decisions(item: &Value) -> Vec<Value> {
    item["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|option| option["decision"].clone())
        .collect()
}

#[test]
fn a_task_request_is_pending_past_its_turn_until_answered() {
    let mut transcript = Transcript {
        activities: vec![task_requested()],
        ..Transcript::default()
    };
    let (item, request) = approval(&transcript);
    assert_eq!(
        item["requestId"],
        json!("task-request:11111111-1111-1111-1111-111111111111")
    );
    assert_eq!(item["status"], json!("waiting"));
    assert_eq!(
        item["reason"],
        json!("Prod logs are out of this task's reach")
    );
    assert!(item["prompt"].as_str().unwrap().contains("prod-logs"));
    assert_eq!(decisions(&item), [json!("accept"), json!("decline")]);
    assert_eq!(request["id"], item["requestId"]);
    assert_eq!(request["status"], json!("pending"));

    transcript.activities.push(row(
        "act-2",
        ActivityKind::TaskRequestAnswered,
        json!({
            "requestId": "11111111-1111-1111-1111-111111111111",
            "outcome": "approved",
            "answeredBy": "u-2",
            "answeredByLogin": "ada",
            "taskId": "prod-1",
        }),
    ));
    let (item, request) = approval(&transcript);
    assert_eq!(item["status"], json!("completed"));
    assert_eq!(request["status"], json!("resolved"));
    assert_eq!(request["decision"], json!("accept"));
}

#[test]
fn a_held_answer_withheld_with_its_link_ended_resolves_as_cancel() {
    let mut transcript = Transcript {
        activities: vec![answer_held()],
        ..Transcript::default()
    };
    let (item, request) = approval(&transcript);
    assert_eq!(
        item["requestId"],
        json!("held-answer:22222222-2222-2222-2222-222222222222")
    );
    assert!(item["prompt"].as_str().unwrap().contains("req-1"));
    assert_eq!(
        decisions(&item),
        [json!("accept"), json!("decline"), json!("cancel")]
    );
    assert_eq!(request["status"], json!("pending"));

    transcript.activities.push(row(
        "act-4",
        ActivityKind::AnswerReleased,
        json!({
            "answerId": "22222222-2222-2222-2222-222222222222",
            "outcome": "withheld",
            "decidedBy": "u-2",
            "decidedByLogin": "ada",
            "linkEnded": true,
        }),
    ));
    let (_, request) = approval(&transcript);
    assert_eq!(request["decision"], json!("cancel"));
}

fn action_requested() -> Activity {
    row(
        "act-5",
        ActivityKind::ActionRequested,
        json!({
            "requestId": "33333333-3333-3333-3333-333333333333",
            "action": "prod-containment",
            "title": "Run a prod containment step",
            "description": "Runs one containment step.",
            "inputs": { "action": "cordon", "targets": ["node-1"] },
            "reason": "node-1 is NotReady",
            "requestedBy": "bot",
            "approverGroup": "prod-responders",
            "preview": { "wouldCordon": ["node-1"] },
            "approvalHash": "sha256:abc",
            "expiresAt": "2026-07-01T09:30:00Z",
        }),
    )
}

#[test]
fn an_action_request_shows_its_inputs_and_preview_until_expired() {
    let mut transcript = Transcript {
        activities: vec![action_requested()],
        ..Transcript::default()
    };
    let (item, request) = approval(&transcript);
    // Recomputed from what the card shows, not the payload's `approvalHash`.
    let shown = moatless_tasks::action::spec::approval_hash(
        &json!({ "action": "cordon", "targets": ["node-1"] }),
        Some(&json!({ "wouldCordon": ["node-1"] })),
    );
    assert_eq!(
        item["requestId"],
        json!(format!(
            "action-request:33333333-3333-3333-3333-333333333333:{shown}"
        ))
    );
    assert_eq!(item["status"], json!("waiting"));
    assert_eq!(item["reason"], json!("node-1 is NotReady"));
    let prompt = item["prompt"].as_str().unwrap();
    for shown in [
        "prod-containment",
        "node-1",
        "wouldCordon",
        "prod-responders",
        shown.as_str(),
    ] {
        assert!(prompt.contains(shown), "{shown}");
    }
    assert!(!prompt.contains("sha256:abc"));
    assert_eq!(decisions(&item), [json!("accept"), json!("decline")]);
    assert_eq!(request["status"], json!("pending"));

    transcript.activities.push(row(
        "act-6",
        ActivityKind::ActionAnswered,
        json!({
            "requestId": "33333333-3333-3333-3333-333333333333",
            "outcome": "expired",
        }),
    ));
    let (item, request) = approval(&transcript);
    assert_eq!(item["status"], json!("completed"));
    assert_eq!(request["decision"], json!("cancel"));
}

#[test]
fn an_action_request_says_whether_slack_can_answer_it_too() {
    let prompt_with = |slack: Option<&str>| {
        let mut asked = action_requested();
        if let Some(slack) = slack {
            asked.payload["slack"] = json!(slack);
        }
        let transcript = Transcript {
            activities: vec![asked],
            ..Transcript::default()
        };
        let (item, _) = approval(&transcript);
        item["prompt"].as_str().unwrap().to_string()
    };
    assert!(!prompt_with(None).contains("Slack"));
    // Decided before the post is tried, so the card offers a fallback rather
    // than claiming the post landed.
    for (slack, says) in [
        (
            "in_thread",
            "to this task's Slack thread; if it is not there, answer it here",
        ),
        (
            "in_channel",
            "to this task's Slack channel; if it is not there, answer it here",
        ),
        (
            "not_posted",
            "bound to no Slack thread in a channel `prod-containment`",
        ),
        ("unresolved", "could not be looked up. Answer it here"),
    ] {
        let prompt = prompt_with(Some(slack));
        assert!(prompt.contains(says), "{slack}: {prompt}");
    }
}
