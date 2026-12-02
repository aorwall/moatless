//! In-place resize of a running sandbox pod through the `pods/resize`
//! subresource (Kubernetes 1.33+).
//!
//! Only the `sandbox` container's CPU and memory change. The Deployment
//! template keeps the size the pod was built with, so a pod the `ReplicaSet`
//! recreates comes back at that size: [`restore_lost_resize`] sends the patch
//! again when the plan has outgrown the live pod.

use std::collections::BTreeMap;
use std::time::Duration;

use k8s_openapi::api::core::v1::{Pod, ResourceRequirements};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use kube::Api;
use kube::api::{ListParams, Patch, PatchParams};
use tracing::{info, warn};

use moatless_sandbox_runtime::error::SandboxError;
use moatless_sandbox_runtime::runtime::InPlaceOutcome;
use moatless_workspace_types::workspace::{Cpu, Memory};

use crate::client::K8sClient;
use crate::pod_status::pick_best_pod;

const POLL_INTERVAL: Duration = Duration::from_secs(1);
const POLL_TIMEOUT: Duration = Duration::from_secs(60);

/// Where a pod's resize stands, read from its conditions and status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResizeState {
    /// The container status reports the target.
    Done,
    /// `PodResizePending` with reason `Infeasible`.
    Infeasible,
    /// `PodResizePending` with reason `Deferred`.
    Deferred,
    /// `PodResizeInProgress`, or no condition yet and the status still differs.
    InProgress,
}

/// The strategic-merge patch for `pods/resize`. It names only the `sandbox`
/// container and only CPU and memory, so the other keys stay as they are.
pub(crate) fn resize_patch(target: &ResourceRequirements) -> serde_json::Value {
    serde_json::json!({
        "spec": {
            "containers": [{
                "name": "sandbox",
                "resources": {
                    "requests": compute(target.requests.as_ref()),
                    "limits": compute(target.limits.as_ref()),
                },
            }],
        },
    })
}

fn compute(map: Option<&BTreeMap<String, Quantity>>) -> BTreeMap<String, Quantity> {
    map.into_iter()
        .flatten()
        .filter(|(name, _)| matches!(name.as_str(), "cpu" | "memory"))
        .map(|(name, quantity)| (name.clone(), quantity.clone()))
        .collect()
}

/// The `sandbox` container's resources as the kubelet reports them.
fn live_resources(pod: &Pod) -> Option<&ResourceRequirements> {
    pod.status
        .as_ref()?
        .container_statuses
        .as_ref()?
        .iter()
        .find(|status| status.name == "sandbox")?
        .resources
        .as_ref()
}

/// The `sandbox` container's resources as the pod spec asks for them. A
/// `pods/resize` patch changes these before the kubelet applies it.
fn spec_resources(pod: &Pod) -> Option<&ResourceRequirements> {
    pod.spec
        .as_ref()?
        .containers
        .iter()
        .find(|container| container.name == "sandbox")?
        .resources
        .as_ref()
}

/// One quantity by value: `"4"` equals `"4000m"`, `"16Gi"` equals its bytes.
fn value_of(name: &str, quantity: &Quantity) -> Option<u64> {
    match name {
        "cpu" => quantity.0.parse::<Cpu>().ok().map(|cpu| cpu.millicores()),
        _ => quantity
            .0
            .parse::<Memory>()
            .ok()
            .map(|memory| memory.bytes()),
    }
}

/// Compare each CPU and memory value of `target` with `live`. `None` when a
/// value is missing or does not parse.
fn compare(
    live: &ResourceRequirements,
    target: &ResourceRequirements,
) -> Option<Vec<std::cmp::Ordering>> {
    let mut out = Vec::new();
    for (live_map, target_map) in [
        (live.requests.as_ref(), target.requests.as_ref()),
        (live.limits.as_ref(), target.limits.as_ref()),
    ] {
        for (name, wanted) in compute(target_map) {
            let have = live_map?.get(&name)?;
            out.push(value_of(&name, have)?.cmp(&value_of(&name, &wanted)?));
        }
    }
    Some(out)
}

/// Whether the pod already runs with `target`'s CPU and memory.
pub(crate) fn runs_with(pod: &Pod, target: &ResourceRequirements) -> bool {
    live_resources(pod)
        .and_then(|live| compare(live, target))
        .is_some_and(|orders| orders.iter().all(|o| o.is_eq()))
}

/// Whether the pod spec asks for `target` and the pod already runs with it. A
/// live size alone is not enough: a deferred patch leaves the spec above it.
fn settled_at(pod: &Pod, target: &ResourceRequirements) -> bool {
    runs_with(pod, target)
        && spec_resources(pod)
            .and_then(|spec| compare(spec, target))
            .is_some_and(|orders| orders.iter().all(|o| o.is_eq()))
}

/// Whether `target` raises some CPU or memory value of the live pod and lowers
/// none: the only change [`restore_lost_resize`] sends.
pub(crate) fn plan_outgrows(pod: &Pod, target: &ResourceRequirements) -> bool {
    live_resources(pod)
        .and_then(|live| compare(live, target))
        .is_some_and(|orders| orders.iter().all(|o| o.is_le()) && orders.iter().any(|o| o.is_lt()))
}

/// Read where the pod's resize to `target` stands.
pub(crate) fn resize_state(pod: &Pod, target: &ResourceRequirements) -> ResizeState {
    let conditions = pod
        .status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .into_iter()
        .flatten();
    let mut in_progress = false;
    for condition in conditions.filter(|c| c.status == "True") {
        match (condition.type_.as_str(), condition.reason.as_deref()) {
            ("PodResizePending", Some("Infeasible")) => return ResizeState::Infeasible,
            ("PodResizePending", _) => return ResizeState::Deferred,
            ("PodResizeInProgress", _) => in_progress = true,
            _ => {}
        }
    }
    if !in_progress && runs_with(pod, target) {
        ResizeState::Done
    } else {
        ResizeState::InProgress
    }
}

/// The task's live sandbox pod, if one is running and not terminating.
async fn running_pod(k8s: &K8sClient, task_id: &str) -> Result<Option<Pod>, SandboxError> {
    let pods: Api<Pod> = Api::namespaced(k8s.client.clone(), k8s.namespace());
    let list = pods
        .list(&ListParams::default().labels(&format!("moatless.io/task-id={task_id}")))
        .await
        .map_err(|e| SandboxError::KubeError(Box::new(e)))?;
    Ok(pick_best_pod(&list.items)
        .filter(|pod| pod.metadata.deletion_timestamp.is_none())
        .filter(|pod| pod.status.as_ref().and_then(|s| s.phase.as_deref()) == Some("Running"))
        .cloned())
}

/// Send the resize patch. `Ok(false)` when the API refuses the subresource
/// (403, 404, 405, 422): no permission, an older cluster, or a change the pod
/// cannot take in place.
async fn send_patch(
    k8s: &K8sClient,
    name: &str,
    target: &ResourceRequirements,
) -> Result<bool, SandboxError> {
    let pods: Api<Pod> = Api::namespaced(k8s.client.clone(), k8s.namespace());
    match pods
        .patch_subresource(
            "resize",
            name,
            &PatchParams::default(),
            &Patch::Strategic(resize_patch(target)),
        )
        .await
    {
        Ok(_) => Ok(true),
        Err(kube::Error::Api(ref e)) if matches!(e.code, 403 | 404 | 405 | 422) => {
            info!(pod = name, code = e.code, reason = %e.reason, "pods/resize refused");
            Ok(false)
        }
        Err(e) => Err(SandboxError::KubeError(Box::new(e))),
    }
}

/// Resize the task's running pod to `target` and wait up to a minute for the
/// kubelet to apply it. A timeout answers [`InPlaceOutcome::Deferred`].
pub(crate) async fn resize_in_place(
    k8s: &K8sClient,
    task_id: &str,
    target: &ResourceRequirements,
) -> Result<InPlaceOutcome, SandboxError> {
    let Some(pod) = running_pod(k8s, task_id).await? else {
        return Ok(InPlaceOutcome::Unsupported);
    };
    if settled_at(&pod, target) {
        return Ok(InPlaceOutcome::Applied);
    }
    let Some(name) = pod.metadata.name.clone() else {
        return Ok(InPlaceOutcome::Unsupported);
    };
    if !send_patch(k8s, &name, target).await? {
        return Ok(InPlaceOutcome::Unsupported);
    }

    let pods: Api<Pod> = Api::namespaced(k8s.client.clone(), k8s.namespace());
    let deadline = tokio::time::Instant::now() + POLL_TIMEOUT;
    let mut last = ResizeState::InProgress;
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(POLL_INTERVAL).await;
        let pod = match pods.get(&name).await {
            Ok(pod) => pod,
            Err(error) => {
                warn!(pod = %name, %error, "reading the pod during a resize failed; retrying");
                continue;
            }
        };
        last = resize_state(&pod, target);
        match last {
            ResizeState::Done => return Ok(InPlaceOutcome::Applied),
            ResizeState::Infeasible => return Ok(InPlaceOutcome::Infeasible),
            ResizeState::Deferred | ResizeState::InProgress => {}
        }
    }
    info!(pod = %name, state = ?last, "in-place resize did not finish in time");
    Ok(InPlaceOutcome::Deferred)
}

/// Send the plan's size to a running pod that came back smaller, as one the
/// `ReplicaSet` recreated after an eviction does. Best effort: the outcome is
/// only logged.
pub(crate) async fn restore_lost_resize(
    k8s: &K8sClient,
    task_id: &str,
    target: &ResourceRequirements,
) {
    let pod = match running_pod(k8s, task_id).await {
        Ok(Some(pod)) => pod,
        Ok(None) => return,
        Err(error) => {
            warn!(task_id, %error, "could not read the pod to compare its size with the plan");
            return;
        }
    };
    if !plan_outgrows(&pod, target) {
        return;
    }
    let Some(name) = pod.metadata.name.as_deref() else {
        return;
    };
    match send_patch(k8s, name, target).await {
        Ok(true) => info!(
            task_id,
            pod = name,
            "sent the stored resize to a pod built smaller"
        ),
        Ok(false) => info!(
            task_id,
            pod = name,
            "pod built smaller than its plan; resize refused"
        ),
        Err(error) => warn!(task_id, pod = name, %error, "resending the stored resize failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::api::core::v1::{ContainerStatus, PodCondition, PodStatus};

    fn resources(cpu: (&str, &str), memory: (&str, &str)) -> ResourceRequirements {
        ResourceRequirements {
            requests: Some(BTreeMap::from([
                ("cpu".to_string(), Quantity(cpu.0.to_string())),
                ("memory".to_string(), Quantity(memory.0.to_string())),
                ("ephemeral-storage".to_string(), Quantity("6Gi".to_string())),
            ])),
            limits: Some(BTreeMap::from([
                ("cpu".to_string(), Quantity(cpu.1.to_string())),
                ("memory".to_string(), Quantity(memory.1.to_string())),
            ])),
            ..Default::default()
        }
    }

    fn pod(live: ResourceRequirements, conditions: &[(&str, Option<&str>)]) -> Pod {
        Pod {
            status: Some(PodStatus {
                phase: Some("Running".to_string()),
                container_statuses: Some(vec![
                    ContainerStatus {
                        name: "dind".to_string(),
                        ..Default::default()
                    },
                    ContainerStatus {
                        name: "sandbox".to_string(),
                        resources: Some(live),
                        ..Default::default()
                    },
                ]),
                conditions: Some(
                    conditions
                        .iter()
                        .map(|(type_, reason)| PodCondition {
                            type_: (*type_).to_string(),
                            status: "True".to_string(),
                            reason: reason.map(str::to_string),
                            ..Default::default()
                        })
                        .collect(),
                ),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn the_patch_targets_only_the_sandbox_cpu_and_memory() {
        let patch = resize_patch(&resources(("1", "4"), ("2Gi", "16Gi")));
        let containers = patch["spec"]["containers"].as_array().unwrap();
        assert_eq!(containers.len(), 1);
        assert_eq!(containers[0]["name"], "sandbox");
        assert_eq!(containers[0]["resources"]["limits"]["memory"], "16Gi");
        assert_eq!(containers[0]["resources"]["requests"]["cpu"], "1");
        assert!(
            containers[0]["resources"]["requests"]
                .get("ephemeral-storage")
                .is_none()
        );
    }

    #[test]
    fn conditions_map_to_the_resize_state() {
        let target = resources(("1", "4"), ("2Gi", "16Gi"));
        let applied = pod(resources(("1000m", "4"), ("2Gi", "17179869184")), &[]);
        assert_eq!(resize_state(&applied, &target), ResizeState::Done);

        let old = resources(("1", "4"), ("2Gi", "8Gi"));
        for (conditions, state) in [
            (
                vec![("PodResizePending", Some("Infeasible"))],
                ResizeState::Infeasible,
            ),
            (
                vec![("PodResizePending", Some("Deferred"))],
                ResizeState::Deferred,
            ),
            (vec![("PodResizeInProgress", None)], ResizeState::InProgress),
            (vec![], ResizeState::InProgress),
        ] {
            assert_eq!(resize_state(&pod(old.clone(), &conditions), &target), state);
        }
        let in_progress_at_target = pod(target.clone(), &[("PodResizeInProgress", None)]);
        assert_eq!(
            resize_state(&in_progress_at_target, &target),
            ResizeState::InProgress
        );
    }

    #[test]
    fn a_pod_with_a_deferred_patch_is_not_settled_at_its_live_size() {
        use k8s_openapi::api::core::v1::{Container, PodSpec};
        let old = resources(("1", "4"), ("2Gi", "8Gi"));
        let mut deferred = pod(old.clone(), &[("PodResizePending", Some("Deferred"))]);
        deferred.spec = Some(PodSpec {
            containers: vec![Container {
                name: "sandbox".to_string(),
                resources: Some(resources(("1", "4"), ("4Gi", "16Gi"))),
                ..Default::default()
            }],
            ..Default::default()
        });
        assert!(runs_with(&deferred, &old));
        assert!(
            !settled_at(&deferred, &old),
            "the revert must still be sent"
        );
        deferred.spec.as_mut().unwrap().containers[0].resources = Some(old.clone());
        assert!(settled_at(&deferred, &old));
    }

    #[test]
    fn a_pod_built_smaller_than_its_plan_is_resized_again() {
        let live = pod(resources(("1", "4"), ("2Gi", "8Gi")), &[]);
        assert!(plan_outgrows(
            &live,
            &resources(("1", "4"), ("4Gi", "16Gi"))
        ));
        assert!(!plan_outgrows(
            &live,
            &resources(("1", "4"), ("2Gi", "8Gi"))
        ));
        // A plan that lowers any value is left to a rebuild.
        assert!(!plan_outgrows(
            &live,
            &resources(("1", "2"), ("2Gi", "16Gi"))
        ));
        // A pod whose status reports no resources is left alone.
        let unknown = Pod::default();
        assert!(!plan_outgrows(
            &unknown,
            &resources(("1", "4"), ("4Gi", "16Gi"))
        ));
    }
}
