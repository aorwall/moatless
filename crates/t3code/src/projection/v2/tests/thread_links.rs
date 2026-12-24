//! The threads a row names beside itself: who answered a question and who
//! stopped a run, each only to a reader who may see that Task.

use super::*;

const OTHER: &str = "task-other";

/// The items one reader gets, `readable` being whether they may see `OTHER`.
fn items_to(conversation: &Conversation, transcript: &Transcript, readable: bool) -> Vec<Value> {
    let names = if readable {
        HashMap::from([(OTHER.to_string(), "Release work".to_string())])
    } else {
        HashMap::new()
    };
    turn_items_and_messages(conversation, transcript, &origins(&names)).0
}

fn of_type<'a>(items: &'a [Value], kind: &str) -> Vec<&'a Value> {
    items.iter().filter(|item| item["type"] == kind).collect()
}

/// A stranger's payload holds neither the other Task's id nor its title.
fn assert_unnamed(items: &[Value]) {
    let sent = json!(items).to_string();
    assert!(!sent.contains(OTHER), "{sent}");
    assert!(!sent.contains("Release work"), "{sent}");
}

/// `sender_task_id` is what counts: a fork's inherited answer has the fork's
/// source in `source_task_id`, which answered nothing.
#[test]
fn an_answer_from_a_task_names_it_only_to_a_reader_who_may_see_it() {
    let conversation = open_turn(conversation("task-1"), 1, "active");
    let mut answer = message("msg-answer", Some(1), "yes", MessageType::User);
    answer.sender_task_id = Some(OTHER.to_string());
    let mut resolved = answered("act-2", "req-1");
    resolved.message_uuid = Some("msg-answer".to_string());
    let mut transcript = Transcript {
        messages: vec![answer],
        activities: vec![asked("act-1", "req-1"), resolved],
        ..Transcript::default()
    };

    let items = items_to(&conversation, &transcript, true);
    let request = of_type(&items, "user_input_request")[0];
    assert_eq!(request["status"], json!("completed"));
    assert_eq!(
        request["answeredBy"],
        json!({ "threadId": OTHER, "title": "Release work" })
    );

    let hidden = items_to(&conversation, &transcript, false);
    assert_eq!(of_type(&hidden, "user_input_request").len(), 1);
    assert_unnamed(&hidden);

    transcript.messages[0].sender_task_id = None;
    let by_person = items_to(&conversation, &transcript, true);
    let request = of_type(&by_person, "user_input_request")[0];
    assert_eq!(request.get("answeredBy"), None);
}

#[test]
fn a_stop_by_a_task_names_it_only_to_a_reader_who_may_see_it() {
    let mut conversation = open_turn(conversation("task-1"), 1, "stopped");
    conversation.turn_ended_at = Some(Utc::now());
    let mut stopped = turn_started(1, Utc::now());
    stopped.status = "stopped".to_string();
    stopped.ended_at = conversation.turn_ended_at;
    stopped.stopped_by_task_id = Some(OTHER.to_string());
    let transcript = Transcript {
        messages: vec![message("msg-1", Some(1), "go", MessageType::User)],
        turn_outcomes: vec![stopped],
        ..Transcript::default()
    };

    let items = items_to(&conversation, &transcript, true);
    let request = of_type(&items, "run_interrupt_request")[0];
    let result = of_type(&items, "run_interrupt_result")[0];
    assert_eq!(
        request["stoppedBy"],
        json!({ "threadId": OTHER, "title": "Release work" })
    );
    assert_eq!(request["runId"], result["runId"]);
    assert_eq!(request["status"], json!("completed"));
    assert!(request["ordinal"].as_i64() < result["ordinal"].as_i64());

    let hidden = items_to(&conversation, &transcript, false);
    assert_eq!(of_type(&hidden, "run_interrupt_result").len(), 1);
    assert!(of_type(&hidden, "run_interrupt_request").is_empty());
    assert_unnamed(&hidden);
}
