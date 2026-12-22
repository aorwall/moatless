//! Sandboxes short of memory or disk, published on `subscribeServerConfig` as
//! `hostPressureUpdated`.
//!
//! T3 describes one machine all threads share, and a Moatless deployment has a
//! Sandbox per Task or shared checkout. The machine levels are always calm;
//! the fork's `sandboxes` list carries one entry per affected Sandbox.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use moatless_core::change_feed::listing::ListingHead;
use moatless_tasks::task_listing::PressuredSandbox;
use moatless_types::access_control::ScopeContext;
use moatless_types::sandbox::ResourcePressure;
use serde_json::{Value, json};
use tokio::sync::watch;
use tracing::warn;

use crate::change_watch::next_change;
use crate::reads::T3Reads;
use crate::subscription::StreamSink;

/// The Sandboxes under pressure across the deployment, as one replica last
/// read them.
pub(crate) type PressuredSandboxes = Arc<Vec<PressuredSandbox>>;

/// The shortest gap between two re-reads of who may see a standing warning.
/// The listing moves on every Task write, and only a follow, a close or an
/// access change matters here.
const ACCESS_RECHECK_GAP: Duration = Duration::from_secs(10);

/// How long a failed access read waits before the next try.
const RETRY: Duration = Duration::from_secs(5);

/// Sends one viewer their Sandboxes under pressure, each time that changes.
///
/// The first event is always sent: a client carries its last pressure across a
/// reconnect, and only an event clears it. Returns when the socket or the
/// poller is gone.
pub(crate) async fn watch_pressure(
    sink: StreamSink,
    reads: T3Reads,
    viewer: ScopeContext,
    mut pressured: watch::Receiver<Option<PressuredSandboxes>>,
    mut listing: watch::Receiver<Option<ListingHead>>,
) {
    let Some(mut current) = next_change(&mut pressured, None, |_| true).await else {
        return;
    };
    let mut sent: Option<Value> = None;
    loop {
        // Taken before the read, so an access change during it is not missed.
        let listed = listing.borrow().clone();
        match visible(&reads, &viewer, &current).await {
            Ok(payload) => {
                if sent.as_ref() != Some(&payload) {
                    if !sink.send(event(&payload)).await {
                        return;
                    }
                    sent = Some(payload);
                }
            }
            Err(error) => {
                warn!(%error, user_id = %viewer.user_id, "Failed to read who may see sandbox pressure");
                tokio::time::sleep(RETRY).await;
                if let Some(latest) = pressured.borrow().clone() {
                    current = latest;
                }
                continue;
            }
        }
        let recheck = async {
            if current.is_empty() {
                std::future::pending::<()>().await;
            }
            tokio::time::sleep(ACCESS_RECHECK_GAP).await;
            next_change(&mut listing, listed.as_ref(), |_| true).await
        };
        tokio::select! {
            changed = next_change(&mut pressured, Some(&current), |_| true) => match changed {
                Some(changed) => current = changed,
                None => return,
            },
            moved = recheck => if moved.is_none() {
                return;
            },
        }
    }
}

/// The `HostPressure` payload for one viewer: only Tasks in their own sidebar,
/// which is the ones they follow and may still read.
async fn visible(
    reads: &T3Reads,
    viewer: &ScopeContext,
    pressured: &[PressuredSandbox],
) -> Result<Value, sqlx::Error> {
    let task_ids: Vec<String> = pressured
        .iter()
        .flat_map(|sandbox| sandbox.task_ids.iter().cloned())
        .collect();
    let listed: HashSet<String> = if task_ids.is_empty() {
        HashSet::new()
    } else {
        let rows = reads
            .conversations()
            .list_followed_by_ids(viewer, &task_ids);
        reads
            .poll_gate()
            .run(rows)
            .await?
            .into_iter()
            .map(|conversation| conversation.task_id)
            .collect()
    };
    let sandboxes: Vec<Value> = pressured
        .iter()
        .filter_map(|sandbox| entry(sandbox, &listed))
        .collect();
    Ok(json!({
        "memory": "none",
        "cpu": "none",
        "io": "none",
        "disk": "none",
        "diskFreeBytes": null,
        "heaviestAgents": [],
        "sandboxes": sandboxes
    }))
}

/// One Sandbox's entry, `None` when the viewer lists no Task in it.
fn entry(sandbox: &PressuredSandbox, listed: &HashSet<String>) -> Option<Value> {
    let thread_ids: Vec<&String> = sandbox
        .task_ids
        .iter()
        .filter(|task_id| listed.contains(*task_id))
        .collect();
    if thread_ids.is_empty() {
        return None;
    }
    let pressure = &sandbox.pressure;
    let mut entry = json!({
        "sandboxId": sandbox.sandbox_id,
        "threadIds": thread_ids,
        "severeSince": {}
    });
    let kinds = [("memory", &pressure.memory), ("disk", &pressure.disk)];
    for (kind, resource) in kinds {
        entry[kind] = json!(if resource.is_some() { "severe" } else { "none" });
        // Absent, not null, while calm: the keys are `optionalKey`.
        if let Some(resource) = resource {
            entry[format!("{kind}Usage")] = usage(resource);
            entry["severeSince"][kind] = json!(resource.since.timestamp_millis());
        }
    }
    if let Some(killed) = pressure.oom_killed_at {
        entry["oomKilledAt"] = json!(killed.timestamp_millis());
    }
    Some(entry)
}

fn usage(resource: &ResourcePressure) -> Value {
    json!({ "usedBytes": resource.used_bytes, "limitBytes": resource.limit_bytes })
}

fn event(payload: &Value) -> Value {
    json!({ "version": 1, "type": "hostPressureUpdated", "payload": payload })
}

#[cfg(test)]
#[path = "host_pressure_tests.rs"]
mod tests;
