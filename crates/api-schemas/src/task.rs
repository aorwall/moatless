//! Task request/response types.

use serde::{Deserialize, Serialize};

use crate::bindings::TaskBindingSummary;
use crate::enums::{
    CheckoutMode, SandboxDesiredState, SandboxStopReason, TaskRelationType, TaskRepositorySource,
    TaskStatus, Visibility,
};
use moatless_types::agent::{AgentMode, AgentProfile};

/// A typed link from one task to another, with optional JSON context.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct TaskRelationDto {
    pub id: String,
    pub from_task_id: String,
    pub to_task_id: String,
    pub relation_type: TaskRelationType,
    /// Free-form metadata describing why/how the relation was created.
    #[cfg_attr(feature = "openapi", schema(value_type = Object))]
    pub context: serde_json::Value,
    pub created_at: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct CreateTaskRequest {
    /// Ignored: the workspace's primary placement is the repository the task
    /// runs against. Accepted so a caller that still sends it is not rejected.
    #[serde(default)]
    pub repository_id: Option<String>,
    /// The workspace to run the task in, which drives the task's repositories.
    /// When unset, `parent_task_id`'s workspace is used; a request with neither
    /// is a bad request.
    pub workspace_id: Option<String>,
    /// Existing running Sandbox to join. Omit to create the task's own Sandbox.
    pub sandbox_id: Option<String>,
    /// Checkout relationship to other members when `sandbox_id` is supplied.
    /// Omit for the shared checkout, which is also the single-member behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout_mode: Option<CheckoutMode>,
    /// An `AgentProfile` id, parsed by the task service so an unknown one is a
    /// 400 listing the options rather than a JSON extraction error.
    pub agent_profile: Option<String>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub branch: Option<String>,
    pub message: Option<String>,
    pub model: Option<String>,
    pub agent_mode: Option<AgentMode>,
    /// Reasoning effort for the first turn, in the agent's own vocabulary
    /// (`low`/`medium`/`high`/`xhigh`/`max` for Claude,
    /// `minimal`/`low`/`medium`/`high` for Codex).
    ///
    /// Omit to leave the agent on its own default.
    pub effort: Option<String>,
    #[serde(default)]
    pub contexts: Vec<MessageContextInput>,
    #[serde(default)]
    pub file_ids: Vec<String>,
    pub parent_task_id: Option<String>,
    /// The identity the task's Sandbox acts as outward — a user id or a login.
    /// Only an admin naming a bot may set it; omit it to run as the caller.
    #[serde(default)]
    pub run_as_user_id: Option<String>,
    #[serde(default)]
    pub headless: Option<bool>,
    /// Skills to activate for the first turn. Names only — the sandbox resolves
    /// each one's `SKILL.md` on disk and frontloads its body ahead of the
    /// message.
    #[serde(default)]
    pub skills: Vec<String>,
    /// A JSON Schema the first turn's result must fit; needs `message`. The
    /// agent submits the value, and the backend checks it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<Object>))]
    pub output_schema: Option<serde_json::Value>,
    /// See [`moatless_types::task::Task::agent_properties`].
    #[serde(default)]
    pub agent_properties: moatless_types::agent::AgentProperties,
}

/// Where a result asked of a Turn stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum TurnOutputStatus {
    /// The Turn waits or runs, or a later one that may submit it runs.
    Pending,
    /// A value that fits the schema is stored.
    Submitted,
    /// The Turn ended without one.
    Missing,
}

/// The newest result a Task was asked for with an output schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct TurnOutput {
    /// The Turn asked for it; absent while the message asking waits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_number: Option<i32>,
    pub status: TurnOutputStatus,
    /// The checked value. Read `status` first: `null` is a legal value.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_value"
    )]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<Object>))]
    pub value: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, format = DateTime))]
    pub submitted_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Why the newest submission was refused, until one is accepted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<String>,
}

/// A present `null` as `Some(Null)`, which serde would read as `None`.
fn present_value<'de, D>(deserializer: D) -> Result<Option<serde_json::Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    serde_json::Value::deserialize(deserializer).map(Some)
}

/// Branch a Task off another Task at one of its completed turns.
///
/// Everything the fork runs against (repository, workspace, branch, Agent
/// profile, model) comes from the Task being forked unless named here.
#[derive(Debug, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ForkTaskRequest {
    /// The source Task's turn the copy stops after. Omit to cut after its
    /// newest turn that reached a terminal status.
    pub at_turn: Option<i32>,
    /// The fork's own first message — what to try instead. Omit to create the
    /// fork idle, and send to it later.
    pub message: Option<String>,
    /// Join the source Task's Sandbox on its shared checkout instead of
    /// provisioning one from a copy of its workspace archive.
    #[serde(default)]
    pub same_sandbox: Option<bool>,
    /// Reasoning effort for the first turn, in the agent's own vocabulary.
    pub effort: Option<String>,
    pub model: Option<String>,
    /// The Agent profile the fork runs; omit to run the source's. Another
    /// harness's profile transcodes the history up to the cut.
    #[serde(default)]
    pub agent_profile: Option<String>,
    pub agent_mode: Option<AgentMode>,
    /// Skills to activate for the first turn.
    #[serde(default)]
    pub skills: Vec<String>,
}

/// Data for an element context (selected UI component).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ElementContextData {
    pub component_id: String,
    pub path: String,
    pub line: i32,
    pub column: i32,
    pub component_name: String,
}

/// Data for a preview URL context.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct PreviewUrlContextData {
    pub path: String,
    pub url: Option<String>,
}

/// Data for a file attachment context. Filled in by the backend at read time
/// from `file_metadata`; senders supply only `reference_id`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct FileContextData {
    pub filename: String,
    pub mime_type: String,
    pub size: i64,
}

/// A context attached to a message, discriminated by `type`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "type")]
pub enum MessageContextInput {
    /// Selected UI element context.
    #[serde(rename = "element", rename_all = "camelCase")]
    Element {
        reference_id: String,
        data: ElementContextData,
    },
    /// Preview URL context.
    #[serde(rename = "previewUrl", rename_all = "camelCase")]
    PreviewUrl {
        reference_id: String,
        data: PreviewUrlContextData,
    },
    /// Uploaded file attachment context.
    #[serde(rename = "file", rename_all = "camelCase")]
    File {
        /// Upload ID returned by `POST /api/v1/uploads`.
        reference_id: String,
        /// Backend-resolved metadata. Senders may pass an empty default — the
        /// backend overwrites it from `file_metadata` before persisting.
        #[serde(default)]
        data: FileContextData,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct UpdateTaskMetadataRequest {
    pub name: Option<String>,
    pub description: Option<String>,
    /// Model for the task's later turns. Each delivery falls back to it, so a
    /// change takes effect from the next turn and leaves the running one alone.
    pub model: Option<String>,
    /// The Agent profile the task's next turn runs. A running turn finishes
    /// on the one it started with; another harness's profile transcodes the
    /// history into it.
    #[serde(default)]
    pub agent_profile: Option<String>,
}

/// What cancelling a task did.
#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct CancelTaskResponse {
    /// The open tasks whose agents were stopped: the cancelled task, then its
    /// created-by descendants.
    pub stopped_task_ids: Vec<String>,
    /// Pending Messages addressed to those tasks, cancelled before any turn
    /// took them.
    pub disposed_messages: u64,
}

/// Settle a task for its agent.
#[derive(Debug, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct SettleTaskRequest {
    /// The task the calling agent runs as. The one its sandbox was created for
    /// when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_task_id: Option<String>,
}

/// When a settle an agent asked for takes effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub enum SettleTiming {
    /// The running turn's normal end applies it.
    AtTurnEnd,
    /// Settled already; no turn was running.
    Now,
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct SettleTaskResponse {
    pub settles: SettleTiming,
    /// How many followers this leaves unsettled, by their own choice.
    pub kept_open_for: i64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct CloseTaskRequest {
    /// Whether descendant tasks created by this task should also be closed.
    /// Required when the task has children; optional for leaf tasks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close_children: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct UpdateVisibilityRequest {
    pub visibility: Visibility,
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct UpdateTaskTtlRequest {
    /// New idle TTL in minutes. Must be `>= 0`. `0` disables the idle reaper
    /// for this task (sandbox stays alive until explicitly stopped). Omit to
    /// leave the current idle TTL unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_minutes: Option<i32>,
    /// New days from settling to auto-closing. Must be `>= 0`. `0` disables
    /// auto-close for this task (it stays Open until closed explicitly). Omit
    /// to leave the current value unchanged.
    #[serde(
        default,
        alias = "inactiveTtlDays",
        skip_serializing_if = "Option::is_none"
    )]
    pub close_after_settled_days: Option<i32>,
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct SetTagsRequest {
    pub tags: Vec<String>,
}

/// A repository a Task now works in, such as one it cloned.
#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct AddTaskRepositoryRequest {
    pub repository_id: String,
}

/// A repository a Task works in.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct TaskRepositoryResponse {
    pub repository_id: String,
    pub source: TaskRepositorySource,
    /// RFC 3339.
    pub added_at: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams))]
#[serde(rename_all = "camelCase")]
pub struct ListTasksQuery {
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    pub status: Option<TaskStatus>,
    pub repository_id: Option<String>,
    pub created_by: Option<String>,
    pub tag: Option<String>,
    pub parent_task_id: Option<String>,
    /// When set, restrict results to tasks this user follows. Drives the
    /// personal task list (own tasks plus followed tasks from other users).
    pub followed_by: Option<String>,
}

/// Where a forked task was branched from, derived from its `forked_from`
/// relation. `at_turn` is the source task's turn the copy stops after; `None`
/// means the whole conversation was copied.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ForkOrigin {
    pub task_id: String,
    pub at_turn: Option<i32>,
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct TaskResponse {
    pub task_id: String,
    pub short_id: Option<String>,
    pub title: String,
    pub name: Option<String>,
    pub description: Option<String>,
    pub status: TaskStatus,
    pub agent_profile: AgentProfile,
    /// `None` for a task on a Workspace that places no repository.
    pub repository_id: Option<String>,
    pub repository_name: Option<String>,
    /// Workspace the task runs in. Every task has one, so this is only `None`
    /// for a response built without reading the persisted row.
    pub workspace_id: Option<String>,
    /// Display name for `workspace_id`, resolved alongside `repository_name`.
    /// `None` when the workspace row is deleted or its lookup failed; clients
    /// showing this as a label fall back to the repository.
    pub workspace_name: Option<String>,
    /// Sandbox this Task belongs to. `None` means it has never been started.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox_id: Option<String>,
    /// Checkout relationship to other members of the Sandbox. `None` reads as
    /// `shared` for tasks created before this field existed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkout_mode: Option<CheckoutMode>,
    pub branch: Option<String>,
    pub model: Option<String>,
    pub created_at: String,
    pub last_message_at: String,
    pub total_cost_usd: f64,
    pub template_id: Option<String>,
    pub created_by: Option<String>,
    pub created_by_display_name: Option<String>,
    /// The verified person who requested the Loop's work, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reporter_user_id: Option<String>,
    /// See [`moatless_types::task::Task::agent_properties`].
    #[serde(default)]
    pub agent_properties: moatless_types::agent::AgentProperties,
    pub visibility: Visibility,
    pub owner_user_id: Option<String>,
    /// Derived from whichever parent relation in `relations` makes this task a
    /// child (`created_by` or `forked_from`).
    ///
    /// Kept for backward compatibility with clients that pre-date `relations`;
    /// read `forked_from` to tell the two apart.
    pub parent_task_id: Option<String>,
    /// Set when this task was branched off another one. `parent_task_id` names
    /// the same task; this field says the edge is a fork and where it was cut.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<ForkOrigin>,
    /// Typed relations this task has to other tasks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relations: Vec<TaskRelationDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub append_system_prompt: Option<String>,
    pub tags: Vec<TagResponse>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bindings: Vec<TaskBindingSummary>,
    /// Idle TTL in minutes. The reaper stops the sandbox when no activity has
    /// occurred for this many minutes. `0` means "never reap".
    pub ttl_minutes: i32,
    /// Days the reaper waits after the task is settled before closing it.
    /// `0` means "never auto-close".
    pub close_after_settled_days: i32,
    /// Idle hours after which the reaper settles the task. `None` follows
    /// the deployment default (`TASK_SETTLE_AFTER_HOURS`); `0` never settles.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settle_after_hours: Option<i32>,
    /// RFC3339 timestamp of when the sandbox was last started. `None` if the
    /// task has never had a sandbox running.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox_started_at: Option<String>,
    /// Persisted target state for the task's sandbox. This is application
    /// intent, not live infrastructure status.
    pub sandbox_desired_state: SandboxDesiredState,
    /// Reason the sandbox was intentionally moved away from `running`, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox_stop_reason: Option<SandboxStopReason>,
    /// RFC3339 timestamp for the last desired-state transition.
    pub sandbox_desired_state_updated_at: String,
    /// RFC3339 timestamp of when the requesting user last read this task's
    /// conversation. `None` if they have never opened it. Compare against
    /// `last_message_at` to derive unread state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_read_at: Option<String>,
    /// Whether the requesting user follows this task. Followed tasks appear in
    /// the user's personal task list. `None` when the response was built
    /// without a requesting-user context.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_following: Option<bool>,
}

/// Aggregate token counts for a task conversation.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct TaskTokenTotals {
    pub input_tokens: i64,
    pub output_tokens: i64,
    /// Cache-write plus cache-read input tokens.
    pub cached_input_tokens: i64,
    pub cache_creation_input_tokens: i64,
    pub cache_read_input_tokens: i64,
    pub total_tokens: i64,
}

/// Token usage attached to a single assistant message.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct TaskMessageTokenUsage {
    pub message_uuid: String,
    pub timestamp: String,
    pub turn_number: Option<i32>,
    pub model: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cached_input_tokens: i64,
    pub total_tokens: i64,
}

/// Tool-call aggregate for a task conversation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct TaskToolCallStats {
    pub tool_name: String,
    pub total_calls: i64,
    pub failed_calls: i64,
}

/// Skill usage aggregate for a task conversation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct TaskSkillUsage {
    pub skill_name: String,
    pub total_calls: i64,
}

/// Conversation statistics derived from persisted task messages.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct TaskStatisticsResponse {
    pub task_id: String,
    pub agent_profile: AgentProfile,
    pub model: Option<String>,
    pub token_totals: TaskTokenTotals,
    pub message_token_usage: Vec<TaskMessageTokenUsage>,
    pub tool_calls: Vec<TaskToolCallStats>,
    pub skills: Vec<TaskSkillUsage>,
    /// Whether this Task has a tool-call record at all.
    ///
    /// An empty `tool_calls` from a Task older than this storage means "not
    /// recorded", not "made no calls" — the client must tell those apart.
    /// Defaults to `true` so older or pre-field responses aren't read as
    /// unrecorded.
    #[serde(default = "default_true")]
    pub tool_calls_available: bool,
}

fn default_true() -> bool {
    true
}

/// Tag as embedded in a task response (minimal: id + name only).
#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct TagResponse {
    pub tag_id: String,
    pub name: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct CreateTaskResponse {
    pub task_id: String,
    pub status: TaskStatus,
    pub task: TaskResponse,
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ListTasksResponse {
    pub items: Vec<TaskResponse>,
    pub pagination: PaginationResponse,
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct PaginationResponse {
    pub limit: i64,
    pub offset: i64,
    pub total: i64,
    pub has_more: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserialize_element_context() {
        let json = serde_json::json!({
            "type": "element",
            "referenceId": "ref-1",
            "data": {
                "componentId": "comp-1",
                "path": "src/App.tsx",
                "line": 10,
                "column": 5,
                "componentName": "App"
            }
        });

        let ctx: MessageContextInput = serde_json::from_value(json).expect("deserialize");
        match ctx {
            MessageContextInput::Element { reference_id, data } => {
                assert_eq!(reference_id, "ref-1");
                assert_eq!(data.component_id, "comp-1");
                assert_eq!(data.path, "src/App.tsx");
                assert_eq!(data.line, 10);
                assert_eq!(data.column, 5);
                assert_eq!(data.component_name, "App");
            }
            _ => panic!("Expected Element variant"),
        }
    }

    #[test]
    fn deserialize_preview_url_context() {
        let json = serde_json::json!({
            "type": "previewUrl",
            "referenceId": "ref-3",
            "data": {
                "path": "/dashboard",
                "url": "https://example.com/dashboard"
            }
        });

        let ctx: MessageContextInput = serde_json::from_value(json).expect("deserialize");
        match ctx {
            MessageContextInput::PreviewUrl { reference_id, data } => {
                assert_eq!(reference_id, "ref-3");
                assert_eq!(data.path, "/dashboard");
                assert_eq!(data.url.as_deref(), Some("https://example.com/dashboard"));
            }
            _ => panic!("Expected PreviewUrl variant"),
        }
    }

    #[test]
    fn deserialize_preview_url_context_without_url() {
        let json = serde_json::json!({
            "type": "previewUrl",
            "referenceId": "ref-4",
            "data": {
                "path": "/about"
            }
        });

        let ctx: MessageContextInput = serde_json::from_value(json).expect("deserialize");
        match ctx {
            MessageContextInput::PreviewUrl { data, .. } => {
                assert_eq!(data.path, "/about");
                assert!(data.url.is_none());
            }
            _ => panic!("Expected PreviewUrl variant"),
        }
    }

    #[test]
    fn deserialize_file_context() {
        let json = serde_json::json!({
            "type": "file",
            "referenceId": "upload-1",
            "data": {
                "filename": "report.pdf",
                "mimeType": "application/pdf",
                "size": 1234
            }
        });

        let ctx: MessageContextInput = serde_json::from_value(json).expect("deserialize");
        match ctx {
            MessageContextInput::File { reference_id, data } => {
                assert_eq!(reference_id, "upload-1");
                assert_eq!(data.filename, "report.pdf");
                assert_eq!(data.mime_type, "application/pdf");
                assert_eq!(data.size, 1234);
            }
            _ => panic!("Expected File variant"),
        }
    }

    #[test]
    fn deserialize_file_context_with_default_data() {
        let json = serde_json::json!({
            "type": "file",
            "referenceId": "upload-2"
        });

        let ctx: MessageContextInput = serde_json::from_value(json).expect("deserialize");
        match ctx {
            MessageContextInput::File { reference_id, data } => {
                assert_eq!(reference_id, "upload-2");
                assert_eq!(data.filename, "");
                assert_eq!(data.mime_type, "");
                assert_eq!(data.size, 0);
            }
            _ => panic!("Expected File variant"),
        }
    }

    #[test]
    fn deserialize_unknown_context_type_fails() {
        let json = serde_json::json!({
            "type": "unknown",
            "referenceId": "ref-5",
            "data": {}
        });

        let result = serde_json::from_value::<MessageContextInput>(json);
        assert!(result.is_err());
    }
}
