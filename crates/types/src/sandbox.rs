//! Sandbox vocabulary: which provider runs a Sandbox, what survives its
//! removal, and the live status of a Sandbox.
//!
//! `AgentStatus` lives here, not in `agent`, because it belongs to the
//! live-status cluster: [`LiveStatus`] names it alongside [`SandboxStatus`],
//! and its consumers are the sandbox band and the HTTP schema chain — disjoint
//! from those of `agent::AgentSubType`.

#![cfg_attr(test, expect(clippy::unwrap_used, reason = "tests fail by panicking"))]

use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// The most `TASK_TOKEN_SECRET` keys, signing and previous together. A pod
/// checks this many `x-sandbox-auth` values, so the backend never signs with
/// more.
pub const MAX_TOKEN_KEYS: usize = 4;

/// The timestamp for a Sandbox that has never received durable lifecycle
/// intent. Every real Message timestamp sorts after this sentinel.
pub fn sandbox_intent_epoch() -> DateTime<Utc> {
    DateTime::<Utc>::from(std::time::UNIX_EPOCH)
}

/// Seconds a sandbox gets between SIGTERM and SIGKILL: the pod's
/// `terminationGracePeriodSeconds` and the Docker stop timeout.
///
/// The sandbox's shutdown steps are budgeted to fit inside it, which a test in
/// `moatless_sandbox::shutdown` checks; raise them together.
pub const SANDBOX_TERMINATION_GRACE_SECS: u16 = 75;

/// Seconds a stopped Sandbox's task token still verifies after the stop
/// commits.
///
/// A Kubernetes stop returns before the pod exits, and the pod
/// uploads its last events, workspace and transcripts with that token.
pub const STOPPED_TOKEN_DRAIN_SECS: u16 = SANDBOX_TERMINATION_GRACE_SECS + 15;

/// The hostname every Kubernetes and Docker sandbox runs under, so a
/// `file://sandbox/…` link a shell prints resolves against one name the T3
/// client is told rather than a per-Task pod name it cannot know.
pub const SANDBOX_HOSTNAME: &str = "sandbox";

/// Which sandbox provider implementation to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxProviderType {
    Kubernetes,
    Docker,
    /// Each sandbox is a child process of the backend, for isolated E2E runs.
    Local,
}

impl fmt::Display for SandboxProviderType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Kubernetes => write!(f, "kubernetes"),
            Self::Docker => write!(f, "docker"),
            Self::Local => write!(f, "local"),
        }
    }
}

impl FromStr for SandboxProviderType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "kubernetes" | "k8s" => Ok(Self::Kubernetes),
            "docker" => Ok(Self::Docker),
            "local" => Ok(Self::Local),
            _ => Err(format!("unknown sandbox provider: {s}")),
        }
    }
}

/// Typed policy for task archive retention.
///
/// Runtime resources (Deployment, Service, `IngressRoutes`, **and the PVC**)
/// are always removed regardless; this governs only S3 archives and
/// provider-local disk archives, and is persisted alongside `Removed` intent
/// atomically so a crashed remove retries with the original policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveRetention {
    /// Soft removal: keep archives so the task can be revived (reopen).
    RetainArchives,
    /// Permanent deletion: remove all archives too. Never superseded by a later
    /// message-wake — deletion wins.
    DeleteArchives,
}

impl ArchiveRetention {
    pub fn retains(self) -> bool {
        matches!(self, Self::RetainArchives)
    }

    /// The close-time policy from the `SANDBOX_RETAIN_STORAGE_ON_CLOSE` flag:
    /// retain archives (revivable) when set, delete them otherwise. One helper
    /// so the close/auto-close/adapter-close sites can't drift.
    pub fn on_close(retain_archives: bool) -> Self {
        if retain_archives {
            Self::RetainArchives
        } else {
            Self::DeleteArchives
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::RetainArchives => "retain_archives",
            Self::DeleteArchives => "delete_archives",
        }
    }

    /// Parse the persisted slug back into a policy. `None` for an unknown
    /// value.
    pub fn from_db_str(s: &str) -> Option<Self> {
        match s {
            "retain_archives" => Some(Self::RetainArchives),
            "delete_archives" => Some(Self::DeleteArchives),
            _ => None,
        }
    }
}

crate::string_enum!(
    /// Sandbox status — valid status values for sandbox lifecycle events.
    ///
    /// These match the frontend `SandboxStatus` values.
    SandboxStatus [Hash] {
        NotCreated => "not_created",
        Initializing => "initializing",
        Ready => "ready",
        Stopped => "stopped",
        Removing => "removing",
        Removed => "removed",
        // "fatal" is a legacy spelling already written to the database.
        Error => "error" | "fatal",
    }
);

crate::string_enum!(
    /// Observed Agent lifecycle while its Sandbox is ready.
    AgentStatus {
        Running => "running",
        /// Parked on a person: the run is open, and nothing is running until it is
        /// answered.
        Waiting => "waiting",
        // The sandbox's own `AgentStatus::Stopped` goes on the wire as "stopped"
        // (`sandbox::grpc_server::get_agent_status`); this side has no such variant.
        Idle => "idle" | "stopped",
        Unknown => "unknown",
    }
);

/// Lifecycle of a command registered through `moat cmd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub enum ManagedCommandState {
    Running,
    Exited,
    /// Killed by the sandbox because it outlived its deadline.
    TimedOut,
    /// Killed on an explicit `moat cmd kill`.
    Killed,
}

impl ManagedCommandState {
    pub fn is_running(self) -> bool {
        matches!(self, Self::Running)
    }
}

/// A registered command narrowed to what a status reader needs: running
/// state and a name (full shape: `moatless_api_schemas::sandbox::ManagedCommand`).
///
/// Every time here is an instant, never an elapsed duration: a reader
/// computes "12m in" from `started_at_unix_ms`; a producer value would re-push.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct CommandSummary {
    pub id: String,
    /// Human label, defaulted by the sandbox to a prefix of the command line.
    pub label: String,
    pub state: ManagedCommandState,
    pub started_at_unix_ms: i64,
    /// When the sandbox kills it for outliving its deadline.
    pub deadline_unix_ms: i64,
    /// Set once the command reached a terminal state. 124 is a timeout kill,
    /// matching coreutils `timeout`.
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub exit_code: Option<i32>,
}

/// The complete live status of a Task's Sandbox and Agent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct LiveStatus {
    pub sandbox_status: SandboxStatus,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub agent_status: Option<AgentStatus>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub sandbox_error: Option<String>,
    /// Commands registered through `moat cmd`, running and recently finished.
    ///
    /// The agent reports `idle` while one runs (turn ended, sandbox carrying
    /// the work), so agent status alone can't tell finished from mid-build.
    /// Empty unless the sandbox is `Ready` with something registered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<CommandSummary>,
}

impl LiveStatus {
    /// Attach the registered commands read from the same agent-status call.
    ///
    /// Separate from construction because `derive_live_status` owns the rules
    /// turning raw signals into display status; these are carried through, not
    /// derived.
    #[must_use]
    pub fn with_commands(mut self, commands: Vec<CommandSummary>) -> Self {
        self.commands = commands;
        self
    }
}

/// Sandbox event payload — typed payload for sandbox lifecycle events.
///
/// Used by the pod watcher and provider to publish structured events instead of
/// raw `serde_json::Value`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct SandboxEventPayload {
    /// Human-readable description of the event.
    #[serde(default)]
    pub message: String,
    /// K8s lifecycle event name (e.g. "`pod_ready`", "`container_oom_killed`").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lifecycle_event: Option<String>,
    /// Error detail when applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Exit code of the terminated sandbox container, when known.
    ///
    /// Lets consumers distinguish OOM (137) from an application crash (1) or a
    /// graceful SIGTERM (143); `#[serde(default)]` keeps old events readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// K8s termination reason of the sandbox container (e.g. "`OOMKilled`",
    /// "Error", "Completed"), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminated_reason: Option<String>,
    /// Node the pod was scheduled on (`pod.spec.node_name`). Enables node-level
    /// correlation of otherwise-unrelated tasks that stopped together.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_name: Option<String>,
    /// Why the pod was disrupted, from
    /// `pod.status.conditions[DisruptionTarget].reason`, falling back to
    /// `pod.status.reason`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disruption_reason: Option<String>,
    /// Who caused an intentional stop: "reaper" | "user" | "close" | "restart"
    /// | "`crash_autostop`" | "eviction". Null for events that aren't stops.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initiator: Option<String>,
    /// Seconds the pod spent `Pending` before it was scheduled onto a node.
    /// Attached to `pod_scheduled` events so slow scheduling is readable
    /// directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_seconds: Option<i64>,
    /// Which limit an eviction or a pressure notice names: `workspace_volume`,
    /// `docker_volume`, `container_ephemeral` or `node_pressure`. Absent when
    /// the cause is not a resource limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_cause: Option<String>,
}

/// How long a stored [`SandboxPressure`] is believed without a new report. A
/// pod that died under pressure reports no recovery, so this is what ends its
/// warning.
pub const SANDBOX_PRESSURE_LEASE: std::time::Duration = std::time::Duration::from_secs(180);

/// One resource of a Sandbox near its limit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourcePressure {
    /// When this episode began. A new time means the resource recovered in
    /// between.
    pub since: DateTime<Utc>,
    pub used_bytes: i64,
    pub limit_bytes: i64,
}

/// Which of a Sandbox's limits it is near. All its Members share both.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SandboxPressure {
    pub memory: Option<ResourcePressure>,
    /// The last OOM kill `memory` is held for, `None` when usage alone holds it.
    pub oom_killed_at: Option<DateTime<Utc>>,
    pub disk: Option<ResourcePressure>,
}

impl SandboxPressure {
    pub fn is_calm(&self) -> bool {
        self.memory.is_none() && self.disk.is_none()
    }
}

/// Resources event payload — typed shape for `EventType::Resources` events.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ResourcesEventPayload {
    #[serde(default)]
    pub message: String,
}

/// Which container runtime a sandbox is running on.
///
/// Classifies a provider failure by runtime instead of naming the runtime's own
/// error type, so a caller can depend on this without compiling `kube` or
/// `bollard`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    Kubernetes,
    Docker,
}

impl fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Kubernetes => "Kubernetes",
            Self::Docker => "Docker",
        })
    }
}

/// A sandbox operation failure, in the vocabulary every band shares.
///
/// The two transport variants box their source so this crate names no gRPC
/// type; a caller matches the variant or moves `source` into its own error's
/// `#[source]`, and the status still reaches a log via the source chain.
#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    #[error("sandbox not ready: {0}")]
    NotReady(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("unsupported sandbox operation {operation}: {source}")]
    Unsupported {
        operation: String,
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("sandbox gRPC error in {operation}: {source}")]
    Grpc {
        operation: String,
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("sandbox client error: {0}")]
    GrpcClient(String),
    /// The container runtime under a sandbox failed: `kind` says which runtime.
    ///
    /// `message` is that runtime's boundary's own rendered description — never
    /// a credential or wire detail, which only the boundary sees.
    #[error("{message}")]
    Provider { kind: ProviderKind, message: String },
    #[error("{0}")]
    Other(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every status the backend can serialize must round-trip here — a missing
    /// variant fails the whole `/sandbox/status` response, not just the field.
    #[test]
    fn every_agent_status_deserializes() {
        for wire in ["running", "waiting", "idle", "unknown"] {
            let json = format!("\"{wire}\"");
            let parsed: AgentStatus =
                serde_json::from_str(&json).unwrap_or_else(|e| panic!("{wire}: {e}"));
            assert_eq!(parsed.to_string(), wire);
            assert_eq!(AgentStatus::try_from(wire), Ok(parsed));
        }
    }

    #[test]
    fn agent_status_try_from_accepts_the_sandboxs_own_stopped_spelling() {
        assert_eq!(AgentStatus::try_from("stopped"), Ok(AgentStatus::Idle));
    }

    #[test]
    fn archive_retention_retains_only_when_asked() {
        assert!(ArchiveRetention::RetainArchives.retains());
        assert!(!ArchiveRetention::DeleteArchives.retains());
    }

    #[test]
    fn archive_retention_db_str_round_trips() {
        for r in [
            ArchiveRetention::RetainArchives,
            ArchiveRetention::DeleteArchives,
        ] {
            assert_eq!(ArchiveRetention::from_db_str(r.as_str()), Some(r));
        }
        assert_eq!(ArchiveRetention::from_db_str("bogus"), None);
    }

    #[test]
    fn sandbox_status_serializes_to_snake_case() {
        assert_eq!(
            serde_json::to_string(&SandboxStatus::NotCreated).unwrap(),
            "\"not_created\""
        );
        assert_eq!(
            serde_json::to_string(&SandboxStatus::Initializing).unwrap(),
            "\"initializing\""
        );
        assert_eq!(
            serde_json::to_string(&SandboxStatus::Removed).unwrap(),
            "\"removed\""
        );
    }

    #[test]
    fn sandbox_status_display_covers_every_variant() {
        for (status, text) in [
            (SandboxStatus::NotCreated, "not_created"),
            (SandboxStatus::Initializing, "initializing"),
            (SandboxStatus::Ready, "ready"),
            (SandboxStatus::Stopped, "stopped"),
            (SandboxStatus::Removing, "removing"),
            (SandboxStatus::Removed, "removed"),
            (SandboxStatus::Error, "error"),
        ] {
            assert_eq!(status.to_string(), text);
        }
    }

    #[test]
    fn sandbox_status_try_from() {
        assert_eq!(
            SandboxStatus::try_from("not_created"),
            Ok(SandboxStatus::NotCreated)
        );
        assert_eq!(
            SandboxStatus::try_from("removed"),
            Ok(SandboxStatus::Removed)
        );
        assert_eq!(SandboxStatus::try_from("fatal"), Ok(SandboxStatus::Error));
        assert!(SandboxStatus::try_from("bad").is_err());
    }

    #[test]
    fn sandbox_status_deserializes_the_legacy_alias() {
        assert_eq!(
            serde_json::from_str::<SandboxStatus>("\"fatal\"").unwrap(),
            SandboxStatus::Error
        );
    }

    /// The classification is the machine-readable half; the message is what a
    /// caller renders or logs, and it reads the same whichever runtime failed.
    #[test]
    fn a_provider_failure_renders_its_message_and_keeps_its_kind() {
        for (kind, message) in [
            (
                ProviderKind::Kubernetes,
                "Kubernetes API error: 404 Not Found",
            ),
            (ProviderKind::Docker, "Docker API error during inspect"),
        ] {
            let err = SandboxError::Provider {
                kind,
                message: message.to_string(),
            };
            assert_eq!(err.to_string(), message);
            assert!(matches!(err, SandboxError::Provider { kind: k, .. } if k == kind));
        }
    }

    #[test]
    fn provider_kinds_name_their_runtime() {
        assert_eq!(ProviderKind::Kubernetes.to_string(), "Kubernetes");
        assert_eq!(ProviderKind::Docker.to_string(), "Docker");
    }

    /// A boxed transport source stays reachable through `Error::source`, which
    /// is how the underlying status reaches a log.
    #[test]
    fn a_transport_failure_keeps_its_source_in_the_chain() {
        let err = SandboxError::Grpc {
            operation: "read_file".to_string(),
            source: Box::new(std::io::Error::other("boom")),
        };
        assert!(err.to_string().contains("read_file"));
        assert_eq!(
            std::error::Error::source(&err).map(ToString::to_string),
            Some("boom".to_string()),
            "the transport status stays on the source chain"
        );
    }
}

crate::string_enum!(
    /// Persisted application intent for a task's sandbox lifecycle.
    SandboxDesiredState {
        Running => "running",
        Stopped => "stopped",
        Removed => "removed",
    }
);

crate::string_enum!(
    /// Reason the persisted sandbox intent moved away from `running`.
    SandboxStopReason {
        User => "user",
        IdleReaper => "idle_reaper",
        Cleanup => "cleanup",
        System => "system",
        Error => "error",
    }
);

#[cfg(test)]
mod wire_contract {
    use super::*;

    #[test]
    fn sandbox_intent_wire_strings() {
        for (value, wire) in [
            (SandboxDesiredState::Running, "running"),
            (SandboxDesiredState::Stopped, "stopped"),
            (SandboxDesiredState::Removed, "removed"),
        ] {
            assert_eq!(value.as_str(), wire);
            assert_eq!(SandboxDesiredState::try_from(wire), Ok(value));
            assert_eq!(
                serde_json::to_string(&value).unwrap(),
                format!("\"{wire}\"")
            );
        }
        for (value, wire) in [
            (SandboxStopReason::User, "user"),
            (SandboxStopReason::IdleReaper, "idle_reaper"),
            (SandboxStopReason::Cleanup, "cleanup"),
            (SandboxStopReason::System, "system"),
            (SandboxStopReason::Error, "error"),
        ] {
            assert_eq!(value.as_str(), wire);
            assert_eq!(SandboxStopReason::try_from(wire), Ok(value));
            assert_eq!(
                serde_json::to_string(&value).unwrap(),
                format!("\"{wire}\"")
            );
        }
    }
}

/// Whether failing to reach a sandbox means there is no sandbox to reach.
///
/// The gate on every snapshot fallback: only a task with nothing running may be
/// answered from a stored copy — a sandbox that *is* up but refused the request
/// has current files, and an older tree would be stale.
pub fn no_live_sandbox(error: &SandboxError) -> bool {
    matches!(error, SandboxError::NotReady(_) | SandboxError::NotFound(_))
}

/// The sandbox's own HTTP control port.
pub const SANDBOX_HTTP_PORT: u16 = 8001;
/// The dind Docker socket inside the sandbox.
pub const SANDBOX_DIND_PORT: u16 = 2375;
/// The pod port a published preview reaches, where the sandbox's preview proxy
/// answers on behalf of every published port.
///
/// A constant, not configuration: the Service's `targetPort` and the
/// proxy's listener are two ends of one wire set by different processes, so
/// a per-sandbox value could drift undetected.
pub const SANDBOX_PREVIEW_PROXY_PORT: u16 = 8003;
/// The loopback port the shared browser's debugging protocol answers on, which
/// gives whoever reaches it full control of the agent's pages.
///
/// Reserved because the preview proxy rewrites `Host` and `Origin` to
/// `localhost`, the two headers Chromium checks before it lets a caller in.
pub const SANDBOX_BROWSER_DEBUG_PORT: u16 = 29222;

/// Prefix the pod's preview proxy puts on the name of every cookie a previewed
/// server sets. A cookie without it is not the server's, so the preview edge
/// and the proxy both keep it from the pod.
pub const PREVIEW_COOKIE_PREFIX: &str = "__moatless_preview_";

/// Prefix of every Moatless API key, which the preview edge and the pod's
/// preview proxy keep from a previewed server.
pub const API_KEY_PREFIX: &str = "mvk_";

/// Whether `port` belongs to the sandbox's own control plane rather than to
/// anything a workspace may expose.
///
/// Routing the preview edge onto the control port, gRPC channel, or Docker
/// socket is a sandbox escape; binding the proxy's own port would shadow
/// the listener every preview routes through.
#[must_use]
pub fn is_reserved_sandbox_port(port: u16, grpc_port: u16) -> bool {
    port == SANDBOX_HTTP_PORT
        || port == grpc_port
        || port == SANDBOX_DIND_PORT
        || port == SANDBOX_PREVIEW_PROXY_PORT
        || port == SANDBOX_BROWSER_DEBUG_PORT
}
