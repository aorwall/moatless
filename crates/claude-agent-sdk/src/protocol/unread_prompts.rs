use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::api::messages::{PromptLifecycleMessage, PromptState};

/// The user messages sent into a running query that the CLI has not taken yet.
///
/// Shared by the sender and the read loop, so one lock decides whether a message
/// reached the CLI before the `result` that ends the stream.
#[derive(Debug, Clone, Default)]
pub(crate) struct UnreadPrompts(Arc<Mutex<State>>);

#[derive(Debug, Default)]
struct State {
    uuids: HashSet<String>,
    closed: bool,
}

impl UnreadPrompts {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Record a message about to be written. `false` once the stream has ended.
    pub(crate) fn sending(&self, uuid: &str) -> bool {
        let mut state = self.state();
        if state.closed {
            return false;
        }
        state.uuids.insert(uuid.to_string());
        true
    }

    /// Forget a message whose write failed.
    pub(crate) fn not_sent(&self, uuid: &str) {
        self.state().uuids.remove(uuid);
    }

    pub(crate) fn observe(&self, lifecycle: &PromptLifecycleMessage) {
        if lifecycle.state != PromptState::Queued {
            self.state().uuids.remove(&lifecycle.command_uuid);
        }
    }

    /// End the stream unless a message is still unread. Returns whether none is.
    pub(crate) fn close_if_read(&self) -> bool {
        let mut state = self.state();
        let read = state.uuids.is_empty();
        state.closed |= read;
        read
    }

    /// Take no further message. Returns whether it leaves a message unread.
    pub(crate) fn close(&self) -> bool {
        let mut state = self.state();
        state.closed = true;
        !state.uuids.is_empty()
    }
}
