//! Rows the backend held back from a delivery reach the agent as the next turn
//! once the turn that delivery opened ends, without a further message.

use super::backend::ReplayBackend;
use super::support::{recorded_inputs, recording_state, text_message};
use crate::agent::dispatcher::dispatch_pending_messages_for_task;
use crate::init::InitPhase;

#[tokio::test]
async fn a_row_held_back_behind_a_slash_command_opens_the_next_turn() {
    let mut compact = text_message("/compact", "msg-1");
    compact.deferred_count = 1;
    let backend = ReplayBackend::new(
        Ok(vec![
            compact,
            text_message("Can we do the followups now?", "msg-2"),
        ]),
        None,
    );
    let (state, recorder) = recording_state(Some("claude-code"), InitPhase::Ready, backend.clone());

    dispatch_pending_messages_for_task(state.clone(), state.config.task_id.clone()).await;

    let texts: Vec<String> = recorded_inputs(&recorder, 2)
        .await
        .into_iter()
        .map(|input| input.text)
        .collect();
    assert_eq!(texts, vec!["/compact", "Can we do the followups now?"]);
}
