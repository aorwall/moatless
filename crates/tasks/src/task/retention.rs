//! Deletes Tasks closed longer ago than `SandboxConfig::task_retention_days`,
//! through [`delete_task`], so a retained Task and a deleted one leave the
//! same rows behind.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use moatless_core::db::DbPool;
use moatless_ports::sandbox::SandboxLifecycle;
use moatless_types::access_control::ScopeContext;

use super::bindings::TaskBindings;
use super::error::TaskError;
use super::operations::TaskCommands;
use super::removal::delete_task;
use super::removal_dao::expired_task_ids;
use crate::artifact::operations::Artifacts;

const SWEEP_INTERVAL: Duration = Duration::from_hours(1);

/// Tasks deleted per sweep, oldest close first, so one sweep stays short.
const SWEEP_LIMIT: i64 = 100;

/// What [`delete_task`] needs, which the HTTP delete handler also holds.
#[derive(Clone)]
pub struct TaskRemoval {
    pub sandbox: Arc<dyn SandboxLifecycle>,
    pub bindings: Arc<dyn TaskBindings>,
    pub tasks: Arc<TaskCommands>,
    pub artifacts: Arc<Artifacts>,
}

/// Run a retention sweep every hour until cancelled. `retention_days` must be
/// above 0; the caller spawns nothing for 0.
///
/// Every replica sweeps. Two that pick the same Task both try it, and the
/// later one gets `NotFound`, which is skipped.
pub fn spawn_task_retention(
    pool: DbPool,
    removal: TaskRemoval,
    retention_days: u64,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    metrics::describe_counter!(
        "moatless_tasks_retention_deleted_total",
        "Tasks deleted because they closed longer ago than TASK_RETENTION_DAYS"
    );
    metrics::describe_counter!(
        "moatless_tasks_retention_failed_total",
        "Deletes of tasks past TASK_RETENTION_DAYS that failed; each task is retried after a restart"
    );
    tokio::spawn(async move {
        // Skipped until this process restarts, so a delete that keeps failing
        // cannot hold the front of the oldest-first list.
        let mut failed = HashSet::new();
        let mut ticker = tokio::time::interval(SWEEP_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                _ = ticker.tick() => sweep(&pool, &removal, retention_days, &mut failed, &cancel).await,
            }
        }
        info!("Task retention stopped");
    })
}

async fn sweep(
    pool: &DbPool,
    removal: &TaskRemoval,
    retention_days: u64,
    failed: &mut HashSet<String>,
    cancel: &CancellationToken,
) {
    let ids = match expired_task_ids(
        pool,
        retention_days,
        SWEEP_LIMIT,
        &failed.iter().cloned().collect::<Vec<_>>(),
    )
    .await
    {
        Ok(ids) => ids,
        Err(error) => {
            warn!(%error, "Failed to list tasks past their retention");
            return;
        }
    };
    let mut deleted = 0_u64;
    for task_id in ids {
        if cancel.is_cancelled() {
            break;
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "retention deletes closed tasks of every owner"
        )]
        let ctx = ScopeContext::system();
        match delete_task(
            removal.sandbox.as_ref(),
            removal.bindings.as_ref(),
            removal.tasks.as_ref(),
            removal.artifacts.as_ref(),
            &ctx,
            task_id.clone(),
        )
        .await
        {
            Ok(()) => deleted += 1,
            // A side chat its parent's delete already took, or another replica.
            Err(TaskError::NotFound(_)) => debug!(task_id, "Task already deleted"),
            Err(error) => {
                warn!(task_id, %error, "Failed to delete a task past its retention");
                metrics::counter!("moatless_tasks_retention_failed_total").increment(1);
                failed.insert(task_id);
            }
        }
    }
    if deleted > 0 {
        metrics::counter!("moatless_tasks_retention_deleted_total").increment(deleted);
        info!(
            deleted,
            retention_days, "Deleted tasks past their retention"
        );
    }
}
