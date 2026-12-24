//! `moat tasks settle`: an agent settling its own Task, or one it created.

use std::sync::Arc;

use chrono::Utc;

use moatless_ports::sandbox::SandboxLifecycle;
use moatless_types::access_control::ScopeContext;

use super::agent_settle_dao::AgentSettle;
use super::error::TaskError;
use super::finished_sandbox::stop_finished_sandbox;
use super::operations::TaskCommands;
use super::schemas::{SettleTaskResponse, SettleTiming};
use super::service::sandbox_task;

/// The sandbox caller asking, as its verified token and its own word say.
pub struct SettleCaller<'a> {
    /// The Sandbox the token names; `None` for a person, who is refused.
    pub sandbox: Option<&'a str>,
    /// The Task the caller says it runs as, checked against `sandbox`.
    pub task_id: Option<&'a str>,
}

/// Settle `task_id` for everyone as the reaper does, once its running turn
/// ends normally or at once when none runs. A Task other than the caller's own
/// or one created under it is refused.
pub async fn settle_as_agent(
    tasks: &Arc<TaskCommands>,
    sandbox: Arc<dyn SandboxLifecycle>,
    scope_ctx: &ScopeContext,
    caller: SettleCaller<'_>,
    task_id: &str,
) -> Result<SettleTaskResponse, TaskError> {
    let not_found = || TaskError::NotFound(task_id.to_string());
    let task = tasks
        .find_by_id(task_id, scope_ctx)
        .await?
        .filter(|task| scope_ctx.can_write(&task.scoped_resource(), Some(task.visibility)))
        .ok_or_else(not_found)?;
    let Some(own_sandbox) = caller.sandbox else {
        return Err(TaskError::Forbidden(
            "only an agent settles a Task this way; settle a thread of yours in T3".to_string(),
        ));
    };
    let own = sandbox_task(tasks, own_sandbox, caller.task_id).await?;
    if !tasks.is_created_under(&task.task_id, &own).await? {
        return Err(TaskError::Forbidden(
            "an agent settles only its own Task and the Tasks created under it".to_string(),
        ));
    }

    let outcome = tasks
        .request_agent_settle(&task.task_id, Utc::now())
        .await?;
    let settled = match outcome {
        AgentSettle::Closed => return Err(TaskError::Conflict("The task is closed".to_string())),
        AgentSettle::Held(hold) => {
            return Err(TaskError::Conflict(format!("Not settled: {hold}")));
        }
        AgentSettle::AtTurnEnd { kept_open_for } => SettleTaskResponse {
            settles: SettleTiming::AtTurnEnd,
            kept_open_for,
        },
        AgentSettle::Settled { kept_open_for } => {
            // Detached deliberately: a pod stop takes up to two minutes, and
            // the idle reaper stops a Sandbox a restart leaves running.
            let tasks = Arc::clone(tasks);
            let task_id = task.task_id.clone();
            tokio::spawn(async move {
                stop_finished_sandbox(&tasks, sandbox.as_ref(), &task_id).await;
            });
            SettleTaskResponse {
                settles: SettleTiming::Now,
                kept_open_for,
            }
        }
    };
    tracing::info!(task_id = %task.task_id, by = %own, ?outcome, "Agent asked to settle a task");
    Ok(settled)
}
