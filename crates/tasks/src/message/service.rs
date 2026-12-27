//! Sending a message to a task, as a call rather than as a route.
//!
//! The whole policy of a user-initiated send, shared by HTTP and T3: check
//! access, reopen a closed task, follow it, persist the message, wake the
//! sandbox. [`send_message_flow`](super::send::MessageSendService::send_message_flow)
//! is persistence alone, so adapters and loops call it directly.

use crate::inbox::{Delivery, RecordNotice};
use crate::task::error::TaskError;
use crate::task::models::{Task, TaskStatus};
use crate::task::operations::TaskCommands;
use crate::task::schemas::MessageContextInput;
use crate::task::service::reopen_task_for;
use crate::task::stop::stop_agent_of;
use crate::task_turn::operations::TaskTurns;
use moatless_core::events::EventPublisher;
use moatless_ports::sandbox::{AgentStopOutcome, SandboxLifecycle, SandboxWaker};
use moatless_types::access_control::ScopeContext;
use moatless_types::agent::AgentMode;
use moatless_types::task::ExternalOrigin;

use super::error::MessageError;
use super::send::MessageSendService;

/// What a person is sending, independent of how it reached the process.
#[derive(Debug, Default)]
pub struct UserMessage {
    pub text: String,
    pub model: Option<String>,
    pub agent_mode: Option<AgentMode>,
    /// Reasoning effort for the turn, in the agent's own vocabulary. `None`
    /// leaves the agent on its own default.
    pub effort: Option<String>,
    pub file_ids: Vec<String>,
    pub contexts: Vec<MessageContextInput>,
    pub resume: bool,
    pub source_task_id: Option<String>,
    pub start_fresh: bool,
    /// Skills to activate for this turn.
    pub skills: Vec<String>,
    /// The message's uuid when the caller owns it. See
    /// [`super::send::MessageSendService::send_message_flow`].
    pub message_uuid: Option<String>,
    /// An answer to a question the agent asked, rather than a new message. Both
    /// halves are required; one alone is treated as a plain message, matching
    /// what the HTTP path did before this was extracted.
    pub tool_response: Option<ToolResponse>,
    pub delivery: Delivery,
    /// See [`crate::inbox::DeliveryOptions::output_schema`].
    pub output_schema: Option<serde_json::Value>,
}

/// A response to an `AskUserQuestion` / `ExitPlanMode` tool call.
#[derive(Debug)]
pub struct ToolResponse {
    pub tool_use_id: String,
    pub tool_name: String,
    pub payload: Option<serde_json::Value>,
}

/// Who is sending, in the terms this module needs.
pub struct Sender<'a> {
    pub user_id: &'a str,
    pub scope: &'a ScopeContext,
    /// Agent and system contexts do not map to a followable user, so they skip
    /// the auto-follow.
    pub is_agent_context: bool,
}

/// Send `message` to `task_id` on `sender`'s behalf.
///
/// Returns the persisted user message's uuid so a client can reconcile its
/// optimistic copy against the later `message.upsert`; a tool response returns
/// `None`. Waking the sandbox is best-effort, since the message is already
/// persisted and a start failure is written into the conversation instead.
pub async fn send_user_message(
    tasks: &TaskCommands,
    message_send: &MessageSendService,
    sandbox_waker: &dyn SandboxWaker,
    sender: &Sender<'_>,
    task_id: &str,
    message: UserMessage,
) -> Result<Option<String>, MessageError> {
    let task = writable_task(tasks, sender, task_id).await?;

    // A person writing to a closed task reopens it; an agent's send is still
    // refused by `send_message_flow`. Loops and adapters never reach here.
    if task.status == TaskStatus::Closed && !sender.is_agent_context {
        reopen_for_send(tasks, sender.scope, task_id).await?;
    }

    // Auto-follow: writing to a task adds it to the sender's personal task
    // list. Best-effort — a follow failure must never block sending.
    if !sender.is_agent_context {
        if let Err(e) = tasks.follow_task(sender.user_id, task_id).await {
            tracing::warn!(error = %e, task_id = %task_id, "Failed to auto-follow task on message send");
        }
        if let Err(e) = tasks
            .clear_snoozed_for_follower(sender.user_id, task_id)
            .await
        {
            tracing::warn!(
                error = %e,
                task_id = %task_id,
                user_id = %sender.user_id,
                "Failed to clear sender snooze on message send"
            );
        }
    }

    let message_uuid = match message.tool_response {
        Some(response) => {
            message_send
                .send_tool_response_flow(
                    task_id,
                    &response.tool_use_id,
                    &response.tool_name,
                    response.payload.as_ref(),
                    message.source_task_id.as_deref(),
                    Some(sender.user_id),
                )
                .await?;
            None
        }
        None => {
            message_send
                .send_message_flow(
                    task_id,
                    &message.text,
                    message.model.as_deref(),
                    message.agent_mode.as_ref(),
                    message.effort.as_deref(),
                    &message.file_ids,
                    &message.contexts,
                    message.resume,
                    ExternalOrigin {
                        sender_id: None,
                        source_task_id: message.source_task_id.as_deref(),
                        ..ExternalOrigin::none()
                    },
                    message.start_fresh,
                    Some(sender.user_id),
                    &message.skills,
                    message.message_uuid,
                    message.delivery,
                    None,
                    None,
                    message.output_schema,
                )
                .await?
        }
    };

    if let Some(error_msg) = super::wake::wake_for_message(sandbox_waker, task_id).await {
        message_send.persist_error_result(task_id, &error_msg).await;
    }

    tracing::info!(task_id = %task_id, user_id = %sender.user_id, "Message sent to agent");

    Ok(message_uuid)
}

/// What a restart stops before its Message is sent.
pub struct Restart<'a> {
    pub turns: &'a TaskTurns,
    pub sandbox: &'a dyn SandboxLifecycle,
    pub events: Option<&'a dyn EventPublisher>,
    /// See [`stop_agent`](crate::task::stop::stop_agent).
    pub turn_number: Option<i32>,
}

/// Stop the active turn and send `message` as the next one, under one id.
///
/// Refused, or replayed with a `message_uuid` already sent, it stops nothing.
/// The stop deliberately precedes the write: a Message already waiting can be
/// delivered into the turn being stopped. When the stop is ignored or not
/// confirmed the Message waits for the turn to end.
pub async fn restart_with_message(
    tasks: &TaskCommands,
    message_send: &MessageSendService,
    sandbox_waker: &dyn SandboxWaker,
    sender: &Sender<'_>,
    task_id: &str,
    message: UserMessage,
    restart: Restart<'_>,
) -> Result<Option<String>, MessageError> {
    let task = writable_task(tasks, sender, task_id).await?;
    if !message_send.check_user_message(task_id, &message).await? {
        return Ok(None);
    }
    let mut delivery = Delivery::Queue;
    // A closed Task runs no turn; the send reopens it.
    if task.status != TaskStatus::Closed {
        let outcome = stop_agent_of(
            restart.turns,
            restart.sandbox,
            restart.events,
            task_id,
            restart.turn_number,
        )
        .await
        .map_err(|e| match e {
            TaskError::Db(e) => MessageError::Db(e),
            e => MessageError::Internal(format!("stop failed: {e}")),
        })?;
        if outcome != AgentStopOutcome::Superseded {
            delivery = Delivery::AfterStop;
        }
    }
    let message = UserMessage {
        delivery,
        ..message
    };
    send_user_message(tasks, message_send, sandbox_waker, sender, task_id, message).await
}

/// The Task `sender` may write to; any other is reported as not there.
async fn writable_task(
    tasks: &TaskCommands,
    sender: &Sender<'_>,
    task_id: &str,
) -> Result<Task, MessageError> {
    let posting = tasks.posting_scope(sender.scope, task_id).await;
    tasks
        .find_by_id(task_id, &posting)
        .await?
        .filter(|task| {
            sender
                .scope
                .can_write(&task.scoped_resource(), Some(task.visibility))
        })
        .ok_or_else(|| MessageError::NotFound(task_id.to_string()))
}

/// Reopen `task_id` through [`reopen_task_for`], so a reopen by sending is the
/// same as an explicit one. No `TaskSubType::Open` event: it is SSE-only, and
/// the sidebar reads the status change from the listing change feed.
async fn reopen_for_send(
    tasks: &TaskCommands,
    scope: &ScopeContext,
    task_id: &str,
) -> Result<(), MessageError> {
    match reopen_task_for(tasks, None, scope, task_id).await {
        Ok(()) => Ok(()),
        // "Not closed" when a concurrent send reopened it first; any other
        // refusal leaves it closed and is surfaced.
        Err(TaskError::BadRequest(reason)) => match tasks.find_by_id(task_id, scope).await? {
            Some(task) if task.status != TaskStatus::Closed => Ok(()),
            _ => Err(MessageError::BadRequest(reason)),
        },
        Err(TaskError::NotFound(_)) => Err(MessageError::NotFound(task_id.to_string())),
        Err(TaskError::Db(e)) => Err(MessageError::Db(e)),
        Err(e) => Err(MessageError::Internal(format!("reopen failed: {e}"))),
    }
}

/// Steer a Message `sender` sent to queue into `task_id`'s active turn, and
/// wake the sandbox to fetch it. A Message already delivered is left alone.
pub async fn steer_queued_message(
    tasks: &TaskCommands,
    message_send: &MessageSendService,
    sandbox_waker: &dyn SandboxWaker,
    sender: &Sender<'_>,
    task_id: &str,
    message_uuid: &str,
) -> Result<(), MessageError> {
    tasks
        .find_by_id(task_id, sender.scope)
        .await?
        .ok_or_else(|| MessageError::NotFound(task_id.to_string()))?;
    if !message_send.steer_queued(task_id, message_uuid).await? {
        return Ok(());
    }
    if let Some(error_msg) = super::wake::wake_for_message(sandbox_waker, task_id).await {
        message_send.persist_error_result(task_id, &error_msg).await;
    }
    Ok(())
}

/// Release the Messages a stop left waiting in `task_id`'s queue: wake the
/// sandbox, whose next fetch outside a turn delivers them.
pub async fn resume_queue(
    tasks: &TaskCommands,
    message_send: &MessageSendService,
    sandbox_waker: &dyn SandboxWaker,
    sender: &Sender<'_>,
    task_id: &str,
) -> Result<(), MessageError> {
    tasks
        .find_by_id(task_id, sender.scope)
        .await?
        .ok_or_else(|| MessageError::NotFound(task_id.to_string()))?;
    if let Some(error_msg) = super::wake::wake_for_message(sandbox_waker, task_id).await {
        message_send.persist_error_result(task_id, &error_msg).await;
    }
    Ok(())
}

/// Move one Message a stop left waiting to the head of the queue, then
/// [`resume_queue`].
///
/// A fetch between turns takes every waiting Message as one turn, so the rest
/// follow it in that turn. `false`, waking nothing, when it is no longer
/// waiting.
pub async fn start_queued_message(
    tasks: &TaskCommands,
    message_send: &MessageSendService,
    sandbox_waker: &dyn SandboxWaker,
    sender: &Sender<'_>,
    task_id: &str,
    message_uuid: &str,
) -> Result<bool, MessageError> {
    tasks
        .find_by_id(task_id, sender.scope)
        .await?
        .ok_or_else(|| MessageError::NotFound(task_id.to_string()))?;
    if !message_send
        .move_queued_first(task_id, message_uuid)
        .await?
    {
        return Ok(false);
    }
    resume_queue(tasks, message_send, sandbox_waker, sender, task_id).await?;
    Ok(true)
}

/// What the platform tells a Task's agent about something that happened
/// outside its turn.
pub struct TaskNotice<'a> {
    pub text: &'a str,
    /// With an `adapter`, its `event_id` makes a redelivery a no-op.
    pub origin: ExternalOrigin<'a>,
    /// The person whose act the notice reports.
    pub sent_by: Option<&'a str>,
    pub record_notice: Option<RecordNotice>,
}

/// Queue `notice` for `task_id`'s next turn and wake its sandbox to fetch it.
///
/// A closed Task takes no Message and is not woken. A failed wake is only
/// logged: the stored notice is what the reconciler wakes from.
pub async fn send_notice(
    message_send: &MessageSendService,
    sandbox_waker: &dyn SandboxWaker,
    task_id: &str,
    notice: TaskNotice<'_>,
) -> Result<(), MessageError> {
    let stored = message_send
        .send_message_flow(
            task_id,
            notice.text,
            None,
            None,
            None,
            &[],
            &[],
            true,
            notice.origin,
            false,
            notice.sent_by,
            &[],
            None,
            Delivery::Queue,
            None,
            notice.record_notice,
            None,
        )
        .await?;
    // `None` is a closed Task, or a redelivery whose first delivery woke it.
    if stored.is_some()
        && let Err(error) = sandbox_waker.wake(task_id).await
    {
        tracing::warn!(%error, task_id, "Failed to wake a Task for a notice");
    }
    Ok(())
}

#[cfg(all(test, feature = "db-tests"))]
#[path = "notice_db_tests.rs"]
mod notice_db_tests;

#[cfg(all(test, feature = "db-tests"))]
#[path = "service_restart_db_tests.rs"]
mod restart_db_tests;
