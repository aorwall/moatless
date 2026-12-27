//! Stopping a Task's agent: a person's Stop, its Force stop, and the
//! whole-Sandbox stop behind settling.

use moatless_core::events::EventPublisher;
use moatless_ports::sandbox::{AgentStopOutcome, SandboxLifecycle};
use moatless_types::access_control::{ScopeContext, ScopedResource};

use super::error::TaskError;
use super::models::{SandboxStopReason, Task};
use super::operations::TaskCommands;
use crate::task_turn::operations::TaskTurns;

/// Stop whatever a task's agent is doing.
///
/// The event published after it dedupes against the sandbox's own
/// `agent.stopped`. A sandbox other active members share stays up, since
/// stopping it would kill their turns.
/// `stopped_by` is the Task whose agent asked, `None` for a person.
pub async fn stop_task(
    tasks: &TaskCommands,
    turns: &TaskTurns,
    sandbox: &dyn SandboxLifecycle,
    events: Option<&dyn EventPublisher>,
    scope_ctx: &ScopeContext,
    task_id: &str,
    stopped_by: Option<&str>,
) -> Result<(), TaskError> {
    let task = require_write(tasks, scope_ctx, task_id).await?;
    turns.mark_stopped_by(task_id, stopped_by).await;
    turns.hold_restarted_messages(task_id).await;

    let others = other_sandbox_members(tasks, &task, task_id).await?;
    if !others.is_empty() {
        tracing::info!(task_id = %task_id, shared_with = ?others, "Shared sandbox left running");
        stop_agent_of(turns, sandbox, events, task_id, None).await?;
        return Ok(());
    }

    sandbox.stop(task_id, SandboxStopReason::User).await?;

    publish_user_stop(events, task_id, turns.turn_to_close(task_id).await).await;

    tracing::info!(task_id = %task_id, "Sandbox stop requested");
    Ok(())
}

/// Stop the agent mid-turn, leaving the sandbox and its Scripts running. One
/// that does not confirm keeps its Turn open, stamped to offer
/// [`force_stop_agent`].
///
/// `turn_number` is the Turn the person saw running, if they named one. Once it
/// has ended the stop is [`AgentStopOutcome::Superseded`] and ends no Turn.
pub async fn stop_agent(
    tasks: &TaskCommands,
    turns: &TaskTurns,
    sandbox: &dyn SandboxLifecycle,
    events: Option<&dyn EventPublisher>,
    scope_ctx: &ScopeContext,
    task_id: &str,
    turn_number: Option<i32>,
) -> Result<AgentStopOutcome, TaskError> {
    require_write(tasks, scope_ctx, task_id).await?;
    let outcome = stop_agent_of(turns, sandbox, events, task_id, turn_number).await?;
    if outcome != AgentStopOutcome::Superseded {
        turns.hold_restarted_messages(task_id).await;
    }
    Ok(outcome)
}

/// [`stop_agent`] once the caller holds write access.
///
/// The Turn is settled before the sandbox is asked: a queued Message can open
/// the next one while the stop is in flight, and must not be closed for it.
pub(crate) async fn stop_agent_of(
    turns: &TaskTurns,
    sandbox: &dyn SandboxLifecycle,
    events: Option<&dyn EventPublisher>,
    task_id: &str,
    turn_number: Option<i32>,
) -> Result<AgentStopOutcome, TaskError> {
    let latest = turns.turn_to_close(task_id).await;
    let run_id = match turn_number {
        // Answered here because an older sandbox image would stop the newer
        // Turn's run instead.
        Some(asked) if latest.is_some_and(|latest| latest > asked) => {
            tracing::info!(task_id = %task_id, asked, latest, "Ignored a stop for a turn that ended");
            return Ok(AgentStopOutcome::Superseded);
        }
        Some(asked) => turns.run_to_stop(task_id, asked).await,
        None => None,
    };
    let outcome = sandbox
        .stop_agent(task_id, SandboxStopReason::User, run_id.as_deref())
        .await;
    match outcome {
        AgentStopOutcome::Stopped => {
            publish_user_stop(events, task_id, turn_number.or(latest)).await;
            tracing::info!(task_id = %task_id, "Agent stop requested");
        }
        AgentStopOutcome::Superseded => {
            tracing::info!(task_id = %task_id, turn_number, "Sandbox ignored a stop for a run that ended");
        }
        AgentStopOutcome::Unresponsive => {
            turns
                .mark_stop_unresponsive(task_id, chrono::Utc::now())
                .await?;
            tracing::warn!(task_id = %task_id, "Agent did not confirm its stop");
        }
    }
    Ok(outcome)
}

/// What [`force_stop_agent`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum ForceStop {
    /// The Sandbox was stopped, which ends every process the agent started.
    Released,
    /// The Sandbox also holds these other open Tasks, so only this Task's Turn
    /// was closed and the Sandbox was left running.
    Shared(Vec<String>),
    /// A Turn newer than the one asked about has started; nothing was stopped.
    Superseded,
}

/// End an agent that ignored [`stop_agent`] by stopping its Sandbox.
///
/// Its Turn then closes as a stop. The Task stays open with its Sandbox
/// `Stopped`, so the next Message starts it again; queued Messages stay pending
/// for that turn.
///
/// `turn_number` is the Turn the person saw ignore Stop, if they named one.
pub async fn force_stop_agent(
    tasks: &TaskCommands,
    turns: &TaskTurns,
    sandbox: &dyn SandboxLifecycle,
    events: Option<&dyn EventPublisher>,
    scope_ctx: &ScopeContext,
    task_id: &str,
    turn_number: Option<i32>,
) -> Result<ForceStop, TaskError> {
    let task = require_write(tasks, scope_ctx, task_id).await?;
    if let Some(asked) = turn_number
        && turns
            .latest_turn_number(task_id)
            .await?
            .is_some_and(|latest| latest > asked)
    {
        return Ok(ForceStop::Superseded);
    }

    let others = other_sandbox_members(tasks, &task, task_id).await?;
    if !others.is_empty() {
        publish_user_stop(events, task_id, turns.turn_to_close(task_id).await).await;
        tracing::warn!(task_id = %task_id, shared_with = ?others, "Force stop closed the turn of a shared sandbox");
        return Ok(ForceStop::Shared(others));
    }

    sandbox.stop(task_id, SandboxStopReason::User).await?;
    publish_user_stop(events, task_id, turns.turn_to_close(task_id).await).await;
    tracing::warn!(task_id = %task_id, "Agent force stopped by stopping its sandbox");
    Ok(ForceStop::Released)
}

/// Whether other Tasks share this one's Sandbox, so stopping it would stop
/// their work too. A Task the viewer cannot read is [`TaskError::NotFound`].
pub async fn shares_sandbox(
    tasks: &TaskCommands,
    scope_ctx: &ScopeContext,
    task_id: &str,
) -> Result<bool, TaskError> {
    let task = tasks
        .find_by_id(task_id, scope_ctx)
        .await?
        .ok_or_else(|| TaskError::NotFound(task_id.to_string()))?;
    Ok(!other_sandbox_members(tasks, &task, task_id)
        .await?
        .is_empty())
}

/// The active members of `task`'s sandbox other than `task_id` itself.
async fn other_sandbox_members(
    tasks: &TaskCommands,
    task: &Task,
    task_id: &str,
) -> Result<Vec<String>, TaskError> {
    let sandbox_id = task.sandbox_id().to_string();
    Ok(tasks
        .list_sandbox_members(&[sandbox_id])
        .await?
        .into_iter()
        .map(|(member, _)| member)
        .filter(|member| member != task_id)
        .collect())
}

/// Existence hiding: a task the caller may not write is reported the same way
/// as one that is not there.
async fn require_write(
    tasks: &TaskCommands,
    scope_ctx: &ScopeContext,
    task_id: &str,
) -> Result<Task, TaskError> {
    let task = tasks
        .find_by_id(task_id, scope_ctx)
        .await?
        .ok_or_else(|| TaskError::NotFound(task_id.to_string()))?;
    if !scope_ctx.can_write(
        &ScopedResource::task(task.owner_user_id.as_deref().or(task.created_by.as_deref())),
        Some(task.visibility),
    ) {
        return Err(TaskError::NotFound(task_id.to_string()));
    }
    Ok(task)
}

/// Publish a person's stop of `turn_number`, which closes that Turn.
pub(crate) async fn publish_user_stop(
    events: Option<&dyn EventPublisher>,
    task_id: &str,
    turn_number: Option<i32>,
) {
    if let Some(events) = events {
        events
            .publish_agent_event(
                task_id,
                moatless_types::agent::AgentSubType::Stopped,
                None,
                turn_number,
                serde_json::json!({
                    "source": SandboxStopReason::User.as_str()
                }),
            )
            .await;
    }
}

#[cfg(test)]
#[path = "stop_tests.rs"]
mod tests;
