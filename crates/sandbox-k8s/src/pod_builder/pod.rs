//! The Pod object: what a plan builds, the fingerprint that decides whether a
//! rebuild is needed, and the generation stamped on it.

use super::containers::{
    WRITABLE_ROOT_VOLUME, build_dind_container, build_dind_runtime_init_container,
    build_sandbox_container, build_seed_writable_init_container, build_tmp_init_container,
    docker_access_enabled, validate_compute_mode,
};
use super::env::{chrono_now_iso, redact_url_userinfo};
use super::placement::{
    node_docker_host_path, resolve_dind_storage_backend, resolve_dind_storage_size,
    resolve_sandbox_size,
};
use super::security::{pod_security_context, validate_service_account};
use super::zone::{
    EGRESS_ZONE_LABEL, validate_zone, zone_dns, zone_for, zone_host_aliases, zone_trust,
};
use super::*;

/// Build a complete Pod spec from config + plan (no template).
///
/// Generates the sandbox container, volumes, probes,
/// and security contexts entirely in code.
pub fn build_pod(
    config: &Config,
    task_id: &str,
    plan: &ProvisionPlan,
    pvc_name: Option<&str>,
    tokens: Option<SandboxAuthTokens<'_>>,
) -> Result<Pod, String> {
    // The id names a node `hostPath`, labels and resource names below.
    if !moatless_types::task::is_valid_task_id(task_id) {
        return Err(format!("{task_id:?} is not a task id"));
    }
    validate_compute_mode(config, plan, pvc_name)?;
    validate_service_account(config, plan)?;
    validate_zone(config, plan)?;
    let pod_name = generate_pod_name(&plan.repo_config.name, task_id);
    let namespace = config.sandbox.namespace.clone();

    let mut labels = BTreeMap::new();
    labels.insert("moatless.io/task-id".to_string(), task_id.to_string());
    labels.insert("moatless.io/sandbox-id".to_string(), task_id.to_string());
    labels.insert(
        "app.kubernetes.io/name".to_string(),
        "moatless-sandbox".to_string(),
    );
    labels.insert(
        "app.kubernetes.io/component".to_string(),
        "sandbox".to_string(),
    );
    labels.insert(
        "app.kubernetes.io/managed-by".to_string(),
        "moatless".to_string(),
    );
    // Per-repo network profile (opt-in): tag the pod so a static, GitOps-owned
    // NetworkPolicy with a matching podSelector governs its egress/ingress. The
    // label only selects a policy — the policy itself lives outside moatless.
    if let Some(profile) = plan
        .repo_config
        .network_profile
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        labels.insert(
            "moatless.io/network-profile".to_string(),
            profile.to_string(),
        );
        // Lets a NetworkPolicy leave zone pods out by one key, whichever zone.
        if config.sandbox.profiles.zone(profile).is_some() {
            labels.insert(EGRESS_ZONE_LABEL.to_string(), profile.to_string());
        }
    }

    // The `moatless.io/*` keys inserted below win over a configured one.
    let mut annotations = config
        .sandbox
        .pod_annotations_json
        .as_deref()
        .and_then(|json| {
            serde_json::from_str::<BTreeMap<String, String>>(json)
                .inspect_err(|e| {
                    tracing::warn!(error = %e, "Ignoring malformed K8S_SANDBOX_POD_ANNOTATIONS");
                })
                .ok()
        })
        .unwrap_or_default();
    // Redact any embedded credentials (userinfo) so a PAT/password in the clone
    // URL never lands in the pod spec / etcd. Authentication happens at runtime
    // via the credential channel + git credential helper, not the URL.
    annotations.insert(
        "moatless.io/repository-url".to_string(),
        redact_url_userinfo(&plan.git_clone_url),
    );
    annotations.insert("moatless.io/created-at".to_string(), chrono_now_iso());

    // ── Volumes ─────────────────────────────────────────────────────
    //
    // `/opt/moatless` is backed by `workspace-data`: a per-task PVC when the
    // `pvc` switch is on, a node-local emptyDir when off. `/tmp` is its `tmp`
    // subPath — same volume, so `/tmp` never charges the pod's memory budget.
    let mut volumes = vec![
        Volume {
            name: "shared-data".to_string(),
            empty_dir: Some(EmptyDirVolumeSource {
                // Bound the shared `/opt/moatless/data` emptyDir so
                // artifacts/logs can't grow unbounded and evict the node.
                size_limit: Some(Quantity(config.sandbox.shared_data_size.clone())),
                ..Default::default()
            }),
            ..Default::default()
        },
        Volume {
            name: "run-moatless".to_string(),
            empty_dir: Some(EmptyDirVolumeSource {
                // Memory-backed home for the credential-broker and GitHub proxy
                // Unix sockets at `/run/moatless`. `/run` itself is root-owned
                // tmpfs, so under `run_as_non_root` the sandbox (uid 1000) could
                // not mkdir there, leaving git and `gh` without credentials.
                medium: Some("Memory".to_string()),
                size_limit: Some(Quantity("1Mi".to_string())),
            }),
            ..Default::default()
        },
    ];

    if let Some(pvc) = pvc_name {
        volumes.push(Volume {
            name: "workspace-data".to_string(),
            persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
                claim_name: pvc.to_string(),
                read_only: Some(false),
            }),
            ..Default::default()
        });
    } else {
        // No PVC — either the repo turned the switch off, or the caller is
        // rebuilding around a volume that would not attach. A node-local
        // emptyDir capped at the repo's workspace size (`resources.storage`,
        // default `K8S_SANDBOX_STORAGE_SIZE`). No `medium: Memory`, so it lives
        // on node disk, not the pod memory budget.
        volumes.push(Volume {
            name: "workspace-data".to_string(),
            empty_dir: Some(EmptyDirVolumeSource {
                size_limit: Some(Quantity(resolve_sandbox_size(config, plan))),
                ..Default::default()
            }),
            ..Default::default()
        });
    }

    let mut sandbox_container = build_sandbox_container(config, task_id, plan, tokens, pvc_name)?;
    let mut init_containers: Vec<Container> = build_seed_writable_init_container(config, plan)
        .into_iter()
        .chain(build_tmp_init_container(config, plan))
        .collect();
    if config.sandbox.read_only_root {
        // Deliberately unbounded, as the container layer it stands in for is:
        // the pod's ephemeral-storage limit still caps it.
        volumes.push(Volume {
            name: WRITABLE_ROOT_VOLUME.to_string(),
            empty_dir: Some(EmptyDirVolumeSource::default()),
            ..Default::default()
        });
    }
    let zone = zone_for(config, plan);
    if let Some(trust) = zone.and_then(|zone| zone_trust(config, plan, zone)) {
        volumes.extend(trust.volumes);
        sandbox_container
            .volume_mounts
            .get_or_insert_with(Vec::new)
            .extend(trust.mounts);
        init_containers.push(trust.init);
    }

    // ── Docker-in-Docker sidecar (opt-in via `dockerAccess`) ───────────
    //
    // Shares the pod network namespace: the sandbox reaches dockerd at
    // `tcp://localhost:2375`, letting Testcontainers run real containers.
    // Storage is a node-local hostPath by default, or a capped emptyDir
    // when requested. The pod gets `hostUsers: false` below.
    let docker_access = docker_access_enabled(plan);
    if docker_access {
        let mut volume = Volume {
            name: "docker-storage".to_string(),
            ..Default::default()
        };
        match resolve_dind_storage_backend(plan) {
            StorageMedium::Node => {
                volume.host_path = Some(HostPathVolumeSource {
                    path: node_docker_host_path(config, task_id),
                    type_: Some("DirectoryOrCreate".to_string()),
                });
            }
            StorageMedium::EmptyDir => {
                volume.empty_dir = Some(EmptyDirVolumeSource {
                    size_limit: Some(Quantity(resolve_dind_storage_size(config, plan))),
                    ..Default::default()
                });
            }
        }
        volumes.push(volume);
        volumes.push(Volume {
            name: "dind-runtime".to_string(),
            empty_dir: Some(EmptyDirVolumeSource {
                size_limit: Some(Quantity("64Mi".to_string())),
                ..Default::default()
            }),
            ..Default::default()
        });
        init_containers.push(build_dind_runtime_init_container(config));
    }

    let mut all_containers = vec![sandbox_container];
    if docker_access {
        all_containers.push(build_dind_container(config, zone));
    }

    let mut pod = Pod {
        metadata: k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta {
            name: Some(pod_name.clone()),
            namespace: Some(namespace.clone()),
            labels: Some(labels),
            annotations: Some(annotations),
            ..Default::default()
        },
        spec: Some({
            let tolerations = config
                .sandbox
                .tolerations_json
                .as_deref()
                .and_then(|json| serde_json::from_str::<Vec<Toleration>>(json).ok());
            // Key by key, not wholesale: a global key the row does not name
            // survives, and one it does name is replaced. Replacing `workload`
            // is what reserves a dedicated pool, since a sandbox that keeps the
            // global value still matches its nodes and tolerates its taint.
            let mut node_selector = config
                .sandbox
                .node_selector_json
                .as_deref()
                .and_then(|json| serde_json::from_str::<BTreeMap<String, String>>(json).ok());
            if let Some(extra) = plan
                .repo_config
                .node_selector
                .as_ref()
                .filter(|s| !s.is_empty())
            {
                node_selector
                    .get_or_insert_with(BTreeMap::new)
                    .extend(extra.iter().map(|(k, v)| (k.clone(), v.clone())));
            }
            let dns_config = zone.and_then(|zone| zone_dns(config, zone));
            PodSpec {
                hostname: Some(moatless_types::sandbox::SANDBOX_HOSTNAME.to_string()),
                init_containers: (!init_containers.is_empty()).then_some(init_containers),
                host_aliases: zone.map(|zone| zone_host_aliases(config, zone)),
                dns_policy: dns_config.as_ref().map(|_| "None".to_string()),
                dns_config,
                containers: all_containers,
                volumes: Some(volumes),
                restart_policy: Some("Always".to_string()),
                termination_grace_period_seconds: Some(i64::from(
                    moatless_types::sandbox::SANDBOX_TERMINATION_GRACE_SECS,
                )),
                tolerations,
                node_selector,
                // Per-repo override (opt-in) wins over the global default SA.
                // Enables shadow dev sandboxes to run under an SA bound to the
                // backend's RBAC without elevating every other repo.
                service_account_name: plan
                    .repo_config
                    .sandbox_service_account
                    .clone()
                    .or_else(|| config.sandbox.service_account_name.clone()),
                // Only an account with Kubernetes access may mount its token: a
                // mounted token is RBAC every process in the pod can use. Unset
                // rather than `true`, so its ServiceAccount can still refuse it.
                automount_service_account_token: plan
                    .repo_config
                    .sandbox_service_account
                    .as_deref()
                    .is_none_or(|account| !config.sandbox.profiles.kubernetes_access(account))
                    .then_some(false),
                // Service links put every Service in the namespace, ~170 other
                // sandboxes included, into the env. `KUBERNETES_SERVICE_HOST`
                // is set regardless.
                enable_service_links: Some(false),
                security_context: pod_security_context(config),
                // `dind_security_context` is root with capabilities; a user
                // namespace keeps both off the node.
                host_users: (docker_access || config.sandbox.user_namespace).then_some(false),
                runtime_class_name: config.sandbox.runtime_class_name.clone(),
                ..Default::default()
            }
        }),
        ..Default::default()
    };

    let fingerprint = pod_spec_fingerprint(&pod);
    pod.metadata
        .annotations
        .get_or_insert_with(BTreeMap::new)
        .insert(POD_SPEC_HASH_ANNOTATION.to_string(), fingerprint);

    info!(
        task_id,
        pod_name = %pod_name,
        namespace = %namespace,
        "Pod spec built (code-generated)"
    );
    debug!(
        task_id,
        "Pod spec: {:?}",
        pod.spec
            .as_ref()
            .map(|s| s.containers.iter().map(|c| &c.name).collect::<Vec<_>>())
    );

    Ok(pod)
}

/// Annotation carrying the [`pod_spec_fingerprint`] of the spec a pod template
/// was built from.
pub const POD_SPEC_HASH_ANNOTATION: &str = "moatless.io/pod-spec-hash";

/// Env vars minted per build, which say nothing about the config a pod runs.
const PER_BUILD_ENV: [&str; 1] = ["SANDBOX_BOOTSTRAP_TOKEN"];

/// Hash the part of a pod spec that comes from the config and the plan.
///
/// [`build_pod`] stamps this under [`POD_SPEC_HASH_ANNOTATION`]; the start
/// path compares it against a stopped Deployment's value. Excludes the minted
/// bootstrap token, `HashMap`-ordered env, and annotations (incl. build time).
pub fn pod_spec_fingerprint(pod: &Pod) -> String {
    let mut spec = pod.spec.clone().unwrap_or_default();
    for container in &mut spec.containers {
        canonicalize_env(container);
    }
    for container in spec.init_containers.iter_mut().flatten() {
        canonicalize_env(container);
    }

    // `serde_json::Map` is a `BTreeMap` here, so every object key is ordered.
    let canonical = serde_json::json!({
        "labels": pod.metadata.labels,
        "spec": spec,
    });
    hex::encode(Sha256::digest(canonical.to_string().as_bytes()))
}

pub(super) fn canonicalize_env(container: &mut Container) {
    let Some(env) = container.env.as_mut() else {
        return;
    };
    env.retain(|var| !PER_BUILD_ENV.contains(&var.name.as_str()));
    env.sort_by(|left, right| left.name.cmp(&right.name));
}

/// Stamp lifecycle's operation identity onto a pod before it becomes a
/// Deployment template. Kubernetes copies this label to every replacement pod.
pub fn stamp_operation_generation(pod: &mut Pod, ctx: RuntimeOperationContext) {
    pod.metadata
        .labels
        .get_or_insert_with(BTreeMap::new)
        .insert(
            OPERATION_GENERATION_LABEL.to_string(),
            ctx.generation_label(),
        );
}
