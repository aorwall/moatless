//! `server.prepareTriage` names the open thread only to a viewer who can read
//! it, and the capability is offered only where the method answers.

use super::fixtures::*;
use super::*;
use crate::diagnose::DiagnoseWorkspaces;
use moatless_workspaces::test_support::make_workspace_row;
use moatless_workspaces::workspace::models::ListedWorkspace;

fn state_where(readable_thread: &'static str, workspace: Option<&str>) -> UiRpcState {
    let mut conversations = MockConversationDao::new();
    conversations
        .expect_can_read_conversation()
        .returning(move |_, id| Ok(id == readable_thread));
    let mut workspaces = MockWorkspaceListing::new();
    workspaces
        .expect_list_readable_including()
        .returning(|_, _| {
            Ok(vec![ListedWorkspace {
                workspace: make_workspace_row("ws-source", "user-1"),
                readable: true,
                checkouts: Vec::new(),
            }])
        });
    let mut state = state_reading(conversations, workspaces);
    let mut config = (*state.rpc).clone();
    config.diagnose = DiagnoseWorkspaces {
        everyone: workspace.map(str::to_string),
        admins: None,
    };
    state.rpc = Arc::new(config);
    state
}

async fn prepare(state: &UiRpcState, thread_id: &str) -> Value {
    let payload = json!({
        "client": { "appVersion": "0.0.45", "browser": "Firefox" },
        "threadId": thread_id,
    });
    connection()
        .exchange(
            &request("1", "server.prepareTriage", payload),
            state,
            &viewer(),
        )
        .await
        .frames[0]["exit"]
        .clone()
}

#[tokio::test]
async fn a_thread_the_viewer_cannot_read_is_not_named() {
    let state = state_where("mine", Some("ws-source"));

    let mine = prepare(&state, "mine").await;
    assert_eq!(mine["value"]["projectId"], "ws-source");
    let prompt = mine["value"]["prompt"].as_str().expect("a prompt");
    assert!(prompt.starts_with("$diagnose-moatless\n"), "{prompt}");
    assert!(prompt.contains("0.0.45 (Firefox)"), "{prompt}");
    assert!(prompt.contains("`mine`"), "{prompt}");

    let theirs = prepare(&state, "theirs").await;
    let prompt = theirs["value"]["prompt"].as_str().expect("a prompt");
    assert!(!prompt.contains("theirs"), "{prompt}");
}

#[tokio::test]
async fn a_failed_listing_is_not_reported_as_unconfigured() {
    let mut workspaces = MockWorkspaceListing::new();
    workspaces
        .expect_list_readable_including()
        .returning(|_, _| Err(sqlx::Error::PoolClosed));
    let mut state = state_where("mine", Some("ws-source"));
    state.reads = state_reading(MockConversationDao::new(), workspaces).reads;

    let exit = prepare(&state, "mine").await;
    assert_eq!(exit["_tag"], "Failure");
    let exit = exit.to_string();
    assert!(exit.contains("Try again"), "{exit}");
}

#[tokio::test]
async fn the_capability_follows_the_configured_workspace() {
    for (workspace, offered) in [
        (Some("ws-source"), json!(true)),
        (Some("ws-unreadable"), Value::Null),
        (None, Value::Null),
    ] {
        let state = state_where("mine", workspace);
        let config = server_config(&state, &viewer(), &[]).await;
        assert_eq!(config["environment"]["capabilities"]["triage"], offered);
        let refused = prepare(&state, "mine").await["_tag"] == "Failure";
        assert_eq!(refused, offered.is_null(), "{workspace:?}");
    }
}
