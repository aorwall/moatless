//! The reaper's silent-turn report, which the Moatless Agent Turn Silent alert
//! reads. Only reports: nothing else acts on a running agent, so the turn
//! holds its sandbox until someone does.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use chrono::{DateTime, Duration, Utc};
use moatless_types::sandbox::AgentStatus;
use sandbox_proto::client::SandboxConnector;
use tracing::warn;

use crate::reaper::agent_status_snapshot;
use crate::reaper_decisions::{agent_may_be_silent, agent_status_from_wire, silent_since};

/// How long a running agent may emit no `agent` event before its turn is
/// logged as silent.
///
/// A healthy turn emits `context_window` on every model response, and a
/// foreground command times out within 10 minutes.
const SILENT_TURN_THRESHOLD_SECS: i64 = 30 * 60;

/// Log each Member whose agent reports `running` but has emitted no `agent`
/// event, nor been seen parked, for [`SILENT_TURN_THRESHOLD_SECS`].
///
/// `last_parked` is the pass's memory across cycles of when each Member was
/// last seen in `waiting`, pruned to `members`; `interval_secs` is the cycle.
pub(crate) async fn report_silent_turns(
    connector: &dyn SandboxConnector,
    last_parked: &Mutex<HashMap<String, DateTime<Utc>>>,
    members: &[&String],
    agent_lifecycle: &HashMap<String, (String, DateTime<Utc>)>,
    agent_activity: &HashMap<String, DateTime<Utc>>,
    interval_secs: u64,
    now: DateTime<Utc>,
) {
    let threshold = Duration::seconds(SILENT_TURN_THRESHOLD_SECS);
    // Probe from one cycle of silence rather than from `threshold`: a
    // question answered before the first pass past `threshold` was never
    // seen parked, and its resumed turn would be logged silent.
    let interval = i64::try_from(interval_secs).unwrap_or(SILENT_TURN_THRESHOLD_SECS);
    let probe_after = Duration::seconds(interval).min(threshold);
    let parked = {
        let mut map = last_parked.lock().unwrap_or_else(PoisonError::into_inner);
        map.retain(|task_id, _| members.contains(&task_id));
        map.clone()
    };
    for &task_id in members {
        let Some(last_activity) = silent_since(
            agent_lifecycle.get(task_id),
            agent_activity.get(task_id).copied(),
            parked.get(task_id).copied(),
            probe_after,
            now,
        ) else {
            continue;
        };
        let Ok(status) = agent_status_snapshot(connector, task_id).await else {
            continue;
        };
        let status_now = agent_status_from_wire(&status.status);
        if status_now == AgentStatus::Waiting {
            last_parked
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(task_id.clone(), now);
        }
        if !agent_may_be_silent(status_now) || now - last_activity <= threshold {
            continue;
        }
        warn!(
            task_id = %task_id,
            last_activity = %last_activity,
            silent_minutes = (now - last_activity).num_minutes(),
            busy_processes = status.busy_processes,
            "Agent turn silent: agent reports running but has emitted no agent event"
        );
    }
}
