//! Releasing the Sandbox of a run that finished.

use moatless_ports::sandbox::SandboxLifecycle;

use super::models::SandboxStopReason;
use super::operations::TaskCommands;

/// Stop the Sandbox [`TaskCommands::sandbox_to_stop_when_done`] names, now that
/// `task_id`'s run has finished.
///
/// What makes dedicated capacity affordable for a Loop: the node is billed for
/// the whole idle TTL otherwise. Only a run that succeeded calls this — an
/// errored one keeps its pod, which is what leaves a failure inspectable.
pub async fn stop_finished_sandbox(
    tasks: &TaskCommands,
    sandbox: &dyn SandboxLifecycle,
    task_id: &str,
) {
    let sandbox_id = match tasks.sandbox_to_stop_when_done(task_id).await {
        Ok(Some(sandbox_id)) => sandbox_id,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(task_id, %error, "Failed to read a finished run's sandbox");
            return;
        }
    };
    tracing::info!(
        task_id,
        sandbox_id,
        "Agent run finished, stopping its sandbox"
    );
    if let Err(error) = sandbox.stop(&sandbox_id, SandboxStopReason::System).await {
        // The idle reaper is still the backstop that stops the pod.
        tracing::warn!(task_id, sandbox_id, %error, "Failed to stop a finished run's sandbox");
    }
}
