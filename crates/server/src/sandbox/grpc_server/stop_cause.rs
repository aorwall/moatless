//! Why a task's previous sandbox container stopped, for the restart note.

use tonic::{Request, Response, Status};
use tracing::warn;

use moatless_tasks::task_event::models::TaskEvent;
use moatless_workspace_types::workspace::{CeilingBound, Memory};
use sandbox_proto::{GetLastStopCauseRequest, GetLastStopCauseResponse, StopCause};

use crate::sandbox::sizing::ResizeView;

use super::state::BackendSandboxServiceImpl;

/// Lifecycle events that end a container. `startup_slow`, `pod_scheduled` and
/// the like describe the replacement and are passed over.
const STOP_EVENTS: &[&str] = &[
    "container_oom_killed",
    "container_restarted",
    "container_terminated",
    "container_crash_loop",
    "pod_evicted",
    "pod_failed",
    "node_reclaimed",
    "pod_deleted",
];

/// Events that report no stop, whatever their sub-type: a resize of a stopped
/// sandbox is published as `stopped`.
const NOT_STOPS: &[&str] = &["sandbox_resized", "resource_pressure"];

/// How many of the newest `sandbox` events are searched. The cause lands just
/// before the replacement's own events, and the previous `pod_ready` ends the
/// search well inside this.
const SEARCH_DEPTH: i64 = 50;

pub(super) async fn get_last_stop_cause(
    service: &BackendSandboxServiceImpl,
    request: Request<GetLastStopCauseRequest>,
) -> Result<Response<GetLastStopCauseResponse>, Status> {
    let task_id = request.get_ref().task_id.clone();
    service.authorizer.authorize(&request, &task_id).await?;

    let task_events = service
        .ingress
        .as_ref()
        .map(|i| i.task_events.clone())
        .ok_or_else(|| Status::failed_precondition("Database not configured"))?;

    let events = task_events
        .list_recent_events(
            &task_id,
            &Some(vec!["sandbox".to_string()]),
            SEARCH_DEPTH,
            0,
        )
        .await
        .map_err(|error| {
            warn!(task_id, %error, "failed to read the sandbox events for the stop cause");
            Status::internal("Failed to read the sandbox events")
        })?;

    let mut cause = last_stop_cause(events.iter().rev());
    if let Some(cause) = cause.as_mut().filter(|c| resource_of(c).is_some()) {
        let view = match service.handlers.as_ref() {
            Some(handlers) => resize_view(&handlers.provision, &task_id).await,
            None => None,
        };
        let resource = resource_of(cause).unwrap_or_default();
        let (limit, bound) = limit_and_bound(view.as_ref(), resource);
        add_resize_hint(cause, &task_id, limit, bound);
    }
    Ok(Response::new(GetLastStopCauseResponse { cause }))
}

/// The task's size and ceiling. `None` when it cannot be read; the note then
/// goes without a hint.
async fn resize_view(
    provision: &crate::sandbox::lifecycle::ProvisionDeps,
    task_id: &str,
) -> Option<ResizeView> {
    let sandbox_id = provision.sandbox_id_for_task(task_id).await.ok()?;
    match provision.resize_view(&sandbox_id).await {
        Ok(view) => Some(view),
        Err(error) => {
            warn!(task_id, %error, "failed to read the sandbox size for the restart note");
            None
        }
    }
}

/// The limit a stop hit, from its kind and the `resourceCause` its event
/// carried.
fn resource_of(cause: &StopCause) -> Option<&'static str> {
    if cause.kind == "container_oom_killed"
        || cause.terminated_reason.as_deref() == Some("OOMKilled")
    {
        return Some("memory");
    }
    match cause.resource.as_deref()? {
        "workspace_volume" => Some("storage"),
        "docker_volume" => Some("docker_volume"),
        "container_ephemeral" => Some("ephemeral_storage"),
        "node_pressure" => Some("node"),
        _ => None,
    }
}

const ASK_A_PERSON: &str = "ask a person to raise the Workspace or deployment ceiling";

/// The current limit and the ceiling for `resource`. A PVC has no storage
/// bound: a resize never grows it.
fn limit_and_bound(
    view: Option<&ResizeView>,
    resource: &str,
) -> (Option<Memory>, Option<CeilingBound<Memory>>) {
    let Some(view) = view else {
        return (None, None);
    };
    let current = view.current();
    match resource {
        "memory" => (current.memory_limit, view.ceiling.memory.clone()),
        "storage" if !view.uses_pvc => (current.storage, view.ceiling.storage.clone()),
        "storage" => (current.storage, None),
        _ => (None, None),
    }
}

/// Fill `resource`, `limit_bytes` and `resize_hint` for a resource stop. The
/// backend never resizes by itself: the hint names a command the agent runs.
fn add_resize_hint(
    cause: &mut StopCause,
    task_id: &str,
    limit: Option<Memory>,
    bound: Option<CeilingBound<Memory>>,
) {
    let Some(resource) = resource_of(cause) else {
        return;
    };
    cause.resource = Some(resource.to_string());
    let flag = match resource {
        "memory" => "--memory",
        "storage" => "--storage --yes",
        "docker_volume" | "ephemeral_storage" => {
            cause.resize_hint = Some(
                "This limit is not resizable: delete build output and caches you no longer need, or ask a person to raise it.".to_string(),
            );
            return;
        }
        _ => return,
    };
    cause.limit_bytes = limit.as_ref().and_then(|l| i64::try_from(l.bytes()).ok());
    cause.resize_hint = Some(match (limit, bound) {
        (Some(limit), Some(bound)) if limit < bound.value => {
            let doubled = Memory::from_bytes(limit.bytes().saturating_mul(2));
            let next = if doubled < bound.value {
                doubled
            } else {
                bound.value.clone()
            };
            let (name, rest) = flag.split_once(' ').unwrap_or((flag, ""));
            let rest = if rest.is_empty() {
                String::new()
            } else {
                format!(" {rest}")
            };
            format!(
                "Run `moat tasks resize {task_id} {name} {next}{rest}`; the ceiling is {}, set by the {}.",
                bound.value,
                bound.source.as_str()
            )
        }
        (_, Some(_)) => format!("This sandbox is at its {resource} ceiling: {ASK_A_PERSON}."),
        (_, None) => format!("This sandbox cannot resize its {resource}: {ASK_A_PERSON}."),
    });
}

/// The newest stop recorded after the previous container's `pod_ready`, from
/// events given newest first.
///
/// Only correct while the caller's own container has not reported Ready: its
/// `pod_ready` would otherwise end the search before the cause.
fn last_stop_cause<'a>(newest_first: impl Iterator<Item = &'a TaskEvent>) -> Option<StopCause> {
    for event in newest_first {
        let payload = &event.payload;
        let field = |name: &str| {
            payload
                .get(name)
                .and_then(|v| v.as_str())
                .map(str::to_string)
        };
        let lifecycle_event = field("lifecycleEvent");
        if lifecycle_event
            .as_deref()
            .is_some_and(|name| NOT_STOPS.contains(&name))
        {
            continue;
        }
        let kind = if event.sub_type == "stopped" {
            "stopped".to_string()
        } else {
            match lifecycle_event {
                Some(ref name) if name == "pod_ready" => return None,
                Some(name) if STOP_EVENTS.contains(&name.as_str()) => name,
                _ => continue,
            }
        };
        return Some(StopCause {
            kind,
            terminated_reason: field("terminatedReason"),
            exit_code: payload
                .get("exitCode")
                .and_then(serde_json::Value::as_i64)
                .and_then(|code| i32::try_from(code).ok()),
            disruption_reason: field("disruptionReason"),
            initiator: field("initiator"),
            occurred_at_unix_ms: event.created_at.timestamp_millis(),
            resize_hint: None,
            resource: field("resourceCause"),
            limit_bytes: None,
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event(sub_type: &str, payload: serde_json::Value) -> TaskEvent {
        TaskEvent {
            id: 0,
            event_id: String::new(),
            task_id: "task-1".to_string(),
            event_type: "sandbox".to_string(),
            sub_type: sub_type.to_string(),
            is_error: false,
            agent_profile: None,
            turn_number: None,
            payload,
            timestamp: String::new(),
            created_at: chrono::Utc::now(),
        }
    }

    /// The incident's order, newest first: the replacement's init events land
    /// around the kill that preceded them.
    #[test]
    fn the_kill_after_the_previous_ready_is_the_cause() {
        let events = [
            event("initializing", json!({"reason": "RepositoryRestored"})),
            event(
                "initializing",
                json!({"lifecycleEvent": "startup_slow", "disruptionReason": "Unhealthy"}),
            ),
            event(
                "initializing",
                json!({"lifecycleEvent": "container_oom_killed", "exitCode": 137, "terminatedReason": "OOMKilled"}),
            ),
            event("workspace_synced", json!({"ok": true})),
            event("ready", json!({"lifecycleEvent": "pod_ready"})),
        ];

        let cause = last_stop_cause(events.iter()).expect("a cause");

        assert_eq!(cause.kind, "container_oom_killed");
        assert_eq!(cause.exit_code, Some(137));
        assert_eq!(cause.terminated_reason.as_deref(), Some("OOMKilled"));
    }

    /// A kill older than the previous container's Ready belongs to an earlier
    /// restart, so it says nothing about this one.
    #[test]
    fn a_kill_before_the_previous_ready_is_not_the_cause() {
        let events = [
            event("workspace_synced", json!({"ok": true})),
            event("ready", json!({"lifecycleEvent": "pod_ready"})),
            event(
                "initializing",
                json!({"lifecycleEvent": "container_restarted", "exitCode": 137}),
            ),
        ];

        assert_eq!(last_stop_cause(events.iter()), None);
    }

    #[test]
    fn a_deliberate_stop_names_who_stopped_it() {
        let events = [event(
            "stopped",
            json!({"initiator": "reaper", "lifecycleEvent": "idle_reaped"}),
        )];

        let cause = last_stop_cause(events.iter()).expect("a cause");

        assert_eq!(cause.kind, "stopped");
        assert_eq!(cause.initiator.as_deref(), Some("reaper"));
    }

    fn q(value: &str) -> Memory {
        value.parse().expect("quantity")
    }

    fn bound(value: &str) -> CeilingBound<Memory> {
        CeilingBound {
            value: q(value),
            source: moatless_workspace_types::workspace::CeilingSource::Deployment,
        }
    }

    fn stop(kind: &str, terminated_reason: Option<&str>, resource: Option<&str>) -> StopCause {
        StopCause {
            kind: kind.to_string(),
            terminated_reason: terminated_reason.map(str::to_string),
            resource: resource.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn an_oom_with_headroom_suggests_doubling_up_to_the_ceiling() {
        let mut cause = stop("container_oom_killed", Some("OOMKilled"), None);
        add_resize_hint(&mut cause, "t1", Some(q("8Gi")), Some(bound("32Gi")));
        assert_eq!(cause.resource.as_deref(), Some("memory"));
        assert_eq!(cause.limit_bytes, Some(8 * 1024 * 1024 * 1024));
        let hint = cause.resize_hint.expect("hint");
        assert!(
            hint.contains("moat tasks resize t1 --memory 16Gi`"),
            "{hint}"
        );
        assert!(hint.contains("32Gi, set by the deployment"), "{hint}");

        let mut near = stop("container_restarted", Some("OOMKilled"), None);
        add_resize_hint(&mut near, "t1", Some(q("24Gi")), Some(bound("32Gi")));
        assert!(near.resize_hint.expect("hint").contains("--memory 32Gi`"));
    }

    #[test]
    fn an_oom_at_the_ceiling_or_without_one_asks_a_person() {
        let mut at = stop("container_oom_killed", None, None);
        add_resize_hint(&mut at, "t1", Some(q("32Gi")), Some(bound("32Gi")));
        assert!(
            at.resize_hint
                .expect("hint")
                .contains("at its memory ceiling")
        );

        let mut none = stop("container_oom_killed", None, None);
        add_resize_hint(&mut none, "t1", Some(q("8Gi")), None);
        assert!(
            none.resize_hint
                .expect("hint")
                .contains("cannot resize its memory")
        );
    }

    #[test]
    fn a_full_workspace_volume_suggests_storage_only_for_an_emptydir() {
        let mut empty_dir = stop("pod_evicted", None, Some("workspace_volume"));
        add_resize_hint(&mut empty_dir, "t1", Some(q("10Gi")), Some(bound("100Gi")));
        assert_eq!(empty_dir.resource.as_deref(), Some("storage"));
        assert!(
            empty_dir
                .resize_hint
                .expect("hint")
                .contains("moat tasks resize t1 --storage 20Gi --yes`")
        );

        // `limit_and_bound` gives a PVC no bound.
        let mut pvc = stop("pod_evicted", None, Some("workspace_volume"));
        add_resize_hint(&mut pvc, "t1", Some(q("10Gi")), None);
        assert!(
            pvc.resize_hint
                .expect("hint")
                .contains("cannot resize its storage")
        );
    }

    #[test]
    fn node_pressure_gets_no_hint_and_fixed_limits_say_so() {
        let mut node = stop("pod_evicted", None, Some("node_pressure"));
        add_resize_hint(&mut node, "t1", None, None);
        assert_eq!(node.resource.as_deref(), Some("node"));
        assert_eq!(node.resize_hint, None);

        let mut docker = stop("pod_evicted", None, Some("docker_volume"));
        add_resize_hint(&mut docker, "t1", None, None);
        assert!(docker.resize_hint.expect("hint").contains("not resizable"));

        let mut plain = stop("pod_failed", None, None);
        add_resize_hint(&mut plain, "t1", None, None);
        assert_eq!((plain.resource, plain.resize_hint), (None, None));
    }

    #[test]
    fn a_resize_is_not_a_stop() {
        let events = [
            event(
                "stopped",
                json!({"lifecycleEvent": "sandbox_resized", "message": "memory 8Gi → 16Gi"}),
            ),
            event(
                "initializing",
                json!({"lifecycleEvent": "pod_evicted", "resourceCause": "workspace_volume"}),
            ),
        ];
        let cause = last_stop_cause(events.iter()).expect("a cause");
        assert_eq!(cause.kind, "pod_evicted");
        assert_eq!(cause.resource.as_deref(), Some("workspace_volume"));
    }
}
