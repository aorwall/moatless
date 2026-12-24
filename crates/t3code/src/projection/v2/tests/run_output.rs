//! A run asked for a result: its schema from the send onward, and the value
//! once one was accepted.

use super::*;

fn schema() -> Value {
    json!({ "required": ["verdict"] })
}

fn asked(turn_number: i32, output: Option<Value>) -> TurnOutcome {
    TurnOutcome {
        output_schema: Some(schema()),
        output_submitted_at: output.as_ref().map(|_| Utc::now()),
        stopped_by_task_id: None,
        output,
        ..turn_started(turn_number, Utc::now())
    }
}

fn turn_messages(turns: &[i32]) -> Vec<TranscriptMessage> {
    turns
        .iter()
        .map(|&turn| {
            message(
                &format!("msg-{turn}"),
                Some(turn),
                "check it",
                MessageType::User,
            )
        })
        .collect()
}

/// Turn 3 is the newest, which `turn_outcomes` reads off the conversation; its
/// result must still come from the transcript.
#[test]
fn a_run_carries_its_schema_and_the_value_it_submitted() {
    let conversation = open_turn(conversation("task-1"), 3, "completed");
    let transcript = Transcript {
        messages: turn_messages(&[1, 2, 3]),
        turn_outcomes: vec![
            turn_started(1, Utc::now()),
            asked(2, None),
            asked(3, Some(Value::Null)),
        ],
        ..Transcript::default()
    };
    let runs = runs(&conversation, &transcript, &AgentModelDefaults::default());
    assert!(runs[0].get("outputSchema").is_none());
    assert_eq!(runs[1]["status"], json!("completed"));
    assert_eq!(runs[1]["outputSchema"], schema());
    assert!(runs[1].get("output").is_none(), "no value was submitted");
    assert_eq!(runs[2]["outputSchema"], schema());
    assert_eq!(runs[2]["output"]["value"], Value::Null);
    assert!(runs[2]["output"]["submittedAt"].is_string());
}

#[test]
fn a_waiting_message_shows_the_schema_its_run_will_answer() {
    let conversation = awake(open_turn(conversation("task-1"), 1, "active"));
    let mut asking = message("msg-2", None, "check it", MessageType::User);
    asking.output_schema = Some(schema());
    asking.held = true;
    let mut messages = turn_messages(&[1]);
    messages.push(asking);
    let transcript = Transcript {
        messages,
        ..Transcript::default()
    };
    let runs = runs(&conversation, &transcript, &AgentModelDefaults::default());
    assert_eq!(runs[1]["status"], json!("queued"));
    assert_eq!(runs[1]["outputSchema"], schema());
}
