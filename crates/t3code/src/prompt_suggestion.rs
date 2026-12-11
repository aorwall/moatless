//! `orchestration.subscribePromptSuggestion`: the agent's prediction of the
//! viewer's next message after a Turn, as the contract's `{runId, text}`.

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::change_watch::{ThreadSignal, next_change};
use crate::dao::ConversationDao;
use crate::projection::turn_id;
use crate::reads::T3Reads;
use crate::subscription::{StreamFailure, StreamResult, StreamSink};
use moatless_types::access_control::ScopeContext;

/// The contract's `PromptSuggestionSubscriptionInput`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PromptSuggestionInput {
    pub(crate) thread_id: String,
}

/// The newest suggestion on `task_id`, or `null` when it has none. The client
/// offers it only while its run is the thread's latest, so an older Turn's
/// suggestion needs no filtering here.
pub(crate) async fn current(
    conversations: &dyn ConversationDao,
    task_id: &str,
) -> Result<Value, sqlx::Error> {
    Ok(match conversations.prompt_suggestion(task_id).await? {
        Some((text, turn)) => json!({ "runId": turn_id(task_id, turn), "text": text }),
        None => Value::Null,
    })
}

/// Sends the suggestion again whenever the conversation moves and it changed;
/// ends when the viewer may no longer read the Task.
pub(crate) async fn watch(
    sink: StreamSink,
    reads: T3Reads,
    viewer: ScopeContext,
    task_id: String,
    mut signals: watch::Receiver<Option<ThreadSignal>>,
    mut sent: Value,
) -> StreamResult {
    let mut seen = *signals.borrow_and_update();
    loop {
        let Some(signal) = next_change(&mut signals, seen.as_ref(), |_| true).await else {
            return Ok(());
        };
        seen = Some(signal);
        let conversations = reads.conversations();
        let readable = conversations
            .can_read_conversation(&viewer, &task_id)
            .await
            .map_err(|error| StreamFailure::message(error.to_string()))?;
        if !readable {
            return Err(StreamFailure::message("Conversation not found"));
        }
        let suggestion = current(conversations, &task_id)
            .await
            .map_err(|error| StreamFailure::message(error.to_string()))?;
        if suggestion != sent {
            if !sink.send(suggestion.clone()).await {
                return Ok(());
            }
            sent = suggestion;
        }
    }
}
