//! Subscribing to a Task's prompt suggestion.

use super::fixtures::*;
use super::*;

fn state_with_suggestion(readable: bool) -> UiRpcState {
    let mut conversations = MockConversationDao::new();
    conversations
        .expect_can_read_conversation()
        .returning(move |_, _| Ok(readable));
    conversations
        .expect_prompt_suggestion()
        .returning(|_| Ok(Some(("run the tests".to_string(), 3))));
    state_over(Arc::new(RecordingAttachments::default()), conversations)
}

#[tokio::test]
async fn the_subscription_seeds_with_the_newest_suggestion_under_its_turn() {
    let frame = request(
        "1",
        "orchestration.subscribePromptSuggestion",
        json!({ "threadId": "task-1" }),
    );
    let output = session()
        .handle_json(&frame, &state_with_suggestion(true), &viewer())
        .await;

    assert_eq!(output.frames[0]["_tag"], "Chunk");
    assert_eq!(
        output.frames[0]["values"][0],
        json!({ "runId": "task-1:3", "text": "run the tests" })
    );
}

#[tokio::test]
async fn a_thread_the_viewer_cannot_read_has_no_suggestion_to_subscribe_to() {
    let frame = request(
        "1",
        "orchestration.subscribePromptSuggestion",
        json!({ "threadId": "task-1" }),
    );
    let output = session()
        .handle_json(&frame, &state_with_suggestion(false), &viewer())
        .await;

    assert_eq!(output.frames[0]["exit"]["_tag"], "Failure");
}
