//! Sandbox API request/response schemas.

use serde::{Deserialize, Serialize};

use crate::enums::SandboxDesiredState;

// =============================================================================
// Sandbox model types (shared between schemas and backend)
// =============================================================================

pub use moatless_types::sandbox::{
    AgentStatus, CommandSummary, LiveStatus, ManagedCommandState, SandboxStatus,
};
pub use moatless_workspace_types::schemas::workspace::CeilingSource;

/// Direct access to one task's workspace `restic` repository, for the `restic`
/// CLI.
///
/// Every field is a credential: the session reaches only this task's prefix,
/// the password opens only this task's repository, and both are live until
/// `expires_at`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceRepositoryAccessResponse {
    /// The repository as `restic -r` addresses it.
    pub repository: String,
    pub bucket: String,
    /// Key prefix the repository is rooted at, with no trailing slash.
    pub prefix: String,
    pub region: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: String,
    /// RFC 3339. The credentials stop working here; the password does not
    /// expire.
    pub expires_at: String,
    pub password: String,
}

/// Resource metrics from sandbox GET /status
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ResourceMetrics {
    pub memory_usage_mb: f64,
    pub memory_limit_mb: Option<f64>,
    pub memory_usage_percent: Option<f64>,
    pub cpu_usage_percent: Option<f64>,
    pub event_loop_latency_ms: f64,
    pub uptime_seconds: f64,
}

// =============================================================================
// API response schemas
// =============================================================================

/// A provider-agnostic runtime event associated with a sandbox.
///
/// K8s mode sources these from K8s Event objects (`FailedScheduling`,
/// `BackOff`, Pulling); Docker mode populates from `docker events`.
#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct RuntimeEvent {
    /// Event reason (e.g. "`BackOff`", "`FailedScheduling`", "Pulling",
    /// "`OOMKilled`")
    pub reason: String,
    /// Human-readable message
    pub message: String,
    /// Severity: "normal" or "warning"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub severity: Option<String>,
    /// Number of times this event has occurred
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<i32>,
    /// Last time the event occurred (ISO 8601)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_timestamp: Option<String>,
}

/// Container-level diagnostics for troubleshooting sandbox issues.
#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ContainerDiagnostics {
    pub name: String,
    /// Container state: "running", "waiting", "terminated", "unknown"
    pub state: String,
    pub restart_count: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminated_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_terminated_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_reason: Option<String>,
    /// CPU usage in millicores (from K8s Metrics API, if available)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_millicores: Option<u64>,
    /// Memory usage in megabytes (from K8s Metrics API, if available)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u64>,
}

/// Wakeup timer armed by the agent via `ScheduleWakeup`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct WakeupJobInfo {
    pub reason: String,
    pub prompt_preview: String,
    pub wakeup_at_unix_ms: i64,
}

/// Watch that re-triggers the agent once one of the registered commands
/// captured at the end of a turn finishes (subprocess mode only).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct BackgroundWatchJobInfo {
    pub command_count: u32,
    pub commands: Vec<String>,
}

/// Per-kind payload for a scheduled job.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ScheduledJobKind {
    Wakeup(WakeupJobInfo),
    BackgroundWatch(BackgroundWatchJobInfo),
}

/// Snapshot of one scheduled job currently registered in the sandbox.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ScheduledJobInfo {
    pub id: String,
    pub registered_at_unix_ms: i64,
    #[serde(flatten)]
    pub kind: ScheduledJobKind,
}

/// One long-running command the agent registered through `moat cmd`. The
/// sandbox owns the process, so it is the only work that defers the idle reaper
/// — a process forked any other way never appears here.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ManagedCommand {
    pub id: String,
    pub command: String,
    pub label: String,
    pub pid: u32,
    pub started_at_unix_ms: i64,
    /// Seconds the sandbox gives it before killing it and marking it timed out.
    pub timeout_secs: u64,
    pub deadline_unix_ms: i64,
    pub state: ManagedCommandState,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub exit_code: Option<i32>,
    /// Combined stdout/stderr, readable from inside the sandbox.
    pub log_path: String,
    pub finished_at_unix_ms: i64,
}

impl ManagedCommand {
    /// Narrow to what a live-status reader needs. See [`CommandSummary`].
    pub fn summary(&self) -> CommandSummary {
        CommandSummary {
            id: self.id.clone(),
            label: self.label.clone(),
            state: self.state,
            started_at_unix_ms: self.started_at_unix_ms,
            deadline_unix_ms: self.deadline_unix_ms,
            exit_code: self.exit_code,
        }
    }
}

/// Full sandbox status response to frontend (matches TS
/// `SandboxStatusFullResponse`)
#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct SandboxStatusFullResponse {
    pub sandbox_status: SandboxStatus,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub sandbox_error: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub agent_status: Option<AgentStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resources: Option<ResourceMetrics>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_diagnostics: Option<Vec<ContainerDiagnostics>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_events: Option<Vec<RuntimeEvent>>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub scheduled_jobs: Vec<ScheduledJobInfo>,
    /// Commands registered through `moat cmd`, running and recently finished.
    /// Empty when the agent registered none.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub commands: Vec<ManagedCommand>,
    /// Desired sandbox lifecycle intent recorded on the task
    /// (`running`/`stopped`/`removed`). Reflects the last user/system action,
    /// independent of the live pod phase. `None` when it can't be resolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox_desired_state: Option<SandboxDesiredState>,
    /// Image the currently-provisioned sandbox container is running, read from
    /// the live Deployment/container. `None` when no sandbox exists yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_sandbox_image: Option<String>,
    /// Image a fresh (re)deploy would use: the per-repo `docker_image` override
    /// when set, otherwise the configured default.
    ///
    /// Compare against `current_sandbox_image` to know whether a redeploy would
    /// change the image.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_sandbox_image: Option<String>,
    /// `true` when `current_sandbox_image` matches `latest_sandbox_image`.
    /// `None` when either image is unknown (e.g. no sandbox provisioned).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_up_to_date: Option<bool>,
}

// ── File operation DTOs ──────────────────────────────────────────

/// File tree response with git change summary.
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct FileTreeResponse {
    pub tree: Vec<FileTreeNodeDto>,
    pub git_summary: GitSummaryDto,
    pub origin: ContentOrigin,
}

/// A node in the file tree (file or directory).
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct FileTreeNodeDto {
    pub name: String,
    pub path: String,
    #[serde(rename = "type")]
    pub node_type: String,
    pub is_changed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub additions: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deletions: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_staged: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(no_recursion))]
    pub children: Option<Vec<FileTreeNodeDto>>,
}

/// Git change summary across the workspace.
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct GitSummaryDto {
    pub total_files: i32,
    pub total_additions: i32,
    pub total_deletions: i32,
    pub total_staged: i32,
    pub total_modified: i32,
    pub compare_base: String,
    pub has_changes: bool,
}

/// File content response with optional git change info.
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct FileContentResponse {
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub additions: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deletions: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_modified: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_binary: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    pub origin: ContentOrigin,
}

/// Request body for writing a file.
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct WriteFileRequestBody {
    pub path: String,
    pub content: String,
}

/// Response for listing files.
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ListFilesResponse {
    pub files: Vec<String>,
    pub origin: ContentOrigin,
}

/// Request body for searching files by name.
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct SearchByNameRequest {
    pub query: String,
    #[serde(default)]
    pub case_sensitive: Option<bool>,
    #[serde(default)]
    pub max_results: Option<i32>,
}

/// Response for searching files by name.
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct SearchByNameResponse {
    pub files: Vec<FileNameMatchDto>,
    pub total_matches: i32,
    pub origin: ContentOrigin,
}

/// A file name match in the search results.
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct FileNameMatchDto {
    pub path: String,
    pub matches: i32,
}

// ── Moatless tool names ──────────────────────────────────────────

/// Provision response
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ProvisionResponse {
    pub status: SandboxStatus,
}

/// All available Moatless tool names injected into the agent sandbox.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum MoatlessToolName {
    #[serde(rename = "updateTaskMetadata")]
    UpdateTaskMetadata,
    #[serde(rename = "install")]
    Install,
    #[serde(rename = "updateRepositoryConfig")]
    UpdateRepositoryConfig,
    #[serde(rename = "getRepositoryConfig")]
    GetRepositoryConfig,
    #[serde(rename = "navigatePreview")]
    NavigatePreview,
    #[serde(rename = "clickElement")]
    ClickElement,
    #[serde(rename = "evaluateJavaScript")]
    EvaluateJavaScript,
    #[serde(rename = "fillPreviewForm")]
    FillPreviewForm,
    #[serde(rename = "takePreviewSnapshot")]
    TakePreviewSnapshot,
}

/// Which copy of the workspace answered a file read.
///
/// A stopped sandbox is still readable from the stored workspace snapshot, so a
/// caller must be able to tell live content from content frozen when the pod
/// stopped.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub enum ContentSource {
    /// A running sandbox read the file from its own disk.
    Sandbox,
    /// The stored workspace answered, because no sandbox is running.
    Snapshot,
}

/// Where a file answer came from, carried by every file response.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ContentOrigin {
    pub source: ContentSource,
    /// When the snapshot this came from was written, RFC 3339. Absent for
    /// [`ContentSource::Sandbox`], whose answer is current by construction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub synced_at: Option<String>,
}

impl ContentOrigin {
    pub fn sandbox() -> Self {
        Self {
            source: ContentSource::Sandbox,
            synced_at: None,
        }
    }

    pub fn snapshot(synced_at: chrono::DateTime<chrono::Utc>) -> Self {
        Self {
            source: ContentSource::Snapshot,
            synced_at: Some(synced_at.to_rfc3339()),
        }
    }
}

#[cfg(test)]
mod wire_contract_tests {
    use super::*;

    #[test]
    fn binary_snapshot_content_round_trips_without_losing_provenance() {
        let wire = serde_json::json!({
            "content": "AAEC", "isBinary": true, "mediaType": "image/png",
            "origin": { "source": "snapshot", "syncedAt": "2026-09-06T10:00:00+00:00" }
        });
        let response: FileContentResponse = serde_json::from_value(wire.clone()).expect("response");
        assert_eq!(serde_json::to_value(response).expect("serialized"), wire);
    }

    #[test]
    fn live_origin_does_not_claim_a_snapshot_timestamp() {
        assert_eq!(
            serde_json::to_value(ContentOrigin::sandbox()).expect("origin"),
            serde_json::json!({"source": "sandbox"})
        );
    }
}

// =============================================================================
// Resize
// =============================================================================

/// A resize of a task's sandbox, as Kubernetes quantity strings.
///
/// `cpu` and `memory` are limits; the matching requests scale with them.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ResizeRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<String>,
    /// The `workspace-data` emptyDir size. Refused for a sandbox with a PVC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docker: Option<bool>,
    /// Whether the resize may replace the pod, which ends the running turn.
    #[serde(default)]
    pub allow_rebuild: bool,
}

/// A sandbox container's size, as Kubernetes quantity strings.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct SandboxSize {
    pub cpu_request: Option<String>,
    pub cpu_limit: Option<String>,
    pub memory_request: Option<String>,
    pub memory_limit: Option<String>,
    pub storage: Option<String>,
    pub docker_access: bool,
}

/// One bound of a resize ceiling and who set it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ResizeCeilingBound {
    pub value: String,
    pub source: CeilingSource,
}

/// The ceiling a sandbox is held to. A missing field is not resizable.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ResizeCeiling {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<ResizeCeilingBound>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<ResizeCeilingBound>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<ResizeCeilingBound>,
    /// `value` is `true` when a resize may turn on Docker access.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docker: Option<ResizeCeilingBound>,
}

/// A finished resize.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ResizeResponse {
    /// `in_place`, `rebuild`, `next_start` or `none`.
    pub method: String,
    pub current: SandboxSize,
    pub ceiling: ResizeCeiling,
}

/// A sandbox's size, its Workspace default and its ceiling.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ResourcesResponse {
    pub current: SandboxSize,
    pub workspace_default: SandboxSize,
    pub ceiling: ResizeCeiling,
    /// Whether a PVC backs the workspace, so `storage` is not resizable.
    pub uses_pvc: bool,
}

/// Why a resize was refused.
///
/// `code` is `ceiling_exceeded` (403), `storage_not_resizable`, `infeasible`
/// or `in_place_unavailable` (409). `field`, `value`, `limit` and `source`
/// describe a `ceiling_exceeded`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ResizeErrorBody {
    pub error: String,
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}
