//! A multi-repository Workspace's folders over UI-RPC.

use super::fixtures::*;
use super::*;
use crate::dao::running_conversation;
use moatless_workspaces::workspace::models::PlacedCheckout;

fn checkout(mount_name: &str, is_primary: bool) -> PlacedCheckout {
    PlacedCheckout {
        repository_id: format!("repo-{mount_name}"),
        name: mount_name.to_string(),
        mount_name: mount_name.to_string(),
        remote_url: format!("https://github.com/acme/{mount_name}.git"),
        is_primary,
    }
}

/// Conversation `task-1` in `ws-1`, which places `placed`.
fn reading(placed: Vec<PlacedCheckout>) -> UiRpcState {
    let mut conversations = MockConversationDao::new();
    conversations
        .expect_readable_by_id()
        .returning(|_, task_id| {
            Ok((task_id == "task-1").then(|| {
                let mut conversation = running_conversation(task_id);
                conversation.workspace_id = Some("ws-1".to_string());
                conversation
            }))
        });
    let mut workspaces = MockWorkspaceListing::new();
    workspaces
        .expect_checkouts()
        .returning(move |_, _| Ok(placed.clone()));
    state_reading(conversations, workspaces)
}

async fn answer(state: &UiRpcState, tag: &str, payload: Value) -> Value {
    let output = connection()
        .exchange(&request("1", tag, payload), state, &viewer())
        .await;
    output.frames[0]["exit"].clone()
}

#[tokio::test]
async fn a_multi_repository_threads_task_folder_lists_each_repository_worktree() {
    let state = reading(vec![checkout("api", true), checkout("web", false)]);

    let exit = answer(
        &state,
        "workspace.taskFolder",
        json!({ "worktreePath": "/moatless/tasks/task-1" }),
    )
    .await;

    assert_eq!(exit["_tag"], "Success");
    let folder = &exit["value"]["taskFolder"];
    assert_eq!(folder["root"], "/moatless/tasks/task-1");
    assert_eq!(folder["projectId"], "ws-1");
    assert_eq!(
        folder["repositories"][0]["worktreePath"],
        "/moatless/tasks/task-1/api"
    );
}

/// The contract's answer for a thread that is a single checkout.
#[tokio::test]
async fn a_single_repository_thread_has_no_task_folder() {
    let state = reading(vec![checkout("api", true)]);

    let exit = answer(
        &state,
        "workspace.taskFolder",
        json!({ "worktreePath": "/moatless/tasks/task-1" }),
    )
    .await;

    assert_eq!(exit["_tag"], "Success");
    assert_eq!(exit["value"], json!({ "taskFolder": null }));
}

#[tokio::test]
async fn an_unreadable_threads_task_folder_is_a_typed_failure() {
    let state = reading(vec![checkout("api", true), checkout("web", false)]);

    let exit = answer(
        &state,
        "workspace.taskFolder",
        json!({ "worktreePath": "/moatless/tasks/task-2" }),
    )
    .await;

    assert_eq!(exit["_tag"], "Failure");
    assert_eq!(exit["cause"][0]["error"]["_tag"], "TaskFolderError");
}

#[tokio::test]
async fn a_projects_folders_are_its_placed_repositories() {
    let state = reading(vec![checkout("api", true), checkout("web", false)]);

    let exit = answer(
        &state,
        "workspace.listFolders",
        json!({ "projectId": "ws-1" }),
    )
    .await;

    assert_eq!(exit["_tag"], "Success");
    assert_eq!(
        exit["value"]["folders"][1],
        json!({
            "name": "web",
            "path": "/moatless/workspaces/ws-1/web",
            "state": "git",
            "discovered": true,
        })
    );
}
