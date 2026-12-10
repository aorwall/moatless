//! A parked tool call's approval panel: the item says what is asked, the
//! runtime request how it may be answered.

use super::*;

fn approval_asked(request_id: &str, session_grant: bool) -> Activity {
    let mut activity = activity(
        "act-approval",
        None,
        ActivityKind::ApprovalRequested,
        ActivityStatus::Completed,
    );
    activity.payload = json!({
        "requestId": request_id,
        "toolName": "Bash",
        "kind": "command",
        "input": { "command": "git push" },
        "detail": "git push",
        "sessionGrant": session_grant
    });
    activity
}

fn approval_answered(request_id: &str, decision: &str) -> Activity {
    let mut activity = activity(
        "act-approval-answer",
        None,
        ActivityKind::ApprovalResolved,
        ActivityStatus::Completed,
    );
    activity.payload = json!({ "requestId": request_id, "decision": decision });
    activity
}

/// The pair the client joins into one approval panel: the item carries what
/// is asked, the request how it may be answered.
#[test]
fn a_parked_call_is_a_pending_live_approval() {
    let conversation = open_turn(conversation("task-1"), 1, "active");
    let transcript = Transcript {
        activities: vec![approval_asked("tu-1", true)],
        ..Transcript::default()
    };
    let (items, _) = turn_items_and_messages(&conversation, &transcript, &origins(&HashMap::new()));
    let item = items
        .iter()
        .find(|item| item["type"] == json!("approval_request"))
        .expect("approval_request item");
    assert_eq!(item["requestId"], json!("tu-1"));
    assert_eq!(item["requestKind"], json!("command"));
    assert_eq!(item["prompt"], json!("git push"));
    assert_eq!(item["status"], json!("waiting"));
    let decisions: Vec<&Value> = item["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|option| &option["decision"])
        .collect();
    assert_eq!(
        decisions,
        [
            &json!("accept"),
            &json!("acceptForSession"),
            &json!("decline"),
            &json!("cancel")
        ]
    );

    let requests = runtime_requests(&conversation, &transcript);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["kind"], json!("command"));
    assert_eq!(requests[0]["status"], json!("pending"));
    assert_eq!(requests[0]["responseCapability"]["type"], json!("live"));
}

/// No rule to remember means no session grant to offer.
#[test]
fn an_approval_without_a_suggested_rule_offers_no_session_grant() {
    let conversation = open_turn(conversation("task-1"), 1, "active");
    let transcript = Transcript {
        activities: vec![approval_asked("tu-1", false)],
        ..Transcript::default()
    };
    let (items, _) = turn_items_and_messages(&conversation, &transcript, &origins(&HashMap::new()));
    let item = items
        .iter()
        .find(|item| item["type"] == json!("approval_request"))
        .unwrap();
    assert!(
        !item["options"]
            .as_array()
            .unwrap()
            .iter()
            .any(|option| option["decision"] == json!("acceptForSession"))
    );
}

#[test]
fn an_answered_approval_is_resolved_with_its_decision() {
    let conversation = open_turn(conversation("task-1"), 1, "active");
    let transcript = Transcript {
        activities: vec![
            approval_asked("tu-1", false),
            approval_answered("tu-1", "decline"),
        ],
        ..Transcript::default()
    };
    let requests = runtime_requests(&conversation, &transcript);
    assert_eq!(requests[0]["status"], json!("resolved"));
    assert_eq!(requests[0]["decision"], json!("decline"));
}

/// A pod that died mid-wait publishes no answer; the closed turn is what
/// tells the client nobody waits any more.
#[test]
fn an_approval_expires_when_its_turn_closed_unanswered() {
    let conversation = open_turn(conversation("task-1"), 1, "completed");
    let transcript = Transcript {
        activities: vec![approval_asked("tu-1", false)],
        ..Transcript::default()
    };
    assert_eq!(
        runtime_requests(&conversation, &transcript)[0]["status"],
        json!("expired")
    );
}
