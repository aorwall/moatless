//! The security contexts the pod and its containers run under.

use super::*;

/// Container-level security context for the agent + server containers.
///
/// Both modes drop ALL capabilities and refuse privilege escalation. Root mode
/// adds back `DAC_OVERRIDE` to write the UID-1000 `/home/moatless` during init.
/// Fargate accepts drops but not additions, so its preset adds none.
/// `K8S_SANDBOX_READ_ONLY_ROOT` makes the root filesystem read-only.
pub(super) fn app_security_context(config: &Config) -> SecurityContext {
    let read_only_root_filesystem = config.sandbox.read_only_root.then_some(true);
    if config.sandbox.compute_mode.is_fargate() {
        return SecurityContext {
            allow_privilege_escalation: Some(false),
            read_only_root_filesystem,
            capabilities: Some(Capabilities {
                drop: Some(vec!["ALL".to_string()]),
                add: None,
            }),
            ..Default::default()
        };
    }
    let mut add = vec!["NET_BIND_SERVICE".to_string()];
    if !config.sandbox.run_as_non_root {
        add.push("DAC_OVERRIDE".to_string());
    }
    SecurityContext {
        allow_privilege_escalation: Some(false),
        capabilities: Some(Capabilities {
            drop: Some(vec!["ALL".to_string()]),
            add: Some(add),
        }),
        read_only_root_filesystem,
        ..Default::default()
    }
}

/// Refuses a plan whose `sandbox_service_account` is no sandbox profile's
/// (see [`moatless_core::sandbox_profiles::SandboxProfiles::service_accounts`]).
///
/// Every path that starts a pod calls this, including the scale-up of a stopped
/// Deployment whose frozen template never passes through [`super::build_pod`].
pub(crate) fn validate_service_account(
    config: &Config,
    plan: &ProvisionPlan,
) -> Result<(), String> {
    match plan.repo_config.sandbox_service_account.as_deref() {
        Some(account)
            if config
                .sandbox
                .profiles
                .service_accounts()
                .any(|a| a == account) =>
        {
            Ok(())
        }
        Some(account) => Err(format!(
            "sandboxServiceAccount '{account}' is no sandbox profile's ServiceAccount"
        )),
        None => Ok(()),
    }
}

/// Pod-level securityContext, populated only when `K8S_SANDBOX_RUN_AS_NON_ROOT`
/// is enabled; `None` leaves containers running as root.
///
/// Runs containers as non-root `moatless` (UID/GID 1000) with `RuntimeDefault`
/// seccomp and `fsGroup: 1000`; the `dind` sidecar overrides back to root at
/// the container level (see [`dind_security_context`]).
pub(super) fn pod_security_context(config: &Config) -> Option<PodSecurityContext> {
    config.sandbox.run_as_non_root.then(|| PodSecurityContext {
        run_as_user: Some(1000),
        run_as_group: Some(1000),
        run_as_non_root: Some(true),
        fs_group: Some(1000),
        // Chown only when root ownership mismatches: otherwise the kubelet
        // walks the entire workspace PVC on every mount, adding large
        // pod-start latency. After the first mount ownership already
        // matches, so later mounts skip the walk.
        fs_group_change_policy: Some("OnRootMismatch".to_string()),
        seccomp_profile: Some(SeccompProfile {
            type_: "RuntimeDefault".to_string(),
            ..Default::default()
        }),
        ..Default::default()
    })
}

/// The `dind` sidecar's context, safe only with `hostUsers: false`, which maps
/// its root and capabilities to an unprivileged range on the node. `dockerd`
/// needs `SYS_ADMIN` to mount, `NET_ADMIN` for its bridge, `SYS_PTRACE` to open
/// a non-root container's namespaces, and an unmasked `/proc` for network
/// sysctls. Explicit root survives a pod-level `runAsNonRoot`.
pub(super) fn dind_security_context() -> SecurityContext {
    SecurityContext {
        privileged: Some(false),
        run_as_user: Some(0),
        run_as_non_root: Some(false),
        capabilities: Some(Capabilities {
            add: Some(
                ["SYS_ADMIN", "NET_ADMIN", "SYS_PTRACE"]
                    .map(str::to_string)
                    .to_vec(),
            ),
            drop: None,
        }),
        proc_mount: Some("Unmasked".to_string()),
        seccomp_profile: Some(SeccompProfile {
            type_: "RuntimeDefault".to_string(),
            ..Default::default()
        }),
        ..Default::default()
    }
}
