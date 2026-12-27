//! Sandbox pod configuration, read by [`crate::config::Config::from_env`].

use moatless_workspace_types::workspace::ResourceCeiling;

use std::collections::BTreeMap;

use crate::token_keys::TokenKeys;

/// One Kubernetes toleration, in the pod spec's own field names.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SandboxToleration {
    pub key: Option<String>,
    pub operator: Option<String>,
    pub value: Option<String>,
    pub effect: Option<String>,
    pub toleration_seconds: Option<i64>,
}

/// Kubernetes compute substrate used for dynamically created sandbox pods.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KubernetesComputeMode {
    /// Ordinary Kubernetes nodes with the full pod feature set.
    #[default]
    Standard,
    /// Amazon EKS Fargate: no privileged containers, hostPath, or EBS volumes.
    Fargate,
}

impl KubernetesComputeMode {
    #[must_use]
    pub fn is_fargate(self) -> bool {
        self == Self::Fargate
    }
}

/// Sandbox pod configuration (images, resources, storage, idle reaper).
#[derive(Debug, Clone)]
pub struct SandboxConfig {
    /// Kubernetes compute substrate. Env `K8S_COMPUTE_MODE` (`standard` or
    /// `fargate`).
    pub compute_mode: KubernetesComputeMode,
    /// Kubernetes namespace for sandbox pods
    pub namespace: String,
    /// Default sandbox container image
    pub image: String,
    /// Image pull policy for sandbox pod containers (default: "Always")
    pub image_pull_policy: String,
    /// gRPC port on sandbox pods (default: 50052)
    pub grpc_port: u16,
    /// CPU limit for server containers
    pub resources_cpu_limit: String,
    /// Memory limit for server containers
    pub resources_memory_limit: String,
    /// CPU request for server containers
    pub resources_cpu_request: String,
    /// Memory request for server containers
    pub resources_memory_request: String,
    /// CPU request for the sandbox (agent) container (env
    /// `K8S_RESOURCE_REQUEST_CPU`)
    pub sandbox_resources_cpu_request: String,
    /// CPU limit for the sandbox (agent) container (env
    /// `K8S_RESOURCE_LIMIT_CPU`)
    pub sandbox_resources_cpu_limit: String,
    /// Memory request for the sandbox (agent) container (env
    /// `K8S_RESOURCE_REQUEST_MEMORY`)
    pub sandbox_resources_memory_request: String,
    /// Memory limit for the sandbox (agent) container (env
    /// `K8S_RESOURCE_LIMIT_MEMORY`)
    pub sandbox_resources_memory_limit: String,
    /// Optional ephemeral-storage request for the sandbox container, which the
    /// scheduler counts against node disk. EKS Fargate uses it to provision
    /// pod-local disk. Env `K8S_SANDBOX_EPHEMERAL_STORAGE`.
    pub ephemeral_storage: Option<String>,
    /// Optional ephemeral-storage limit; the kubelet evicts a container that
    /// exceeds it. Unset means no ceiling. Ignored under Fargate, where the
    /// request doubles as the limit. Env `K8S_SANDBOX_EPHEMERAL_STORAGE_LIMIT`.
    pub ephemeral_storage_limit: Option<String>,
    /// The deployment cap on a sandbox resize; unset allows none. See [`ResourceCeiling::lower`].
    pub resource_ceiling: Option<ResourceCeiling>,
    /// Runs the sandbox and server containers as non-root via a pod
    /// securityContext (env `K8S_SANDBOX_RUN_AS_NON_ROOT`, default `false`).
    ///
    /// The `dind` sidecar still runs as root of its pod's user namespace.
    pub run_as_non_root: bool,
    /// Runs every sandbox pod in its own user namespace (`hostUsers: false`),
    /// so a UID in the pod maps to an unprivileged one on the node. A
    /// `dockerAccess` pod gets one whatever this says. Env
    /// `K8S_SANDBOX_USER_NAMESPACE`, default `false`.
    pub user_namespace: bool,
    /// Mounts the root filesystem of the sandbox and its init containers
    /// read-only, with the paths the sandbox writes on an emptyDir. Env
    /// `K8S_SANDBOX_READ_ONLY_ROOT`, default `false`.
    pub read_only_root: bool,
    /// Size cap for the `shared-data` emptyDir mounted at `/opt/moatless/data`;
    /// without it, growth is unbounded and can evict the node.
    ///
    /// Env `K8S_SANDBOX_SHARED_DATA_SIZE` (default `2Gi`).
    pub shared_data_size: String,
    /// Persists cargo's downloaded state and the Maven repo
    /// (`~/.m2`) across pod replacement via `workspace-data`
    /// subPaths. Env `K8S_SANDBOX_PERSIST_TOOLCHAIN` (default
    /// `false`).
    ///
    /// Costs PVC space — bump the repo's storage size when enabling.
    pub persist_toolchain: bool,
    /// Whether PVC storage is enabled for sandbox pods
    pub storage_enabled: bool,
    /// PVC storage size (e.g., "3Gi")
    pub storage_size: String,
    /// PVC storage class
    pub storage_class: Option<String>,
    /// Whether sandboxes get a per-task PVC when the repo doesn't set
    /// `resources.pvc_enabled` (env `K8S_SANDBOX_DEFAULT_PVC`, default `true`).
    /// A per-repo switch overrides this; [`Self::storage_enabled`] overrides
    /// both.
    pub default_pvc_enabled: bool,
    /// Whether sandboxes snapshot their workspace to S3 when the repo doesn't
    /// set `resources.s3_enabled` (env `K8S_SANDBOX_DEFAULT_S3`, default
    /// `true`).
    ///
    /// Requires the S3 uploads bucket configured; without it the sandbox's sync
    /// calls no-op.
    pub default_s3_enabled: bool,
    /// Master secret every task's workspace-repository password is derived
    /// from.
    ///
    /// Without it no restic repository can be opened or written: the sandbox
    /// falls back to the tar, and a stopped task's files are unreadable. Env
    /// `SANDBOX_WORKSPACE_REPOSITORY_SECRET`.
    pub workspace_repository_secret: Option<String>,
    /// IAM role the backend assumes to hand a sandbox direct S3 access to its
    /// own workspace repository.
    ///
    /// Each session is narrowed to that task's prefix, so the role itself stays
    /// bucket-wide; without it the sandbox cannot write. Env
    /// `SANDBOX_WORKSPACE_REPOSITORY_ROLE_ARN`.
    pub workspace_repository_role_arn: Option<String>,
    /// Whether Kubernetes node-local workspace/Docker archives are tracked and
    /// managed across pod lifecycles.
    ///
    /// When disabled, `node` storage still uses hostPath, but the backend skips
    /// archive `ConfigMap`s, node pinning, and cleanup. Env
    /// `K8S_SANDBOX_NODE_ARCHIVE_ENABLED` (default `false`).
    pub node_archive_enabled: bool,
    /// When `true`, closing a task preserves its managed archives (S3, Docker,
    /// node-local disk) instead of deleting them, so it can reopen.
    ///
    /// K8s runtime resources still tear down on close; permanent deletion
    /// always removes storage regardless. Env
    /// `SANDBOX_RETAIN_STORAGE_ON_CLOSE` (default `true`).
    pub retain_storage_on_close: bool,
    /// Pod startup timeout in seconds
    pub pod_startup_timeout_secs: u64,
    /// How long a sandbox's init clone may receive nothing before git abandons
    /// it, forwarded as `GIT_CLONE_STALL_TIMEOUT_SECS`. `None` leaves the
    /// sandbox's own default. Env `K8S_SANDBOX_GIT_CLONE_STALL_TIMEOUT_SECS`.
    pub git_clone_stall_timeout_secs: Option<u64>,
    /// Signs and verifies the backend↔sandbox tokens, gRPC keys and network
    /// secret placeholders. Env `TASK_TOKEN_SECRET` signs; the comma-separated
    /// `TASK_TOKEN_PREVIOUS_SECRETS` only verify.
    pub task_token_keys: Option<TokenKeys>,
    /// TTL (seconds) for the long-lived user auth token delivered over
    /// `GetCredentials`.
    ///
    /// Re-minted every fetch, so it must outlive the 15-min refresher gap and
    /// any backend outage: an expired one locks the sandbox out. Env
    /// `SANDBOX_USER_TOKEN_TTL_SECS` (default 7200 = 2 hours).
    pub user_token_ttl_secs: u64,
    /// TTL (seconds) for the short-lived bootstrap token placed on the pod
    /// spec.
    ///
    /// Only authenticates the initial `GetCredentials` call, so a minutes-scale
    /// value bounds the blast radius of the one token left in etcd. Env
    /// `SANDBOX_BOOTSTRAP_TOKEN_TTL_SECS` (default 1800 = 30 min).
    pub bootstrap_token_ttl_secs: u64,
    /// Directory inside sandbox pods that attached uploads are written to (env
    /// `SANDBOX_FILE_MOUNT_PATH`, default `/opt/moatless/workspace/uploads`).
    ///
    /// The single source of truth for the path: the agent prompt's "Saved to:"
    /// line and the pod's `UPLOAD_DIR` env both derive from it.
    pub file_mount_path: String,
    /// Whether the idle sandbox reaper is enabled (default: true)
    pub idle_reaper_enabled: bool,
    /// Whether the cron scheduler is enabled. A shadow backend shares the real
    /// deployment's database and Leases, so it must not fire scheduled jobs.
    /// Env `CRON_SCHEDULER_ENABLED` (default: true).
    pub cron_scheduler_enabled: bool,
    /// Whether to attach a liveness probe restarting a hung-but-alive sandbox
    /// pod (agent actor wedged while `/health` still reports Ready).
    ///
    /// Default off: a false-positive restart kills an in-flight agent turn,
    /// worse than a rare hang. Env `K8S_SANDBOX_LIVENESS_ENABLED`.
    pub liveness_enabled: bool,
    /// Seconds between liveness probes. Env `K8S_SANDBOX_LIVENESS_PERIOD_SECS`
    /// (default 15).
    pub liveness_period_secs: i32,
    /// Seconds a liveness probe waits for `/livez`. Env
    /// `K8S_SANDBOX_LIVENESS_TIMEOUT_SECS` (default 10).
    pub liveness_timeout_secs: i32,
    /// Consecutive failed liveness probes before a restart. Env
    /// `K8S_SANDBOX_LIVENESS_FAILURE_THRESHOLD` (default 20).
    pub liveness_failure_threshold: i32,
    /// Stop sandboxes idle longer than this (minutes, default: 15)
    pub idle_timeout_minutes: u64,
    /// How often to check for idle sandboxes (seconds, default: 300 = 5 min)
    pub idle_check_interval_secs: u64,
    /// Auto-close an Open task this many days after it was settled. `0`
    /// disables auto-close. Env: `TASK_CLOSE_AFTER_SETTLED_DAYS` (default: 7).
    pub close_after_settled_days: u64,
    /// Delete a Closed task, with its side chats and transcript, this many
    /// days after it closed. `0` keeps every task. Env: `TASK_RETENTION_DAYS`
    /// (default: 365).
    pub task_retention_days: u64,
    /// Settle a task idle this many hours, for a task that names no
    /// `settle_after_hours` of its own. `0` never settles. Env:
    /// `TASK_SETTLE_AFTER_HOURS` (default: 0).
    pub settle_after_hours: u64,
    /// Reclaim a Stopped sandbox's Deployment and PVC after this many hours,
    /// leaving the S3 snapshot as the only copy; a later start restores it.
    ///
    /// Only pvc+s3-tier tasks are eligible. `0` disables. Env
    /// `SANDBOX_COLD_AFTER_HOURS` (default 24); `tasks.cold_after_hours` overrides.
    pub cold_after_hours: u64,
    /// Whether the reaper's orphan-GC pass is enabled (default: true). When on,
    /// the reaper deletes labeled sandbox K8s resources whose Sandbox row
    /// no longer exists. Env: `SANDBOX_ORPHAN_GC_ENABLED`.
    pub orphan_gc_enabled: bool,
    /// How often the background Codex refresher sweeps `provider_tokens`.
    ///
    /// `0` disables the sweep entirely (env-var fallback still works). Env
    /// `CODEX_REFRESHER_INTERVAL_SECS` (default 3600 = 1h).
    pub codex_refresher_interval_secs: u64,
    /// Maximum container restart count before auto-stopping a crash-looping
    /// sandbox (default: 5). Set to 0 to disable crash-loop auto-stop.
    pub max_crash_restart_count: i32,
    /// How long one turn may run before the sandbox stops it, env
    /// `SANDBOX_TURN_TIME_LIMIT_MINUTES`; `0` sets no limit.
    pub turn_time_limit_minutes: u64,
    /// How much of one repo instruction file a sandbox inlines, env
    /// `SANDBOX_REPO_INSTRUCTIONS_MAX_BYTES`; passed on to every sandbox pod.
    pub repo_instructions_max_bytes: usize,
    /// What one Task may spend over all its turns, in USD, env
    /// `TASK_SPEND_LIMIT_USD`; `None` when unset or `0`.
    pub task_spend_limit_usd: Option<f64>,
    /// Sandbox pods' tolerations, env `K8S_SANDBOX_TOLERATIONS` (JSON array).
    pub tolerations: Vec<SandboxToleration>,
    /// The `RuntimeClass` sandbox pods run under, such as gVisor's `runsc`,
    /// env `K8S_SANDBOX_RUNTIME_CLASS`. `None` takes the node's default.
    pub runtime_class_name: Option<String>,
    /// Sandbox pods' node selector, env `K8S_SANDBOX_NODE_SELECTOR` (JSON object).
    pub node_selector: BTreeMap<String, String>,
    /// Extra sandbox pod annotations, env `K8S_SANDBOX_POD_ANNOTATIONS` (JSON object).
    pub pod_annotations: BTreeMap<String, String>,
    /// Sandbox pods' `ServiceAccount`, env `K8S_SANDBOX_SERVICE_ACCOUNT`.
    pub service_account_name: Option<String>,
    /// Default Claude model, forwarded to sandboxes as `DEFAULT_CLAUDE_CODE_MODEL`.
    pub default_model: Option<String>,
    /// Delivered with every Codex turn naming no model: the sandbox has none.
    pub default_codex_model: String,
    /// Extra env vars injected into every sandbox pod (parsed from
    /// `K8S_SANDBOX_EXTRA_ENV` JSON)
    pub extra_env: Vec<(String, String)>,
    /// Comma-separated Claude tools every sandbox run removes, forwarded as
    /// `SANDBOX_CLAUDE_DISALLOWED_TOOLS`. `None` keeps the sandbox's own
    /// default; an empty string removes none. Env
    /// `K8S_SANDBOX_CLAUDE_DISALLOWED_TOOLS`.
    pub claude_disallowed_tools: Option<String>,
    /// Host directory node-local sandbox storage is rooted at, holding
    /// `workspaces/<task-id>` and `docker/<task-id>`.
    ///
    /// The node archive manager and the node-storage janitor both prune under
    /// it. Env `K8S_SANDBOX_CACHE_HOST_ROOT` (default `/mnt/cache`).
    pub cache_host_root: String,
    /// Backend Service host for sandboxes. Env `K8S_BACKEND_SERVICE_HOST`.
    pub backend_service_host: String,
    /// Image for the `dind` sidecar of a `dockerAccess` repo. Env
    /// `K8S_SANDBOX_DOCKER_DIND_IMAGE`. Needs Docker 25 or newer (an older
    /// `dockerd` rejects `--feature=`), the `docker` CLI for the readiness
    /// probe, and a `runc` on `PATH` for `DIND_START` to replace. Allowlist it
    /// in any registry-restricting admission policy.
    pub docker_dind_image: String,
    /// Size cap for the `dind` sidecar's `/var/lib/docker` emptyDir when
    /// `resources.dockerStorageMode` is `emptyDir`.
    ///
    /// The default `node` mode uses hostPath instead, bounded by node disk
    /// capacity. Env `K8S_SANDBOX_DOCKER_DIND_STORAGE_SIZE` (default `10Gi`).
    pub docker_dind_storage_size: String,
    /// CPU request for the `dind` sidecar. Env
    /// `K8S_SANDBOX_DOCKER_DIND_CPU_REQUEST`.
    pub docker_dind_cpu_request: String,
    /// CPU limit for the `dind` sidecar. Env
    /// `K8S_SANDBOX_DOCKER_DIND_CPU_LIMIT`.
    pub docker_dind_cpu_limit: String,
    /// Memory request for the `dind` sidecar. Env
    /// `K8S_SANDBOX_DOCKER_DIND_MEMORY_REQUEST`.
    pub docker_dind_memory_request: String,
    /// Memory limit for the `dind` sidecar. Containers started by
    /// Testcontainers run as children of dockerd inside this container, so
    /// their memory charges against this limit. Env
    /// `K8S_SANDBOX_DOCKER_DIND_MEMORY_LIMIT`.
    pub docker_dind_memory_limit: String,
    /// See [`crate::sandbox_profiles::SandboxProfiles::from_env`].
    pub profiles: crate::sandbox_profiles::SandboxProfiles,
    /// The backend's own values for [`LOCAL_PASSTHROUGH_ENV`], which a local
    /// sandbox process (`SANDBOX_PROVIDER=local`) inherits.
    pub local_passthrough_env: Vec<(String, String)>,
}
