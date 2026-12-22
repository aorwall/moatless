//! Loop API schemas.
//!
//! A Loop is a standing definition of recurring agent work (CONTEXT.md, the
//! Loop model decision) that fires on a Schedule or a Subscription and drives
//! one or more Tasks. These types are the `/api/v1/loops` request/response DTOs
//! plus the repo-sync outcome types for `.moatless/loops/<name>/LOOP.md`
//! reconciliation.

use serde::{Deserialize, Serialize};

use crate::bindings::TaskBindingResponse;
use crate::enums::{AdapterKind, RoutingMode, Scope, TaskStatus};
use moatless_types::agent::AgentProperties;
use moatless_workspace_types::schemas::repository::RepositoryResponse;
use moatless_workspace_types::schemas::workspace::WorkspaceSyncSummary;

pub use moatless_types::loops::LoopKind;

pub use moatless_types::loops::LoopConfigSource;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum LoopExecutionState {
    AwaitingApproval,
    Active,
    Paused,
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct LoopConfig {
    /// The Workspace every task this Loop spawns runs in. Its primary placement
    /// is the repository those tasks run against.
    pub workspace_id: String,
    pub routing_mode: RoutingMode,
    pub ongoing_task_id: Option<String>,
    pub task_name: Option<String>,
    pub prompt: Option<String>,
    pub tag_ids: Vec<String>,
    /// Memory keys, or key prefixes ending in `*`, read from this Loop's scope
    /// and listed in each spawned Task's prompt. A `LOOP.md` sets them with
    /// `memory.preload`.
    #[serde(default)]
    pub memory_preload: Vec<String>,
    /// Skills every task this Loop spawns activates on each fresh agent
    /// session.
    pub skills: Vec<String>,
    /// Harness settings every task this Loop spawns runs with. A `LOOP.md`
    /// sets them with `agentProperties`.
    #[serde(default)]
    pub agent_properties: AgentProperties,
    pub run_as_user_id: Option<String>,
    pub agent_profile: String,
    /// Model the spawned Tasks run on, from the `agent_profile` entry's catalog
    /// models. `None` means "inherit the platform default the sandbox resolves
    /// for `agent_profile`". Flows into `tasks.model` when this Loop spawns a
    /// task.
    pub model: Option<String>,
    /// See [`moatless_types::loops::LoopContext::close_after_settled_days`].
    #[serde(alias = "inactiveTtlDays")]
    pub close_after_settled_days: Option<i32>,
    /// See [`moatless_types::loops::LoopContext::settle_after_hours`]; `0`
    /// never auto-settles.
    pub settle_after_hours: Option<i32>,
    /// Extra node labels for the sandboxes this Loop spawns, merged over the
    /// deployment-wide selector and outranking the Workspace's own value.
    /// Admin-only, and never declared in `LOOP.md`.
    #[cfg_attr(feature = "openapi", schema(value_type = Option<Object>))]
    pub node_selector: Option<std::collections::BTreeMap<String, String>>,
    /// Stop this Loop's sandbox as soon as its agent run finishes, rather than
    /// holding the pod for the idle TTL.
    pub stop_when_done: Option<bool>,
    /// Longest, in seconds, inbound Adapter events for one Binding are held so
    /// they reach the Task as one message. `None` inherits the deployment
    /// default for the adapter kind (60 for `pull_request`, else off); `0`
    /// delivers every event on its own.
    pub message_buffer_seconds: Option<i32>,
    /// The JSON Schema each turn this Loop starts returns a checked value for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<Object>))]
    pub output_schema: Option<serde_json::Value>,
    /// Re-run a spawned Task's failed turn once on another agent, in the same
    /// Task, when its provider will not serve it; see
    /// `moatless_server::event_handler::agent_fallback`. A Task no Loop
    /// created always falls back.
    pub fallback_to_other_agent: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct Subscription {
    pub adapter_kind: AdapterKind,
    pub connection_id: String,
    pub source_matcher: String,
    /// Further sources the Loop listens to besides `source_matcher`; only a
    /// Slack Loop declares any.
    #[serde(default)]
    pub extra_source_matchers: Vec<String>,
    pub source_name: Option<String>,
    #[cfg_attr(feature = "openapi", schema(value_type = Object))]
    pub event_filter: serde_json::Value,
    #[cfg_attr(feature = "openapi", schema(value_type = Option<Object>))]
    pub adapter_config: Option<serde_json::Value>,
    pub allow_direct_send: bool,
    pub close_task_on_close: bool,
    pub notify_on_success: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct Schedule {
    pub cron_expression: String,
    pub timezone: String,
    pub message_template: String,
    pub last_fired_at: Option<String>,
    pub next_fire_at: String,
    pub locked_by: Option<String>,
    pub locked_until: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ManualSource {}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(untagged)]
pub enum LoopSource {
    AdapterEvent(Subscription),
    Schedule(Schedule),
    Manual(ManualSource),
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct Loop {
    pub id: String,
    /// Human-readable name. Required on every Loop — for Git-declared Loops it
    /// comes from the `name` frontmatter of `.moatless/loops/<dir>/LOOP.md`.
    pub name: String,
    pub kind: LoopKind,
    pub active: bool,
    pub scope: Scope,
    pub owner_user_id: Option<String>,
    pub created_by: String,
    pub created_at: String,
    pub updated_at: String,
    pub config_source: LoopConfigSource,
    pub synced_from_git: bool,
    pub source_repository_id: Option<String>,
    pub source_key: Option<String>,
    pub source_config_path: Option<String>,
    pub deleted: bool,
    pub execution_state: LoopExecutionState,
    pub config: LoopConfig,
    pub source: LoopSource,
}

/// Body of `POST /api/v1/loops/{id}/run`.
#[derive(Debug, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct RunLoopRequest {
    /// The firing's first message. Defaults to a schedule Loop's message
    /// template; required for any other Loop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Response of `POST /api/v1/loops/{id}/run`.
#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct RunLoopResponse {
    /// The Task the firing opened, or the Ongoing Task it messaged.
    pub task_id: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct LoopRecentTaskSummary {
    pub task_id: String,
    pub short_id: Option<String>,
    pub title: String,
    pub status: TaskStatus,
    pub created_at: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct LoopRecentTaskItem {
    pub task: LoopRecentTaskSummary,
    /// `None` for schedule loops (no return-channel binding) and for
    /// adapter-event tasks that lost their original binding.
    pub binding: Option<TaskBindingResponse>,
}

// ---- Repo loop sync (`.moatless/loops/<name>/LOOP.md`) ----

/// One loop that was skipped during a sync, with a human-readable reason (e.g.
/// "no github connection for org acme").
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct LoopSyncSkip {
    /// The loop directory name (`.moatless/loops/<loop>/`).
    pub loop_name: String,
    /// Why the loop was skipped.
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct LoopSyncWarning {
    pub loop_name: String,
    pub field: String,
    pub message: String,
}

/// Summary of reconciling a repo's `.moatless/loops/` into Loop tables.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct LoopSyncSummary {
    /// Loops inserted.
    pub created: u32,
    /// Existing Loops updated in place.
    pub updated: u32,
    /// Loops removed because their directory is gone.
    pub removed: u32,
    /// Manual overrides or deletion tombstones preserved during repository
    /// sync.
    pub overrides_skipped: u32,
    /// Loops that were present but not synced, with reasons.
    pub skipped: Vec<LoopSyncSkip>,
    /// Non-fatal authoring warnings, including ignored Git authority fields.
    pub warnings: Vec<LoopSyncWarning>,
}

/// Response for `POST /api/v1/repositories/{id}/sync-config`.
///
/// Wraps the updated repository plus reconciliation summaries; this explicit
/// sync also reclaims manually overridden workspaces — see
/// [`WorkspaceSyncSummary::reclaimed`].
#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncConfigResponse {
    pub repository: RepositoryResponse,
    pub loops: LoopSyncSummary,
    pub workspaces: WorkspaceSyncSummary,
}
