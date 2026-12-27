//! What a turn carries into the sink: the id the client minted, the skills its
//! text names, and the listing position the reply reports.

use super::fixtures::*;
use super::*;

#[tokio::test]
async fn a_turn_persists_under_the_id_the_client_minted() {
    let (result, calls) = run(turn(None)).await;
    assert!(result.is_ok());
    assert_eq!(
        calls,
        vec![Call::SendTurn {
            task_id: "task-1".to_string(),
            message_uuid: "msg-1".to_string(),
            model: None,
            agent_mode: Some("edit".to_string()),
            effort: None,
            attachments: vec![],
            skills: vec![],
            queue: false,
            start_fresh: false,
            restart: None,
            output_schema: None,
        }]
    );
}

/// A turn whose prompt reads the way the composer leaves it after a pick.
fn turn_saying(text: &str) -> Value {
    let mut command = turn(None);
    command["message"]["text"] = json!(text);
    command
}

/// The `$name` stays in the text, because that is what the T3 timeline renders
/// as a chip. Moatless frontloads by name instead, so the same pick has to
/// reach `skills` as well or the prompt is the only thing that ships.
#[tokio::test]
async fn a_turn_activates_the_skill_its_text_mentions() {
    let (result, calls) = run(turn_saying("$git-workflow open the PR")).await;
    assert!(result.is_ok());
    assert!(
        matches!(calls.as_slice(), [Call::SendTurn { skills, .. }] if skills == &["git-workflow"]),
        "expected git-workflow activated, got {calls:?}"
    );
}

/// A mention only counts when the Workspace offers it, so an env var in prose
/// stays prose.
#[tokio::test]
async fn a_mention_of_something_that_is_not_a_skill_activates_nothing() {
    let (_, calls) = run(turn_saying("echo $HOME and $linearity")).await;
    assert!(
        matches!(calls.as_slice(), [Call::SendTurn { skills, .. }] if skills.is_empty()),
        "expected no skills, got {calls:?}"
    );
}

/// The create-thread composer is the one the person picks from most, and it
/// sends its pick on the bootstrapped turn that creates the Task.
#[tokio::test]
async fn a_bootstrapped_turn_activates_the_skills_it_mentions() {
    let mut command = turn_saying("$linear then $git-workflow");
    command["bootstrap"] = json!({
        "createThread": {
            "projectId": "ws-1",
            "title": "New chat",
            "runtimeMode": "full-access",
            "interactionMode": "default",
            "branch": null,
            "worktreePath": null,
            "createdAt": "2026-07-01T09:00:00.000Z"
        }
    });
    let (result, calls) = run_against(command, None).await;
    assert!(result.is_ok());
    assert!(
        matches!(
            calls.as_slice(),
            [Call::CreateThread { skills, .. }] if skills == &["linear", "git-workflow"]
        ),
        "expected both picks in the order they were made, got {calls:?}"
    );
}

#[tokio::test]
async fn a_successful_command_reports_the_listing_position() {
    let (result, _) = run(turn(None)).await;
    assert_eq!(result.unwrap(), json!({ "sequence": 42 }));
}

#[tokio::test]
async fn a_turn_sent_to_queue_reaches_the_sink_queued() {
    let mut command = turn(None);
    command["dispatchMode"] = json!("queue");
    let (_, calls) = run(command).await;
    assert!(
        matches!(calls.as_slice(), [Call::SendTurn { queue: true, .. }]),
        "expected a queued turn, got {calls:?}"
    );
}

#[tokio::test]
async fn a_queued_turn_is_steered_by_its_message_id() {
    let (result, calls) = run(json!({
        "type": "thread.queuedTurn.steer",
        "commandId": "cmd-1",
        "threadId": "task-1",
        "messageId": "msg-1",
    }))
    .await;
    assert!(result.is_ok());
    assert_eq!(
        calls,
        vec![Call::SteerQueued {
            task_id: "task-1".to_string(),
            message_uuid: "msg-1".to_string(),
        }]
    );
}

/// `/clear` arms `freshContext` on the next send.
#[tokio::test]
async fn a_fresh_context_turn_reaches_the_sink_as_a_fresh_session() {
    let mut command = turn(None);
    command["freshContext"] = json!(true);
    let (_, calls) = run(command).await;
    assert!(
        matches!(
            calls.as_slice(),
            [Call::SendTurn {
                start_fresh: true,
                ..
            }]
        ),
        "expected a fresh-session turn, got {calls:?}"
    );
}

#[tokio::test]
async fn a_restart_reaches_the_sink_as_one_turn_naming_what_it_stops() {
    for (target, turn_number) in [(json!("task-1:3"), Some(3)), (json!(null), None)] {
        let mut command = turn(None);
        command["dispatchMode"] = json!("queue");
        command["restart"] = json!(true);
        command["targetRunId"] = target;
        let (_, calls) = run(command).await;
        let [Call::SendTurn { restart, queue, .. }] = calls.as_slice() else {
            panic!("expected one turn, got {calls:?}");
        };
        assert_eq!(*restart, Some(RestartTurn { turn_number }));
        assert!(queue);
    }
}

#[tokio::test]
async fn a_turn_asking_for_a_result_reaches_the_sink_with_its_schema() {
    let schema = json!({ "required": ["verdict"] });
    let mut command = turn(None);
    command["outputSchema"] = schema.clone();
    let (_, calls) = run(command).await;
    let [Call::SendTurn { output_schema, .. }] = calls.as_slice() else {
        panic!("expected one turn, got {calls:?}");
    };
    assert_eq!(output_schema.as_ref(), Some(&schema));
}

/// Claude's `/goal` only sets and clears, so a pause would set a goal named
/// "pause". Refused before anything is sent, as upstream refuses it.
#[tokio::test]
async fn a_claude_goal_pause_or_resume_is_refused_before_it_is_sent() {
    for text in ["/goal pause", "  /goal RESUME "] {
        let (result, calls) = run(turn_saying(text)).await;
        let Err(CommandRefusal::Rejected { message }) = result else {
            panic!("{text} was not refused: {result:?}");
        };
        assert!(message.contains("/goal clear"), "{message}");
        assert!(calls.is_empty(), "{text} sent {calls:?}");
    }
    for text in ["/goal ship the release", "/goal clear", "/goalpause"] {
        let (result, _) = run(turn_saying(text)).await;
        assert!(result.is_ok(), "{text} was refused: {result:?}");
    }
}
