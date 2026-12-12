//! An Action request as it is shown to its approvers outside its Task's
//! thread, e.g. as a Slack message with Approve and Decline buttons.

use chrono::{DateTime, Utc};
use serde_json::Value;

/// One Action request and where it stands, read from its stored row.
#[derive(Debug, Clone, PartialEq)]
pub struct ActionNotice {
    pub request_id: String,
    pub requester_task_id: String,
    /// The Action's `name`.
    pub action: String,
    pub title: String,
    pub description: String,
    /// The agent's own words.
    pub reason: String,
    /// The schema-checked inputs, a JSON object.
    pub inputs: Value,
    /// The dry run's answer, when the Action asks for one.
    pub preview: Option<Value>,
    /// What an answer must carry back: the hash of `inputs` and `preview`.
    pub approval_hash: String,
    pub approver_group: String,
    pub expires_at: DateTime<Utc>,
    pub state: NoticeState,
}

/// Where a request stands. Only [`NoticeState::Pending`] may be answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoticeState {
    Pending,
    Declined {
        by: String,
    },
    Expired,
    /// Approved by `by`, and its run has not finished.
    Running {
        by: String,
    },
    Succeeded {
        by: String,
    },
    Failed {
        by: String,
        error: Option<String>,
    },
}

/// Where a requesting Task's conversation is in Slack, read from its Binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackConversation {
    /// The key of the Helm `connections` entry the Binding came through.
    pub connection: String,
    pub channel: String,
    /// The thread's root `ts`; `None` for a Task Room, which is the channel.
    pub thread_ts: Option<String>,
}

/// The message a notice was posted as, which later updates rewrite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostedNotice {
    /// The key of the Helm `connections` entry it was posted through.
    pub connection: String,
    pub channel: String,
    /// Slack's `ts` of the message.
    pub ts: String,
}
