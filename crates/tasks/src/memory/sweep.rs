//! Deletes the memory rows nothing reads any more, as [`MemoryDao::sweep`]
//! names them.
//!
//! [`MemoryDao::sweep`]: super::dao::MemoryDao::sweep

use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::operations::Memories;

const SWEEP_INTERVAL: Duration = Duration::from_hours(1);

/// How long a closed Task's `task` scope entries and reads outlive it, so a
/// Task reopened soon after it closed still finds them.
const CLOSED_FOR: Duration = Duration::from_hours(7 * 24);

/// How long an admin's `delete` event outlives its entry.
const DELETED_FOR: Duration = Duration::from_hours(90 * 24);

/// Rows of each kind deleted per sweep, so one sweep stays short.
const SWEEP_LIMIT: i64 = 1000;

/// Run a memory sweep every hour until cancelled. Every replica sweeps; two
/// deleting the same row is harmless.
pub fn spawn_memory_sweep(memories: Arc<Memories>, cancel: CancellationToken) -> JoinHandle<()> {
    metrics::describe_counter!(
        "moatless_memory_swept_total",
        "Expired memory entries, empty claim markers, closed Tasks' memory rows and orphaned events deleted"
    );
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(SWEEP_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                _ = ticker.tick() => match memories.store.sweep(CLOSED_FOR, DELETED_FOR, SWEEP_LIMIT).await {
                    Ok(0) => {}
                    Ok(deleted) => {
                        metrics::counter!("moatless_memory_swept_total").increment(deleted);
                        info!(deleted, "Swept memory rows");
                    }
                    Err(error) => warn!(%error, "Memory sweep failed"),
                },
            }
        }
        info!("Memory sweep stopped");
    })
}
