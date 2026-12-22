//! The reaper's stranded-inbox pass: re-wake an open Task holding a message that
//! nothing is set to deliver, or a turn a stop cut off that nothing will resume.
//!
//! The Sandbox reconciler re-notifies a pending wake only while the message
//! supersedes the Sandbox's intent, so one a later idle stop overtook waits
//! for the next send; this pass is the backstop for that and any lost wake.

use std::collections::HashMap;
use std::sync::Mutex;

use chrono::{DateTime, Duration, Utc};
use moatless_ports::sandbox::SandboxWaker;
use moatless_tasks::message::operations::Messages;
use tracing::warn;

/// How long a pending message or a cut-off turn may wait before it counts as
/// stranded. Above a cold start's provision and restore time.
const STRANDED_AFTER_MINUTES: i64 = 10;

/// The least time between two re-wakes of one Task, so a pod that keeps
/// refusing the delivery is woken and logged on this cadence, not each cycle.
const REWAKE_SPACING_MINUTES: i64 = 15;

/// Wake every stranded Task, at most once per [`REWAKE_SPACING_MINUTES`].
///
/// `rewoken` is the pass's memory across cycles, pruned to the Tasks still
/// stranded. Returns each Task woken with its wait, in minutes.
pub async fn rewake_stranded_inboxes(
    messages: &Messages,
    waker: &dyn SandboxWaker,
    rewoken: &Mutex<HashMap<String, DateTime<Utc>>>,
    now: DateTime<Utc>,
) -> Vec<(String, i64)> {
    let stranded = match messages
        .stranded_inboxes(now - Duration::minutes(STRANDED_AFTER_MINUTES))
        .await
    {
        Ok(stranded) => stranded,
        Err(e) => {
            warn!(error = %e, "stranded-inbox: failed to list stranded inboxes");
            return Vec::new();
        }
    };

    let due: Vec<(String, DateTime<Utc>)> = {
        let mut rewoken = rewoken
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        rewoken.retain(|task_id, _| stranded.iter().any(|(id, _)| id == task_id));
        stranded
            .into_iter()
            .filter(|(task_id, _)| {
                let due = rewoken.get(task_id).is_none_or(|at| {
                    now.signed_duration_since(*at) >= Duration::minutes(REWAKE_SPACING_MINUTES)
                });
                if due {
                    rewoken.insert(task_id.clone(), now);
                }
                due
            })
            .collect()
    };

    let mut woken = Vec::with_capacity(due.len());
    for (task_id, waiting_since) in due {
        let waiting_minutes = now.signed_duration_since(waiting_since).num_minutes();
        warn!(
            task_id = %task_id,
            waiting_since = %waiting_since,
            waiting_minutes,
            "stranded-inbox: a message has had no turn, or its turn was cut off; re-waking the task"
        );
        metrics::counter!("inbox_stranded_rewakes_total").increment(1);
        if let Err(e) = waker.wake(&task_id).await {
            warn!(task_id = %task_id, error = %e, "stranded-inbox: re-wake failed");
        }
        woken.push((task_id, waiting_minutes));
    }
    woken
}
