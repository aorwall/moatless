//! The commands that reach no sink: the one discarded on purpose, a runtime
//! mode the thread already runs in, and every one refused because it cannot
//! be honoured.

use super::fixtures::*;
use super::*;
use moatless_types::agent::RuntimeMode;

fn runtime_mode_set(mode: &str) -> Value {
    json!({
        "type": "thread.runtime-mode.set",
        "commandId": "cmd-1",
        "threadId": "task-1",
        "runtimeMode": mode,
        "createdAt": "2026-07-01T09:00:00.000Z"
    })
}

/// Plan mode travels on each turn, so the control has nothing to store.
/// Refusing would put an error behind a control that does nothing.
#[tokio::test]
async fn the_interaction_mode_command_is_accepted_and_does_nothing() {
    let (result, calls) = run(json!({
        "type": "thread.interaction-mode.set",
        "commandId": "cmd-1",
        "threadId": "task-1",
        "interactionMode": "plan",
        "createdAt": "2026-07-01T09:00:00.000Z"
    }))
    .await;
    assert!(result.is_ok());
    assert!(calls.is_empty());
}

/// The client re-sends the mode before a turn whenever its picker and the
/// thread differ, so the mode the thread already runs in stores nothing.
#[tokio::test]
async fn a_runtime_mode_is_stored_only_when_it_changes() {
    let (result, calls) = run(runtime_mode_set("full-access")).await;
    assert!(result.is_ok());
    assert!(calls.is_empty());

    let (result, calls) = run(runtime_mode_set("approval-required")).await;
    assert!(result.is_ok());
    assert_eq!(
        calls,
        vec![Call::SetRuntimeMode {
            task_id: "task-1".to_string(),
            mode: RuntimeMode::ApprovalRequired,
        }]
    );
}

/// Codex cannot ask, so a stored mode it would ignore is refused rather than
/// shown as if it held.
#[tokio::test]
async fn a_mode_the_agent_cannot_run_in_is_refused() {
    for (profile, mode) in [
        (AgentProfile::Codex, "approval-required"),
        (AgentProfile::ClaudeCode, "auto"),
    ] {
        let (result, calls) =
            run_against(runtime_mode_set(mode), Some(conversation(profile))).await;
        assert!(
            matches!(result, Err(CommandRefusal::Rejected { .. })),
            "{profile} {mode}"
        );
        assert!(calls.is_empty());
    }
}

/// Only the running agent holds a parked call; with no Sandbox up there is
/// nothing to answer, and nothing is recorded as if there were.
#[tokio::test]
async fn an_approval_with_no_sandbox_to_take_it_is_refused() {
    let (result, calls) = run(json!({
        "type": "thread.approval.respond",
        "commandId": "cmd-1",
        "threadId": "task-1",
        "requestId": "tu-1",
        "decision": "accept",
        "createdAt": "2026-07-01T09:00:00.000Z"
    }))
    .await;
    assert!(matches!(result, Err(CommandRefusal::Rejected { .. })));
    assert!(calls.is_empty());
}

fn approval_respond(request_id: &str, decision: &str) -> Value {
    json!({
        "type": "thread.approval.respond",
        "commandId": "cmd-1",
        "threadId": "task-1",
        "requestId": request_id,
        "decision": decision,
        "createdAt": "2026-07-01T09:00:00.000Z"
    })
}

/// The server, not a running agent, takes a task request's answer, so none
/// needs a Sandbox up.
#[tokio::test]
async fn a_task_request_answer_reaches_the_sink_without_a_sandbox() {
    let id = Uuid::new_v4();
    for (decision, approve) in [("accept", true), ("decline", false)] {
        let (result, calls) = run(approval_respond(&format!("task-request:{id}"), decision)).await;
        assert!(result.is_ok(), "{decision}");
        assert_eq!(
            calls,
            [Call::AnswerTaskRequest {
                task_id: "task-1".to_string(),
                request_id: id,
                approve,
            }]
        );
    }
}

/// An Action request's card is answered by the server too; whether the
/// viewer is in its approver group is the sink's check.
#[tokio::test]
async fn an_action_request_answer_reaches_the_sink_without_a_sandbox() {
    let id = Uuid::new_v4();
    for (decision, approve) in [("accept", true), ("decline", false)] {
        let (result, calls) = run(approval_respond(
            &format!("action-request:{id}:sha256:ab12"),
            decision,
        ))
        .await;
        assert!(result.is_ok(), "{decision}");
        assert_eq!(
            calls,
            [Call::AnswerActionRequest {
                task_id: "task-1".to_string(),
                request_id: id,
                shown_hash: "sha256:ab12".to_string(),
                approve,
            }]
        );
    }
}

#[tokio::test]
async fn each_held_answer_decision_is_its_release() {
    use moatless_tasks::task_request::service::Release;
    let id = Uuid::new_v4();
    for (decision, release) in [
        ("accept", Release::Send),
        ("decline", Release::Withhold),
        ("cancel", Release::WithholdAndEnd),
    ] {
        let (result, calls) = run(approval_respond(&format!("held-answer:{id}"), decision)).await;
        assert!(result.is_ok(), "{decision}");
        assert_eq!(
            calls,
            [Call::ReleaseHeldAnswer {
                task_id: "task-1".to_string(),
                answer_id: id,
                release,
            }]
        );
    }
}

#[tokio::test]
async fn a_task_request_answer_with_a_malformed_id_is_refused() {
    let (result, calls) = run(approval_respond("task-request:not-a-uuid", "accept")).await;
    assert!(matches!(result, Err(CommandRefusal::Rejected { .. })));
    assert!(calls.is_empty());
}

#[tokio::test]
async fn every_unsupported_command_is_refused_without_a_write() {
    for tag in [
        "project.create",
        "project.delete",
        "thread.checkpoint.revert",
        "thread.something.invented",
    ] {
        let command = json!({
            "type": tag,
            "commandId": "cmd-1",
            "threadId": "task-1"
        });
        let (result, calls) = run(command).await;
        assert!(
            matches!(result, Err(CommandRefusal::Unsupported { .. })),
            "{tag} was not refused"
        );
        assert!(calls.is_empty(), "{tag} reached the sink");
    }
}
