//! Declares the capabilities Actions consume from other crates: running an
//! executor, telling which Loop opened a Task, and showing a request to its
//! approvers outside the Task.

use async_trait::async_trait;
use moatless_types::action_notice::{ActionNotice, PostedNotice, SlackConversation};
use moatless_types::store::StoreError;
use serde_json::Value;

use super::spec::{ExecutorSpec, LoopRef};

/// What an executor answered.
#[derive(Debug, Clone, PartialEq)]
pub struct Invocation {
    /// The executor's own id for the call, e.g. a Lambda request id.
    pub invocation_id: Option<String>,
    /// Its answer, parsed as JSON, or a JSON string when it was not JSON.
    pub result: Value,
    /// Set when the executor ran and reported a failure of its own, e.g. a
    /// Lambda `FunctionError`.
    pub function_error: Option<String>,
}

/// Why an executor could not be called at all.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ExecutorError {
    pub message: String,
    #[source]
    pub source: Option<Box<dyn std::error::Error + Send + Sync>>,
}

/// Runs an Action's executor as the role its spec names, never as the backend.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait ActionExecutor: Send + Sync {
    /// Invoke `executor` with `payload` and wait for its answer. Blocks for as
    /// long as the executor runs; the implementation bounds that.
    async fn invoke(
        &self,
        executor: &ExecutorSpec,
        payload: Value,
    ) -> Result<Invocation, ExecutorError>;
}

/// Tells whether a Task's Loop is one an Action's `requestedBy.loops` names.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait LoopProvenance: Send + Sync {
    /// Whether `loop_id` is the live Loop synced from `named`'s repository
    /// and `LOOP.md` directory. `false` for a repository this deployment
    /// does not know.
    async fn is(&self, loop_id: &str, named: &LoopRef) -> Result<bool, StoreError>;
}

/// Why a notice could not be posted or updated. The request stands either way.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct NotifyError {
    pub message: String,
}

/// Shows Action requests where their approvers answer them, in the requesting
/// Task's own Slack conversation. Each click must reach
/// [`super::service::Actions::answer`].
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait ActionNotifier: Send + Sync {
    /// Post a pending request in `to`, as a reply when it names a thread,
    /// with buttons that carry `notice.approval_hash`, and say where it
    /// landed.
    async fn post(
        &self,
        to: &SlackConversation,
        notice: &ActionNotice,
    ) -> Result<PostedNotice, NotifyError>;

    /// Rewrite the message at `posted` to show `notice`. A notice that is not
    /// [`moatless_types::action_notice::NoticeState::Pending`] keeps no button.
    async fn update(&self, posted: &PostedNotice, notice: &ActionNotice)
    -> Result<(), NotifyError>;
}

/// The Slack conversations a Task is bound to, which is all that decides where
/// its Action requests are posted.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait TaskSlackConversations: Send + Sync {
    /// The conversations `task_id`'s active Slack Bindings hold, the most
    /// recently active first.
    async fn of_task(&self, task_id: &str) -> Result<Vec<SlackConversation>, StoreError>;
}
