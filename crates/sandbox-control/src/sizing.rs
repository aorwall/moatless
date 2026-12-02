//! What size a sandbox's container gets: the deployment defaults, the
//! deployment cap, the Workspace's `resources` and ceiling, and the size an
//! agent resized its task to.
//!
//! [`SandboxSizing::apply`] is the one place a plan's size is decided, so a
//! start, a restart, a redeploy and a resize all agree on it.

use moatless_core::config::SandboxConfig;
use moatless_sandbox_runtime::provisioning::RepoConfig;
use moatless_workspace_types::workspace::{
    CeilingBound, CeilingSource, Cpu, EffectiveCeiling, Memory, ResourceCeiling, ResourceConfig,
};
use serde::{Deserialize, Serialize};

/// The size an agent asked for its sandbox, kept on the `sandboxes` row for
/// the life of the task.
///
/// `cpu` and `memory` are limits; the matching request scales with them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<Cpu>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<Memory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<Memory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docker_access: Option<bool>,
}

impl ResourceOverride {
    pub fn is_empty(&self) -> bool {
        self.cpu.is_none()
            && self.memory.is_none()
            && self.storage.is_none()
            && self.docker_access.is_none()
    }

    /// `next` laid over `self`: each field `next` sets replaces this one.
    #[must_use]
    pub fn merged(&self, next: &Self) -> Self {
        Self {
            cpu: next.cpu.clone().or_else(|| self.cpu.clone()),
            memory: next.memory.clone().or_else(|| self.memory.clone()),
            storage: next.storage.clone().or_else(|| self.storage.clone()),
            docker_access: next.docker_access.or(self.docker_access),
        }
    }
}

/// A resize value that the [`EffectiveCeiling`] refuses.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{field} {value} is above the ceiling {}", limit.as_deref().unwrap_or("(not resizable)"))]
pub struct CeilingExceeded {
    /// `cpu`, `memory`, `storage` or `docker`.
    pub field: &'static str,
    pub value: String,
    /// The bound, or `None` when the field is not resizable.
    pub limit: Option<String>,
    /// Who set the bound; `None` when no bound exists.
    pub set_by: Option<CeilingSource>,
}

/// Refuse the first field of `request` above its bound in `ceiling`. Turning
/// Docker access off is always allowed.
pub fn check_ceiling(
    ceiling: &EffectiveCeiling,
    request: &ResourceOverride,
) -> Result<(), CeilingExceeded> {
    fn within<T: Ord + std::fmt::Display>(
        field: &'static str,
        value: Option<&T>,
        bound: Option<&CeilingBound<T>>,
    ) -> Result<(), CeilingExceeded> {
        let Some(value) = value else { return Ok(()) };
        match bound {
            Some(bound) if *value <= bound.value => Ok(()),
            _ => Err(CeilingExceeded {
                field,
                value: value.to_string(),
                limit: bound.map(|b| b.value.to_string()),
                set_by: bound.map(|b| b.source),
            }),
        }
    }
    within("cpu", request.cpu.as_ref(), ceiling.cpu.as_ref())?;
    within("memory", request.memory.as_ref(), ceiling.memory.as_ref())?;
    within(
        "storage",
        request.storage.as_ref(),
        ceiling.storage.as_ref(),
    )?;
    if request.docker_access == Some(true) && !ceiling.docker.as_ref().is_some_and(|d| d.value) {
        return Err(CeilingExceeded {
            field: "docker",
            value: "true".to_string(),
            limit: ceiling.docker.as_ref().map(|d| d.value.to_string()),
            set_by: ceiling.docker.as_ref().map(|d| d.source),
        });
    }
    Ok(())
}

/// The deployment's sandbox sizing, read once from [`SandboxConfig`].
#[derive(Debug, Clone, Default)]
pub struct SandboxSizing {
    ceiling: Option<ResourceCeiling>,
    cpu_request: Option<Cpu>,
    cpu_limit: Option<Cpu>,
    memory_request: Option<Memory>,
    memory_limit: Option<Memory>,
    storage: Option<Memory>,
    /// `K8S_SANDBOX_STORAGE_ENABLED`.
    storage_enabled: bool,
    /// `K8S_SANDBOX_DEFAULT_PVC`.
    default_pvc: bool,
}

/// A sandbox container's size after defaults, the ceiling and the override.
///
/// A `None` quantity is one the deployment default would set but that did not
/// parse; the runtime then applies the raw default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SandboxSize {
    pub cpu_request: Option<Cpu>,
    pub cpu_limit: Option<Cpu>,
    pub memory_request: Option<Memory>,
    pub memory_limit: Option<Memory>,
    /// The `workspace-data` size. With a PVC it is the claim's size, which a
    /// resize never changes.
    pub storage: Option<Memory>,
    pub docker_access: bool,
}

impl SandboxSize {
    /// Whether going from `self` to `next` changes only CPU and memory, and
    /// raises or keeps each of them: the one change a pod takes in place.
    pub fn grows_in_place_to(&self, next: &Self) -> bool {
        fn kept_or_raised<T: Ord>(from: Option<&T>, to: Option<&T>) -> bool {
            match (from, to) {
                (Some(from), Some(to)) => to >= from,
                (from, to) => from == to,
            }
        }
        self.storage == next.storage
            && self.docker_access == next.docker_access
            && kept_or_raised(self.cpu_request.as_ref(), next.cpu_request.as_ref())
            && kept_or_raised(self.cpu_limit.as_ref(), next.cpu_limit.as_ref())
            && kept_or_raised(self.memory_request.as_ref(), next.memory_request.as_ref())
            && kept_or_raised(self.memory_limit.as_ref(), next.memory_limit.as_ref())
    }
}

impl SandboxSizing {
    pub fn from_config(config: &SandboxConfig) -> Self {
        Self {
            ceiling: config.resource_ceiling.clone(),
            cpu_request: config.sandbox_resources_cpu_request.parse().ok(),
            cpu_limit: config.sandbox_resources_cpu_limit.parse().ok(),
            memory_request: config.sandbox_resources_memory_request.parse().ok(),
            memory_limit: config.sandbox_resources_memory_limit.parse().ok(),
            storage: config.storage_size.parse().ok(),
            storage_enabled: config.storage_enabled,
            default_pvc: config.default_pvc_enabled,
        }
    }

    /// The ceiling a sandbox of this Workspace is held to.
    pub fn ceiling_for(&self, resources: Option<&ResourceConfig>) -> EffectiveCeiling {
        self.ceiling
            .as_ref()
            .map_or_else(EffectiveCeiling::default, |cap| {
                cap.lower(resources.and_then(|r| r.ceiling.as_ref()))
            })
    }

    /// Whether a PVC backs `/opt/moatless`, so `storage` is a claim that a
    /// resize cannot grow.
    pub fn uses_pvc(&self, resources: Option<&ResourceConfig>) -> bool {
        self.storage_enabled
            && resources
                .and_then(|r| r.pvc_enabled)
                .unwrap_or(self.default_pvc)
    }

    /// The size `repo_config` resolves to, before [`Self::apply`].
    pub fn size_of(&self, repo_config: &RepoConfig) -> SandboxSize {
        let resources = repo_config.resources.as_ref();
        SandboxSize {
            cpu_request: resources
                .and_then(|r| r.requests.cpu.clone())
                .or_else(|| self.cpu_request.clone()),
            cpu_limit: resources
                .and_then(|r| r.limits.cpu.clone())
                .or_else(|| self.cpu_limit.clone()),
            memory_request: resources
                .and_then(|r| r.requests.memory.clone())
                .or_else(|| self.memory_request.clone()),
            memory_limit: resources
                .and_then(|r| r.limits.memory.clone())
                .or_else(|| self.memory_limit.clone()),
            storage: resources
                .and_then(|r| r.storage.clone())
                .or_else(|| self.storage.clone()),
            docker_access: repo_config.docker_access.unwrap_or(false),
        }
    }

    /// Size `repo_config` and return the size it resolves to: clamp to the
    /// deployment cap, set each limit `resource_override` names and scale its
    /// request (an in-place resize may not change the pod's `QoS` class), then
    /// clamp to the effective ceiling. Only changed values are written, and
    /// Docker access is never clamped: the ceiling bounds a resize only.
    pub fn apply(
        &self,
        repo_config: &mut RepoConfig,
        resource_override: Option<&ResourceOverride>,
    ) -> SandboxSize {
        let base = self.size_of(repo_config);
        let resources = repo_config.resources.as_ref();
        let pvc = self.uses_pvc(resources);
        let ceiling = self.ceiling_for(resources);
        let deployment = self
            .ceiling
            .as_ref()
            .map_or_else(EffectiveCeiling::default, |cap| cap.lower(None));
        let workspace_request_cpu = resources.is_some_and(|r| r.requests.cpu.is_some());
        let workspace_request_memory = resources.is_some_and(|r| r.requests.memory.is_some());

        let mut size = clamp(base.clone(), &deployment, pvc);
        if let Some(over) = resource_override {
            if let Some(limit) = &over.cpu {
                let scale = workspace_request_cpu || size.cpu_request == size.cpu_limit;
                size.cpu_request = scaled(
                    size.cpu_request.take(),
                    size.cpu_limit.as_ref(),
                    limit,
                    scale,
                    Cpu::millicores,
                    Cpu::from_millicores,
                );
                size.cpu_limit = Some(limit.clone());
            }
            if let Some(limit) = &over.memory {
                let scale = workspace_request_memory || size.memory_request == size.memory_limit;
                size.memory_request = scaled(
                    size.memory_request.take(),
                    size.memory_limit.as_ref(),
                    limit,
                    scale,
                    Memory::bytes,
                    mebibytes_floor,
                );
                size.memory_limit = Some(limit.clone());
            }
            if let Some(storage) = over.storage.as_ref().filter(|_| !pvc) {
                size.storage = Some(storage.clone());
            }
            if let Some(docker) = over.docker_access {
                let allowed = ceiling.docker.as_ref().is_some_and(|d| d.value);
                if !docker || allowed {
                    size.docker_access = docker;
                }
            }
        }
        let size = clamp(size, &ceiling, pvc);
        write_changes(repo_config, &base, &size);
        size
    }
}

/// What a resize compares, read once for one Sandbox.
#[derive(Debug, Clone)]
pub struct ResizeView {
    sizing: std::sync::Arc<SandboxSizing>,
    /// The Workspace's run config, before any sizing.
    base: RepoConfig,
    /// The override stored on the `sandboxes` row.
    pub stored: Option<ResourceOverride>,
    pub ceiling: EffectiveCeiling,
    pub uses_pvc: bool,
}

impl ResizeView {
    pub(crate) fn new(
        sizing: std::sync::Arc<SandboxSizing>,
        base: RepoConfig,
        stored: Option<ResourceOverride>,
    ) -> Self {
        let resources = base.resources.as_ref();
        Self {
            ceiling: sizing.ceiling_for(resources),
            uses_pvc: sizing.uses_pvc(resources),
            sizing,
            base,
            stored,
        }
    }

    /// The size the Sandbox gets under `resource_override`.
    pub fn size(&self, resource_override: Option<&ResourceOverride>) -> SandboxSize {
        self.sizing.apply(&mut self.base.clone(), resource_override)
    }

    /// The size the Sandbox has now.
    pub fn current(&self) -> SandboxSize {
        self.size(self.stored.as_ref())
    }
}

/// `request × new_limit / old_limit`, rounded down, when `scale` holds and both
/// old values are known; otherwise `request` unchanged.
fn scaled<T>(
    request: Option<T>,
    old_limit: Option<&T>,
    new_limit: &T,
    scale: bool,
    units: fn(&T) -> u64,
    build: fn(u64) -> T,
) -> Option<T> {
    match (request, old_limit) {
        (Some(request), Some(old)) if scale && units(old) > 0 => {
            let value =
                u128::from(units(&request)) * u128::from(units(new_limit)) / u128::from(units(old));
            Some(build(u64::try_from(value).unwrap_or(u64::MAX)))
        }
        (request, _) => request,
    }
}

/// Bytes rounded down to a whole MiB, so a scaled request reads `"3072Mi"`
/// and not a byte count.
fn mebibytes_floor(bytes: u64) -> Memory {
    const MIB: u64 = 1024 * 1024;
    Memory::from_bytes(if bytes >= MIB {
        bytes / MIB * MIB
    } else {
        bytes
    })
}

/// Lower each limit to its bound, and each request to its limit.
fn clamp(mut size: SandboxSize, ceiling: &EffectiveCeiling, pvc: bool) -> SandboxSize {
    fn lower<T: Ord + Clone>(value: Option<T>, bound: Option<&T>) -> Option<T> {
        match (value, bound) {
            (Some(value), Some(bound)) if value > *bound => Some(bound.clone()),
            (value, _) => value,
        }
    }
    size.cpu_limit = lower(size.cpu_limit, ceiling.cpu.as_ref().map(|b| &b.value));
    size.cpu_request = lower(size.cpu_request, size.cpu_limit.as_ref());
    size.memory_limit = lower(size.memory_limit, ceiling.memory.as_ref().map(|b| &b.value));
    size.memory_request = lower(size.memory_request, size.memory_limit.as_ref());
    if !pvc {
        size.storage = lower(size.storage, ceiling.storage.as_ref().map(|b| &b.value));
    }
    size
}

/// Write each field of `size` that differs from `base` into `repo_config`.
fn write_changes(repo_config: &mut RepoConfig, base: &SandboxSize, size: &SandboxSize) {
    if size.docker_access != base.docker_access {
        repo_config.docker_access = Some(size.docker_access);
    }
    let mut resources = repo_config.resources.clone().unwrap_or_default();
    let before = resources.clone();
    if size.cpu_request != base.cpu_request {
        resources.requests.cpu.clone_from(&size.cpu_request);
    }
    if size.cpu_limit != base.cpu_limit {
        resources.limits.cpu.clone_from(&size.cpu_limit);
    }
    if size.memory_request != base.memory_request {
        resources.requests.memory.clone_from(&size.memory_request);
    }
    if size.memory_limit != base.memory_limit {
        resources.limits.memory.clone_from(&size.memory_limit);
    }
    if size.storage != base.storage {
        resources.storage.clone_from(&size.storage);
    }
    if resources != before {
        repo_config.resources = Some(resources);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moatless_workspace_types::workspace::ResourceQuantities;

    fn q<T: std::str::FromStr>(value: &str) -> T
    where
        T::Err: std::fmt::Debug,
    {
        value.parse().unwrap()
    }

    fn sizing(ceiling: Option<ResourceCeiling>) -> SandboxSizing {
        SandboxSizing {
            ceiling,
            cpu_request: Some(q("1")),
            cpu_limit: Some(q("4")),
            memory_request: Some(q("2Gi")),
            memory_limit: Some(q("16Gi")),
            storage: Some(q("3Gi")),
            storage_enabled: true,
            default_pvc: false,
        }
    }

    fn cap() -> ResourceCeiling {
        ResourceCeiling {
            cpu: Some(q("8")),
            memory: Some(q("32Gi")),
            storage: Some(q("100Gi")),
            docker: Some(true),
        }
    }

    fn repo_config(resources: Option<ResourceConfig>) -> RepoConfig {
        RepoConfig {
            resources,
            ..crate::auto_provision::minimal_repo_config("ws")
        }
    }

    fn workspace(requests: (&str, &str), limits: (&str, &str)) -> ResourceConfig {
        ResourceConfig {
            requests: ResourceQuantities {
                cpu: Some(q(requests.0)),
                memory: Some(q(requests.1)),
            },
            limits: ResourceQuantities {
                cpu: Some(q(limits.0)),
                memory: Some(q(limits.1)),
            },
            ..Default::default()
        }
    }

    #[test]
    fn no_cap_and_no_override_leave_the_plan_as_it_was() {
        let mut config = repo_config(None);
        let size = sizing(None).apply(&mut config, None);
        assert_eq!(config.resources, None);
        assert_eq!(size.memory_limit, Some(q("16Gi")));
    }

    #[test]
    fn workspace_defaults_are_clamped_to_the_deployment_cap() {
        let mut config = repo_config(Some(workspace(("2", "8Gi"), ("16", "64Gi"))));
        let size = sizing(Some(cap())).apply(&mut config, None);
        assert_eq!(size.cpu_limit, Some(q("8")));
        assert_eq!(size.memory_limit, Some(q("32Gi")));
        let resources = config.resources.unwrap();
        assert_eq!(resources.limits.memory, Some(q("32Gi")));
        assert_eq!(resources.requests.memory, Some(q("8Gi")));
    }

    #[test]
    fn an_override_sets_the_limit_and_scales_a_workspace_request() {
        let mut config = repo_config(Some(workspace(("1", "4Gi"), ("4", "8Gi"))));
        let over = ResourceOverride {
            memory: Some(q("16Gi")),
            cpu: Some(q("6")),
            ..Default::default()
        };
        let size = sizing(Some(cap())).apply(&mut config, Some(&over));
        assert_eq!(size.memory_limit, Some(q("16Gi")));
        assert_eq!(size.memory_request, Some(q("8Gi")));
        assert_eq!(size.cpu_limit, Some(q("6")));
        assert_eq!(size.cpu_request, Some(q("1500m")));
        let resources = config.resources.unwrap();
        assert_eq!(resources.requests.memory, Some(q("8Gi")));
        assert_eq!(resources.limits.cpu, Some(q("6")));
    }

    #[test]
    fn a_request_the_workspace_leaves_unset_stays_unset() {
        let mut config = repo_config(None);
        let over = ResourceOverride {
            memory: Some(q("24Gi")),
            ..Default::default()
        };
        let size = sizing(Some(cap())).apply(&mut config, Some(&over));
        assert_eq!(size.memory_request, Some(q("2Gi")));
        let resources = config.resources.unwrap();
        assert_eq!(resources.limits.memory, Some(q("24Gi")));
        assert_eq!(resources.requests.memory, None);
    }

    #[test]
    fn a_guaranteed_pod_stays_guaranteed() {
        let mut config = repo_config(Some(workspace(("2", "8Gi"), ("2", "8Gi"))));
        let over = ResourceOverride {
            memory: Some(q("12Gi")),
            ..Default::default()
        };
        let size = sizing(Some(cap())).apply(&mut config, Some(&over));
        assert_eq!(size.memory_request, size.memory_limit);
    }

    #[test]
    fn an_override_above_a_lowered_ceiling_is_clamped_again() {
        let mut ws = workspace(("1", "4Gi"), ("4", "8Gi"));
        ws.ceiling = Some(ResourceCeiling {
            memory: Some(q("12Gi")),
            docker: Some(false),
            ..Default::default()
        });
        let mut config = repo_config(Some(ws));
        let over = ResourceOverride {
            memory: Some(q("32Gi")),
            storage: Some(q("200Gi")),
            docker_access: Some(true),
            ..Default::default()
        };
        let size = sizing(Some(cap())).apply(&mut config, Some(&over));
        assert_eq!(size.memory_limit, Some(q("12Gi")));
        assert_eq!(size.storage, Some(q("100Gi")));
        assert!(!size.docker_access);
        assert_ne!(config.docker_access, Some(true));
    }

    #[test]
    fn storage_applies_only_to_an_emptydir() {
        let pvc = ResourceConfig {
            pvc_enabled: Some(true),
            storage: Some(q("10Gi")),
            ..Default::default()
        };
        let over = ResourceOverride {
            storage: Some(q("50Gi")),
            ..Default::default()
        };
        let mut config = repo_config(Some(pvc));
        let size = sizing(Some(cap())).apply(&mut config, Some(&over));
        assert_eq!(size.storage, Some(q("10Gi")));

        let mut config = repo_config(None);
        let size = sizing(Some(cap())).apply(&mut config, Some(&over));
        assert_eq!(size.storage, Some(q("50Gi")));
        assert_eq!(config.resources.unwrap().storage, Some(q("50Gi")));
    }

    #[test]
    fn check_refuses_a_value_above_its_bound_with_the_source() {
        let effective = ResourceCeiling {
            cpu: Some(q("8")),
            memory: Some(q("32Gi")),
            storage: None,
            docker: Some(false),
        }
        .lower(Some(&ResourceCeiling {
            memory: Some(q("16Gi")),
            ..Default::default()
        }));
        let request = |memory: &str| ResourceOverride {
            memory: Some(q(memory)),
            ..Default::default()
        };
        assert!(check_ceiling(&effective, &request("16Gi")).is_ok());
        let refused = check_ceiling(&effective, &request("17Gi")).unwrap_err();
        assert_eq!(refused.field, "memory");
        assert_eq!(refused.limit.as_deref(), Some("16Gi"));
        assert_eq!(refused.set_by, Some(CeilingSource::Workspace));

        let storage = ResourceOverride {
            storage: Some(q("1Gi")),
            ..Default::default()
        };
        let refused = check_ceiling(&effective, &storage).unwrap_err();
        assert_eq!(
            (refused.field, refused.limit, refused.set_by),
            ("storage", None, None)
        );

        let docker = |on| ResourceOverride {
            docker_access: Some(on),
            ..Default::default()
        };
        assert_eq!(
            check_ceiling(&effective, &docker(true)).unwrap_err().field,
            "docker"
        );
        assert!(check_ceiling(&effective, &docker(false)).is_ok());
    }

    #[test]
    fn a_later_override_replaces_only_the_fields_it_sets() {
        let first = ResourceOverride {
            memory: Some(q("8Gi")),
            cpu: Some(q("4")),
            ..Default::default()
        };
        let next = ResourceOverride {
            memory: Some(q("16Gi")),
            ..Default::default()
        };
        let merged = first.merged(&next);
        assert_eq!(merged.memory, Some(q("16Gi")));
        assert_eq!(merged.cpu, Some(q("4")));
    }

    #[test]
    fn only_a_growth_of_cpu_or_memory_goes_in_place() {
        let base = sizing(None).size_of(&repo_config(None));
        let more_memory = SandboxSize {
            memory_limit: Some(q("32Gi")),
            ..base.clone()
        };
        assert!(base.grows_in_place_to(&more_memory));
        assert!(!more_memory.grows_in_place_to(&base));
        let more_storage = SandboxSize {
            storage: Some(q("20Gi")),
            ..base.clone()
        };
        assert!(!base.grows_in_place_to(&more_storage));
        let docker = SandboxSize {
            docker_access: true,
            ..base.clone()
        };
        assert!(!base.grows_in_place_to(&docker));
    }
}
