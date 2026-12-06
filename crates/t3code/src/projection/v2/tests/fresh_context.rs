//! A `/clear` send: its flag on the run and message, and its wait behind an
//! open turn.

use super::*;

fn fresh(mut message: TranscriptMessage) -> TranscriptMessage {
    message.start_fresh = true;
    message
}

/// `/clear` arms the send; the client draws the "fresh session" divider from
/// the item and refuses to steer a run that carries the flag.
#[test]
fn a_fresh_session_send_marks_its_run_and_its_message() {
    let mut conversation = awake(open_turn(conversation("task-1"), 1, "completed"));
    conversation.turn_ended_at = Some(Utc::now() - chrono::Duration::minutes(1));
    conversation.latest_queued_message_at = Some(Utc::now());
    let transcript = Transcript {
        messages: vec![
            message("msg-1", Some(1), "first", MessageType::User),
            fresh(message("msg-2", None, "start over", MessageType::User)),
        ],
        ..Transcript::default()
    };
    let runs = runs(&conversation, &transcript, &AgentModelDefaults::default());
    assert!(runs[0].get("freshContext").is_none());
    assert_eq!(runs[1]["status"], json!("starting"));
    assert_eq!(runs[1]["freshContext"], json!(true));
    let names = HashMap::new();
    let (items, _) = turn_items_and_messages(&conversation, &transcript, &origins(&names));
    let flagged: Vec<&Value> = items
        .iter()
        .filter(|item| item["freshContext"] == json!(true))
        .map(|item| &item["messageId"])
        .collect();
    assert_eq!(flagged, [&json!("msg-2")]);
}

/// The inbox holds a fresh-session send until the running turn ends, so it
/// shows as queued rather than steering into that turn.
#[test]
fn a_fresh_session_send_during_an_open_turn_waits_as_a_queued_run() {
    let conversation = awake(open_turn(conversation("task-1"), 1, "active"));
    let transcript = Transcript {
        messages: vec![
            message("msg-1", Some(1), "first", MessageType::User),
            fresh(message("msg-2", None, "start over", MessageType::User)),
        ],
        ..Transcript::default()
    };
    let runs = runs(&conversation, &transcript, &AgentModelDefaults::default());
    assert_eq!(runs[1]["id"], json!("task-1:queued:msg-2"));
    assert_eq!(runs[1]["freshContext"], json!(true));
    assert_eq!(
        timeline_runs(&conversation, &transcript),
        vec![("msg-1".to_string(), json!("task-1:1"))]
    );
}
