//! What a trimmed shell leaves for later: older settled threads, a thread's
//! family, a worktree's threads, and a provider-native subagent's work.

use super::fixtures::*;
use super::*;
use crate::dao::{Conversation, OlderSettled, OlderSettledCount, running_conversation};
use moatless_core::change_feed::listing::ListingHead;
use moatless_tasks::conversation::transcript::{SubagentMessage, SubagentTranscript};
use moatless_tasks::search::TaskMatch;
use moatless_types::activity::{Activity, ActivityKind, ActivityStatus};
use moatless_workspaces::workspace::models::ListedWorkspace;

const CALL: &str = "11111111-1111-1111-1111-111111111111";
const NESTED: &str = "22222222-2222-2222-2222-222222222222";

fn at(instant: &str) -> chrono::DateTime<chrono::Utc> {
    instant.parse().expect("a valid instant")
}

fn settled(task_id: &str, settled_at: &str) -> Conversation {
    let mut conversation = running_conversation(task_id);
    conversation.workspace_id = Some("ws-1".to_string());
    conversation.settled_override = Some("settled".to_string());
    conversation.settled_at = Some(at(settled_at));
    conversation
}

fn listed() -> MockWorkspaceListing {
    let mut workspace = moatless_workspaces::test_support::make_workspace_row("ws-1", "user-1");
    workspace.id = "ws-1".to_string();
    let listed = vec![ListedWorkspace {
        readable: true,
        workspace,
        checkouts: Vec::new(),
    }];
    let mut workspaces = MockWorkspaceListing::new();
    workspaces
        .expect_list_readable_including()
        .returning(move |_, _| Ok(listed.clone()));
    workspaces
}

/// Conversations whose listing stands at position 7.
fn at_seven() -> MockConversationDao {
    let mut conversations = MockConversationDao::new();
    conversations.expect_listing_head().returning(|| {
        Ok(ListingHead {
            position: 7,
            identity: stub_identity(),
        })
    });
    conversations
}

async fn call(conversations: MockConversationDao, tag: &str, payload: Value) -> Value {
    let output = connection()
        .exchange(
            &request("1", tag, payload),
            &state_reading(conversations, listed()),
            &viewer(),
        )
        .await;
    output.frames[0]["exit"].clone()
}

async fn answer(conversations: MockConversationDao, tag: &str, payload: Value) -> Value {
    let exit = call(conversations, tag, payload).await;
    assert_eq!(exit["_tag"], "Success", "{exit:#}");
    exit["value"].clone()
}

fn thread_ids(answer: &Value) -> Vec<&str> {
    answer["threads"]
        .as_array()
        .expect("threads")
        .iter()
        .map(|thread| thread["id"].as_str().expect("an id"))
        .collect()
}

#[tokio::test]
async fn a_page_of_older_threads_reads_from_the_cursor_and_carries_no_counts() {
    let mut conversations = at_seven();
    conversations
        .expect_older_settled()
        .withf(|_, query, limit| {
            query.before == at("2026-07-01T10:00:00.123Z")
                && query.after_task_id.as_deref() == Some("t-9")
                && query.workspace_ids.as_deref() == Some(&["ws-1".to_string()])
                && *limit == 50
        })
        .returning(|_, _, _| {
            Ok(vec![
                settled("t-2", "2026-07-01T09:00:00Z"),
                settled("t-1", "2026-07-01T08:00:00Z"),
            ])
        });

    let page = answer(
        conversations,
        "orchestration.getOlderSettledThreads",
        json!({
            "before": { "settledAt": "2026-07-01T10:00:00.123Z", "threadId": "t-9" },
            "projectIds": ["ws-1"],
            "limit": 5000,
        }),
    )
    .await;

    assert_eq!(page["snapshotSequence"], 7);
    assert_eq!(thread_ids(&page), ["t-2", "t-1"]);
    assert_eq!(page["counts"], json!([]));
}

/// The client asks for no rows when it only has to recount.
#[tokio::test]
async fn a_page_of_no_rows_answers_the_counts() {
    let mut conversations = at_seven();
    conversations
        .expect_older_settled_counts()
        .returning(|_, _| {
            Ok(vec![OlderSettledCount {
                workspace_id: "ws-1".to_string(),
                count: 3,
            }])
        });

    let page = answer(
        conversations,
        "orchestration.getOlderSettledThreads",
        json!({ "before": { "settledAt": "2026-07-01T10:00:00.000Z" }, "limit": 0 }),
    )
    .await;

    assert_eq!(thread_ids(&page), Vec::<&str>::new());
    assert_eq!(page["counts"], json!([{ "projectId": "ws-1", "count": 3 }]));
}

#[tokio::test]
async fn an_older_page_refused_at_capacity_is_a_failure() {
    let mut conversations = at_seven();
    conversations
        .expect_older_settled()
        .returning(|_, _, _| Err(ListingError::AtCapacity));

    let exit = call(
        conversations,
        "orchestration.getOlderSettledThreads",
        json!({ "before": { "settledAt": "2026-07-01T10:00:00.000Z" }, "limit": 10 }),
    )
    .await;

    assert_eq!(exit["_tag"], "Failure");
}

/// Who may read which relative is `TaskListing::followed_family`'s to decide:
/// a viewer who may not read a child is answered without it.
#[tokio::test]
async fn a_family_is_the_rows_the_viewer_may_read() {
    let mut conversations = at_seven();
    conversations
        .expect_followed_family()
        .withf(|viewer, task_id| {
            viewer.user_id == uuid::Uuid::nil().to_string() && task_id == "t-1"
        })
        .returning(|_, _| {
            Ok(vec![
                settled("t-1", "2026-07-01T09:00:00Z"),
                running_conversation("no-workspace"),
            ])
        });

    let family = answer(
        conversations,
        "orchestration.getThreadFamily",
        json!({ "threadId": "t-1" }),
    )
    .await;

    assert_eq!(family["snapshotSequence"], 7);
    assert_eq!(thread_ids(&family), ["t-1"]);
}

#[tokio::test]
async fn a_worktree_names_the_one_readable_thread_at_its_root() {
    for (path, readable, expected) in [
        ("/moatless/tasks/t-1", true, json!(["t-1"])),
        ("/moatless/tasks/t-1/", true, json!(["t-1"])),
        ("/moatless/tasks/t-1", false, json!([])),
        ("/moatless/tasks/t-1/repo", true, json!([])),
        ("/home/someone/code", true, json!([])),
    ] {
        let mut conversations = MockConversationDao::new();
        conversations
            .expect_readable_by_id()
            .returning(move |_, task_id| {
                let mut conversation = running_conversation(task_id);
                conversation.sandbox_started_at = Some(at("2026-07-01T09:00:00Z"));
                Ok(readable.then_some(conversation))
            });
        let found = answer(
            conversations,
            "orchestration.getWorktreeThreadIds",
            json!({ "worktreePath": path }),
        )
        .await;
        assert_eq!(found["threadIds"], expected, "{path}, readable: {readable}");
    }
}

/// A search the client asks to complete also carries the rows its trimmed
/// shell may not hold, matches past the search's limit included, and only
/// those.
#[tokio::test]
async fn a_search_carries_the_rows_of_its_older_settled_matches() {
    let matched = |task_id: &str| TaskMatch {
        task_id: task_id.to_string(),
        workspace_id: Some("ws-1".to_string()),
        from_user: true,
        matched_text: "listing".to_string(),
        matched_at: None,
    };
    let mut conversations = at_seven();
    let matches = vec![matched("old"), matched("recent"), matched("open")];
    conversations
        .expect_search_conversations()
        .withf(|_, terms| {
            terms.names_only && terms.workspace_ids.as_deref() == Some(&["ws-1".to_string()])
        })
        .returning(move |_, _| Ok(matches.clone()));
    conversations
        .expect_older_settled()
        .withf(|_, query, limit| {
            query.name_contains.as_deref() == Some("listing")
                && query.workspace_ids.as_deref() == Some(&["ws-1".to_string()])
                && *limit == 50
        })
        .returning(|_, _, _| {
            Ok(vec![
                settled("old", "2026-07-01T09:00:00Z"),
                settled("past-the-limit", "2026-07-01T08:00:00Z"),
            ])
        });
    conversations
        .expect_list_followed_by_ids()
        .returning(|_, _| {
            let mut open = running_conversation("open");
            open.workspace_id = Some("ws-1".to_string());
            Ok(vec![
                open,
                settled("recent", "2026-07-01T11:00:00Z"),
                settled("old", "2026-07-01T09:00:00Z"),
            ])
        });

    let found = answer(
        conversations,
        "orchestration.searchThreads",
        json!({
            "query": "listing",
            "projectIds": ["ws-1"],
            "titlesOnly": true,
            "olderSettledBefore": "2026-07-01T10:00:00.000Z",
        }),
    )
    .await;

    assert_eq!(found["matches"].as_array().map(Vec::len), Some(3));
    assert_eq!(found["snapshotSequence"], 7);
    assert_eq!(thread_ids(&found), ["old", "past-the-limit"]);
}

/// The trimmed shell names its cut, and still answers for the threads it left
/// out: the feed withdraws a paged-in row only if it knows the client may hold
/// it.
#[tokio::test]
async fn a_trimmed_shell_counts_what_it_leaves_out_and_still_holds_it() {
    let mut conversations = at_seven();
    conversations
        .expect_list_followed_without_older_settled()
        .returning(|_| {
            Ok((
                vec![settled("kept", "2026-07-01T11:00:00Z")],
                OlderSettled {
                    before: at("2026-07-01T10:00:00.5Z"),
                    counts: vec![OlderSettledCount {
                        workspace_id: "ws-1".to_string(),
                        count: 1,
                    }],
                    omitted: vec!["old".to_string()],
                },
            ))
        });
    let state = state_reading(conversations, listed());

    let snapshot = crate::shell_snapshot(
        &state.reads,
        &AgentModelDefaults::default(),
        &moatless_types::access_control::ScopeContext::user("user-1".to_string()),
        crate::ShellOmissions {
            older_settled: true,
        },
    )
    .await
    .expect("the trimmed shell");

    assert_eq!(
        snapshot.value["olderSettled"],
        json!({
            "before": "2026-07-01T10:00:00.500Z",
            "asOfSequence": 7,
            "counts": [{ "projectId": "ws-1", "count": 1 }],
        })
    );
    assert_eq!(thread_ids(&snapshot.value), ["kept"]);
    assert_eq!(snapshot.held_ids(), ["kept", "old"]);
}

fn activity(id: &str, name: &str, position: i64, payload: Value) -> Activity {
    Activity {
        activity_id: id.to_string(),
        task_id: "t-1".to_string(),
        position,
        ordinal: 0,
        message_uuid: None,
        parent_uuid: None,
        kind: ActivityKind::ToolCall,
        status: ActivityStatus::Completed,
        tool_use_id: Some(format!("toolu_{id}")),
        summary: name.to_string(),
        payload,
        detail: None,
        is_error: false,
        created_at: at("2026-07-01T09:00:00Z"),
    }
}

fn agent_call(id: &str, prompt: &str) -> Activity {
    let input = json!({ "subagent_type": "Explore", "prompt": prompt });
    activity(id, "Agent", 1, json!({ "input": input }))
}

/// `t-1`, readable or not, whose call [`CALL`] spawned a subagent that said
/// one thing, ran one command and spawned another.
fn with_subagent(readable: bool) -> MockConversationDao {
    let mut conversations = MockConversationDao::new();
    conversations
        .expect_can_read_conversation()
        .returning(move |_, _| Ok(readable));
    if !readable {
        // No other expectation: a read past the check panics.
        return conversations;
    }
    conversations
        .expect_activity()
        .returning(|_, id| Ok((id == CALL).then(|| agent_call(CALL, "look around"))));
    conversations
        .expect_subagent_transcript()
        .returning(|_, tool_use_id, _| {
            if tool_use_id != format!("toolu_{CALL}") {
                return Ok(SubagentTranscript::default());
            }
            Ok(SubagentTranscript {
                messages: vec![SubagentMessage {
                    position: 5,
                    text: "Listing the files.".to_string(),
                }],
                activities: vec![
                    activity(
                        "33333333-3333-3333-3333-333333333333",
                        "Bash",
                        5,
                        json!({ "input": { "command": "ls" }, "result": "a.rs" }),
                    ),
                    agent_call(NESTED, "go deeper"),
                ],
                truncated: true,
            })
        });
    conversations
}

#[tokio::test]
async fn a_native_child_answers_its_own_history_and_the_children_it_spawned() {
    let work = answer(
        with_subagent(true),
        "orchestration.getNativeChildWork",
        json!({ "threadId": format!("t-1:{CALL}:subagent") }),
    )
    .await;

    let children = work["children"].as_array().expect("children");
    assert_eq!(children.len(), 2, "{work:#}");
    assert_eq!(children[0]["conversationId"], format!("toolu_{CALL}"));
    assert_eq!(children[0]["role"], "Explore");
    assert_eq!(children[0]["prompt"], "look around");
    assert_eq!(children[0]["truncated"], true);
    let steps = children[0]["steps"].as_array().expect("steps");
    let kinds: Vec<_> = steps
        .iter()
        .map(|step| (step["index"].clone(), step["type"].clone()))
        .collect();
    assert_eq!(
        kinds,
        [
            (json!(0), json!("tool_call")),
            (json!(1), json!("message")),
            (json!(2), json!("tool_call")),
        ],
        "in the subagent's own order, a reply before the calls it made"
    );
    assert_eq!(steps[1]["text"], "Listing the files.");
    assert_eq!(steps[2]["text"], "a.rs");
    assert_eq!(
        steps[2]["toolCalls"],
        json!([{ "name": "Bash", "input": r#"{"command":"ls"}"# }])
    );
    assert_eq!(children[1]["conversationId"], format!("toolu_{NESTED}"));
    assert_eq!(children[1]["steps"], Value::Null, "nothing reported yet");
}

#[tokio::test]
async fn a_native_child_the_viewer_may_not_read_has_no_history() {
    let work = answer(
        with_subagent(false),
        "orchestration.getNativeChildWork",
        json!({ "threadId": format!("t-1:{CALL}:subagent") }),
    )
    .await;

    assert_eq!(work["children"], json!([]));
}
