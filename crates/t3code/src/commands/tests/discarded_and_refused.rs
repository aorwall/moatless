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
