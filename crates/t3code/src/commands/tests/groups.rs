//! Thread groups: setting one, and starting a thread in one.

use super::fixtures::*;
use super::*;

fn group(id: &str, name: &str) -> TaskGroup {
    TaskGroup::new(id, name).unwrap()
}

#[tokio::test]
async fn group_set_reaches_the_sink_with_its_expected_group() {
    for (command, expected) in [
        (
            json!({ "type": "thread.group.set", "threadId": "task-1",
                    "group": { "id": "g-1", "name": " Billing " } }),
            Call::SetGroup {
                task_id: "task-1".to_string(),
                group: Some(group("g-1", "Billing")),
                expected: GroupExpectation::Any,
            },
        ),
        (
            json!({ "type": "thread.group.set", "threadId": "task-1", "group": null,
                    "expectedGroup": { "id": "g-1", "name": "Billing" } }),
            Call::SetGroup {
                task_id: "task-1".to_string(),
                group: None,
                expected: GroupExpectation::Was(Some(group("g-1", "Billing"))),
            },
        ),
        (
            json!({ "type": "thread.group.set", "threadId": "task-1",
                    "group": { "id": "g-2", "name": "Docs" }, "expectedGroup": null }),
            Call::SetGroup {
                task_id: "task-1".to_string(),
                group: Some(group("g-2", "Docs")),
                expected: GroupExpectation::Was(None),
            },
        ),
    ] {
        let (result, calls) = run(command.clone()).await;
        assert!(result.is_ok(), "{command}");
        assert_eq!(calls, vec![expected], "{command}");
    }
}

#[tokio::test]
async fn a_group_the_contract_refuses_never_reaches_the_sink() {
    for command in [
        json!({ "type": "thread.group.set", "threadId": "task-1" }),
        json!({ "type": "thread.group.set", "threadId": "task-1", "group": { "id": "g" } }),
        json!({ "type": "thread.group.set", "threadId": "task-1",
                "group": { "id": "not an id", "name": "x" } }),
        json!({ "type": "thread.group.set", "threadId": "task-1",
                "group": { "id": "g", "name": "two\nlines" } }),
        json!({ "type": "thread.group.set", "threadId": "task-1", "group": null,
                "expectedGroup": { "id": "", "name": "x" } }),
    ] {
        let (result, calls) = run(command.clone()).await;
        assert!(
            matches!(result, Err(CommandRefusal::Rejected { .. })),
            "{command}"
        );
        assert!(calls.is_empty(), "{command}");
    }
}

/// A draft started from a group's menu joins it once the thread exists, and
/// only if it is still ungrouped.
#[tokio::test]
async fn a_thread_started_in_a_group_joins_it_after_it_is_created() {
    let mut bootstrapped = turn(Some(("claudeAgent", "claude-opus-5-5")));
    bootstrapped["bootstrap"] = json!({
        "createThread": { "projectId": "ws-1", "branch": null,
                          "group": { "id": "g-1", "name": "Billing" } }
    });
    let standalone = json!({
        "type": "thread.create", "threadId": "task-1", "projectId": "ws-1",
        "modelSelection": { "instanceId": "codex", "model": "gpt-5.6-sol" },
        "branch": null, "group": { "id": "g-1", "name": "Billing" }
    });
    for command in [bootstrapped, standalone] {
        let (result, calls) = run_against(command.clone(), None).await;
        assert!(result.is_ok(), "{command}");
        assert!(
            matches!(
                calls.as_slice(),
                [Call::CreateThread { .. }, Call::SetGroup { task_id, group: Some(joined), expected: GroupExpectation::Was(None) }]
                    if task_id == "task-1" && *joined == group("g-1", "Billing")
            ),
            "{calls:?}"
        );
    }
}
