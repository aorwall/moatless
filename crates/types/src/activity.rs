//! Shared activity values and their read-side interpretation.

use chrono::{DateTime, Utc};
use serde_json::Value;

/// The closed set. A value outside it is a bug, not an extension point.
///
/// Grows only by a code change that fails to compile, which is why every read
/// narrows to known kinds in SQL (`dao::known_kinds`): a newer row is skipped,
/// not a decode failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityKind {
    ToolCall,
    Thinking,
    SandboxStatus,
    /// A Sandbox stall the run recovers from — a slow startup, blocked
    /// scheduling, an eviction. The severity between an ordinary status and a
    /// fatal error, and the one the T3 work log colours amber.
    SandboxWarning,
    SandboxError,
    /// The agent handed the conversation back to a person: an
    /// `AskUserQuestion`, or the synthetic approve/reject question in front of
    /// a proposed plan.
    UserInputRequested,
    /// That question answered — the row that closes the panel the one above
    /// opened.
    UserInputResolved,
    /// The plan the agent is working through, whole, as of this update.
    PlanUpdated,
    /// What the harness reported about its own context window.
    ContextWindowUpdated,
    /// The platform moved the Task to another agent, and why.
    AgentSwitched,
    /// The harness compacted its context; the payload's `summary` is what it
    /// kept.
    Compaction,
    /// An Artifact version published with `--inline`, shown in the thread as
    /// the page itself; the payload is an [`ArtifactShown`].
    ArtifactShown,
    /// The agent asked a person for a secret; the payload is a
    /// [`SecretRequested`].
    SecretRequested,
    /// That request answered; the payload is a [`SecretRequestAnswered`].
    SecretRequestAnswered,
    /// The agent is parked on a tool call a person has to approve; the payload
    /// is an [`ApprovalRequested`].
    ApprovalRequested,
    /// That call approved, declined or withdrawn; the payload is an
    /// [`ApprovalResolved`].
    ApprovalResolved,
    /// The agent asked for a Task in another Workspace; the payload is a
    /// [`TaskRequested`].
    TaskRequested,
    /// That request approved or declined; the payload is a
    /// [`TaskRequestAnswered`].
    TaskRequestAnswered,
    /// A requested Task's answer, waiting for a person to release it to the
    /// Task that asked; the payload is an [`AnswerHeld`].
    AnswerHeld,
    /// That answer released or withheld; the payload is an [`AnswerReleased`].
    AnswerReleased,
    /// The agent's predicted next message after a Turn, as `{text,
    /// turnNumber}`. Never shown in the timeline: the composer offers it.
    PromptSuggested,
    /// The agent asked to run an Action; the payload is an
    /// [`ActionRequested`].
    ActionRequested,
    /// That request approved, declined or expired; the payload is an
    /// [`ActionAnswered`].
    ActionAnswered,
    /// The approved run finished; the payload is a
    /// `moatless_tasks::action::events::ActionFinished`.
    ActionFinished,
}

// `ALL` is used by the SQL narrowing in `dao::known_kinds`, which a test
// asserts names every kind.
crate::string_enum_mapping!(
    ActivityKind {
        ToolCall => "tool_call",
        Thinking => "thinking",
        SandboxStatus => "sandbox_status",
        SandboxWarning => "sandbox_warning",
        SandboxError => "sandbox_error",
        UserInputRequested => "user_input_requested",
        UserInputResolved => "user_input_resolved",
        PlanUpdated => "plan_updated",
        ContextWindowUpdated => "context_window_updated",
        AgentSwitched => "agent_switched",
        Compaction => "compaction",
        ArtifactShown => "artifact_shown",
        SecretRequested => "secret_requested",
        SecretRequestAnswered => "secret_request_answered",
        ApprovalRequested => "approval_requested",
        ApprovalResolved => "approval_resolved",
        TaskRequested => "task_requested",
        TaskRequestAnswered => "task_request_answered",
        AnswerHeld => "answer_held",
        AnswerReleased => "answer_released",
        PromptSuggested => "prompt_suggested",
        ActionRequested => "action_requested",
        ActionAnswered => "action_answered",
        ActionFinished => "action_finished",
    }
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// arch-allow(floor-type-admission): Status is part of the shared `Activity`
/// and `ActivityView` contract.
pub enum ActivityStatus {
    InProgress,
    Completed,
    Failed,
}

impl ActivityStatus {
    /// How the column stores it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }

    /// How the T3 contract spells it. Two spellings because the column is this
    /// codebase's vocabulary and the payload is the client's — `projection.rs`
    /// has always written `inProgress` into the payload it sends.
    pub fn wire(self) -> &'static str {
        match self {
            Self::InProgress => "inProgress",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
}

/// One stored activity.
#[derive(Debug, Clone)]
pub struct Activity {
    pub activity_id: String,
    pub task_id: String,
    pub position: i64,
    /// Where this row sits inside its change. See
    /// [`ActivityRow::ordinal`](ActivityRow::ordinal).
    pub ordinal: i32,
    pub message_uuid: Option<String>,
    pub parent_uuid: Option<String>,
    pub kind: ActivityKind,
    pub status: ActivityStatus,
    pub tool_use_id: Option<String>,
    pub summary: String,
    pub payload: Value,
    /// What a settled call shows before it is expanded. `None` until the call
    /// comes back, and on every activity that is not a tool call.
    pub detail: Option<String>,
    pub is_error: bool,
    pub created_at: DateTime<Utc>,
}

impl Activity {
    /// The tool's input as the call carried it, or `Null` for an activity that
    /// is not a tool call.
    pub fn tool_input(&self) -> &Value {
        self.payload.get("input").unwrap_or(&Value::Null)
    }

    /// The result whole, or `None` while the call is still in progress.
    pub fn result(&self) -> Option<&Value> {
        self.payload.get("result")
    }

    /// The transport's structured view of the outcome, where it reported one.
    pub fn typed_result(&self) -> Option<&Value> {
        self.payload.get("typedResult")
    }

    /// Whether the call this activity records has come back.
    pub fn is_settled(&self) -> bool {
        self.status != ActivityStatus::InProgress
    }
}

/// The payload of an `ArtifactShown` activity and of the `artifact_shown` task
/// event it is projected from.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactShown {
    pub artifact_id: String,
    pub version: i32,
    pub title: String,
    /// The frame height in CSS pixels, which caps the height the page reports.
    pub height: i32,
}

/// The payload of a `SecretRequested` activity and of the `secret_requested`
/// task event it is projected from. Never holds the value.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretRequested {
    pub request_id: String,
    pub key: String,
    pub scope: crate::secret::SecretScope,
    pub kind: crate::secret::SecretKind,
    /// Set exactly when `scope` is `task`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifetime: Option<crate::secret::SecretLifetime>,
    pub label: String,
    pub reason: String,
    /// The user whose token asked: the only one who may answer a `user`
    /// request, since the Sandbox resolves user secrets for them.
    pub requested_by: String,
    /// The hosts a request made before task secrets suggested binding the
    /// secret to. No request names them now; an answer to one that did is
    /// refused, so its value never lands as a plain secret unseen.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<String>,
}

crate::string_enum!(
    /// How a person answered a [`SecretRequested`].
    SecretRequestOutcome {
        Saved => "saved",
        Declined => "declined",
    }
);

/// The payload of a `SecretRequestAnswered` activity and of its task event.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretRequestAnswered {
    pub request_id: String,
    pub outcome: SecretRequestOutcome,
    pub answered_by: String,
    pub answered_by_login: String,
}

crate::string_enum!(
    /// What an [`ApprovalRequested`] asks to do, as T3 Code's
    /// `ProviderRequestKind` names it.
    ApprovalKind {
        Command => "command",
        FileRead => "file-read",
        FileChange => "file-change",
        /// Any other tool call.
        Permission => "permission",
    }
);

crate::string_enum!(
    /// How an [`ApprovalRequested`] ended, as T3 Code's
    /// `ProviderApprovalDecision` names it.
    ApprovalDecision {
        Accept => "accept",
        /// Accept, and stop asking about calls like it for the session.
        AcceptForSession => "acceptForSession",
        Decline => "decline",
        /// Decline and stop the turn; also how a call the turn abandoned ends.
        Cancel => "cancel",
    }
);

/// The payload of an `ApprovalRequested` activity and of the
/// `approval_requested` agent event it is projected from.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRequested {
    /// The parked call's tool-use id, which the answer names.
    pub request_id: String,
    pub tool_name: String,
    pub kind: ApprovalKind,
    /// The call's input, as the harness gave it.
    pub input: serde_json::Value,
    /// What the call would do, in one line: a command, a path or a URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Why the harness asks, where it says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Whether [`ApprovalDecision::AcceptForSession`] can be honoured: the
    /// harness proposed a rule to remember.
    #[serde(default)]
    pub session_grant: bool,
}

/// The payload of an `ApprovalResolved` activity and of its agent event.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalResolved {
    pub request_id: String,
    pub decision: ApprovalDecision,
    /// What a person who declined told the agent instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback: Option<String>,
}

/// The payload of a `TaskRequested` activity and of its task event: the
/// Task's agent asks for a Task in a Workspace it may not create one in.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskRequested {
    pub request_id: String,
    /// The Workspace as the agent named it, an id or a name.
    pub workspace: String,
    /// The requested Task's first message.
    pub message: String,
    pub reason: String,
    pub requested_by: String,
}

crate::string_enum!(
    /// How a person answered a [`TaskRequested`].
    TaskRequestOutcome {
        Approved => "approved",
        Declined => "declined",
    }
);

/// The payload of a `TaskRequestAnswered` activity and of its task event.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskRequestAnswered {
    pub request_id: String,
    pub outcome: TaskRequestOutcome,
    pub answered_by: String,
    pub answered_by_login: String,
    /// The Task an approval created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
}

/// The payload of an `AnswerHeld` activity and of its task event, on the
/// requested Task. Never holds the answer: the thread already shows it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnswerHeld {
    pub answer_id: String,
    pub request_id: String,
    pub requester_task_id: String,
    pub turn_number: i32,
}

crate::string_enum!(
    /// What a person did with an [`AnswerHeld`].
    AnswerReleaseOutcome {
        Released => "released",
        Withheld => "withheld",
    }
);

/// The payload of an `AnswerReleased` activity and of its task event.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnswerReleased {
    pub answer_id: String,
    pub outcome: AnswerReleaseOutcome,
    pub decided_by: String,
    pub decided_by_login: String,
    /// The person also ended the request's link, so no more follow-ups come.
    #[serde(default)]
    pub link_ended: bool,
}

/// The payload of an `ActionRequested` activity and of its task event: the
/// Task's agent asks to run a declared Action with these inputs.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionRequested {
    pub request_id: String,
    /// The Action's `name` in Helm `actions.definitions`.
    pub action: String,
    pub title: String,
    /// The definition's `description`, which the approver reads.
    pub description: String,
    /// The schema-checked inputs, a JSON object.
    pub inputs: Value,
    /// The agent's own words: shown as agent text, passed to nothing.
    pub reason: String,
    pub requested_by: String,
    /// The group whose members may approve it.
    pub approver_group: String,
    /// The executor's answer to a dry run, when the Action asks for one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<Value>,
    /// The hash of `inputs` and `preview` an approval binds the run to.
    pub approval_hash: String,
    pub expires_at: DateTime<Utc>,
    /// Where else it may be answered; `None` when its Action posts nowhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slack: Option<ActionSlackPost>,
}

crate::string_enum!(
    /// Where an [`ActionRequested`] whose Action names `approvedBy.slack` was
    /// to be posted, decided from the requesting Task's Slack Bindings before
    /// the post is tried: a post that then fails changes nothing here.
    ActionSlackPost {
        /// As a reply in the Slack thread the Task is bound to.
        InThread => "in_thread",
        /// In the channel of the Task Room the Task is bound to.
        InChannel => "in_channel",
        /// The Task has no Slack thread in a channel the Action lists.
        NotPosted => "not_posted",
        /// The Task's Slack Bindings could not be read, so it was not posted.
        Unresolved => "unresolved",
    }
);

crate::string_enum!(
    /// How an [`ActionRequested`] was answered.
    ActionOutcome {
        Approved => "approved",
        Declined => "declined",
        /// Nobody answered before its `expiresAfter`.
        Expired => "expired",
    }
);

/// The payload of an `ActionAnswered` activity and of its task event.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionAnswered {
    pub request_id: String,
    pub outcome: ActionOutcome,
    /// `None` on an expiry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_by_login: Option<String>,
    /// The surface the answer came from, e.g. `task`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface: Option<String>,
}

/// The tool calls that hand the conversation back to a person. Keep in sync
/// with `message::dao::INTERACTIVE_TOOLS`, which is the same pair asked about
/// from the write side.
pub const QUESTION_TOOL: &str = "AskUserQuestion";
pub const PLAN_TOOL: &str = "ExitPlanMode";

/// The Claude CLI's plan tracker; [`crate::codex::CODEX_TOOL_TODO_LIST`] is
/// what the Codex transport's `turn/plan/updated` notification is normalised into.
pub const TODO_TOOL: &str = "TodoWrite";

/// The question in front of a proposed plan.
///
/// A plan parks the run on a call only an answer releases, so it is *asked*
/// rather than shown: the card renders the plan, this renders the two things a
/// person can do.
pub const PLAN_QUESTION: &str = "Approve this plan?";
pub const PLAN_APPROVE: &str = "Approve";
pub const PLAN_REJECT: &str = "Reject";

/// Which of the contract's closed set of tool shapes a Moatless tool call is.
///
/// Names how the client *renders* a call; guessing from a free-text tool name
/// is how a search tool ends up rendered as a file diff.
pub fn item_type(tool_name: &str) -> &'static str {
    match tool_name {
        "Bash" | "BashOutput" => "command_execution",
        "Edit" | "Write" | "NotebookEdit" => "file_change",
        _ => "dynamic_tool_call",
    }
}

/// A tool result's visible output.
///
/// `content` is a string for most tools, or a block list for structured output
/// — only the first text block of the latter is shown.
pub fn result_text(result: &Value) -> Option<&str> {
    if let Some(text) = result.as_str() {
        return Some(text);
    }
    result
        .as_array()?
        .iter()
        .find(|part| part.get("type").and_then(Value::as_str) == Some("text"))
        .and_then(|part| part.get("text").and_then(Value::as_str))
}

/// Canonical read-side meaning of one stored activity.
///
/// A client adapter translates this view into its own wire shape instead of
/// re-reading the storage payload rules locally.
pub struct ActivityView<'a> {
    activity: &'a Activity,
}

impl<'a> ActivityView<'a> {
    pub fn new(activity: &'a Activity) -> Self {
        Self { activity }
    }

    pub fn activity_id(&self) -> &str {
        &self.activity.activity_id
    }

    pub fn kind(&self) -> ActivityKind {
        self.activity.kind
    }

    pub fn status(&self) -> ActivityStatus {
        self.activity.status
    }

    pub fn summary(&self) -> &str {
        &self.activity.summary
    }

    pub fn tool_use_id(&self) -> Option<&str> {
        self.activity.tool_use_id.as_deref()
    }

    pub fn input(&self) -> &Value {
        self.activity.tool_input()
    }

    pub fn payload(&self) -> &Value {
        &self.activity.payload
    }

    pub fn result_text(&self) -> Option<&str> {
        self.activity.result().and_then(result_text)
    }

    pub fn typed_result(&self) -> Option<&Value> {
        self.activity.typed_result()
    }

    pub fn detail(&self) -> Option<&str> {
        self.activity.detail.as_deref()
    }

    pub fn is_error(&self) -> bool {
        self.activity.is_error
    }

    pub fn is_settled(&self) -> bool {
        self.activity.is_settled()
    }
}
