//! Loop domain types — the parsed shape of a `LOOP.md` file.

use serde::Deserialize;

/// A LOOP.md `sourceMatcher`: one matcher, or a list of them.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum SourceMatcher {
    One(String),
    Many(Vec<String>),
}

/// YAML frontmatter of a `LOOP.md` (camelCase keys); field names mirror the
/// authoring surface documented for `.moatless/loops/<name>/LOOP.md`.
///
/// `on` and `name` are required; everything else defaults during sync, and
/// unknown keys are ignored so the format can grow without breaking older
/// backends.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoopFrontmatter {
    /// Event source: `pull_request` (or its alias `github_pr`), `schedule`,
    /// `slack`, or `linear`.
    pub on: String,
    /// Human-readable name (`loops.name`). Required — the directory name is the
    /// reconciliation key, not a name anybody chose.
    pub name: String,
    /// Name of the Workspace the spawned tasks run in, resolved among the
    /// Workspaces this repository is placed in. See
    /// [`moatless_types::loops::LoopContext::workspace_id`].
    #[serde(default)]
    pub workspace: Option<String>,
    /// Agent profile (`loop_configs.agent_profile`, default `claude-code`).
    /// `agentType` is its deprecated name, still accepted because LOOP.md
    /// files live in user repositories no migration reaches.
    #[serde(default, alias = "agentType")]
    pub agent_profile: Option<String>,
    /// Model the spawned tasks run on (`loop_configs.model`). `None` keeps the
    /// platform default the sandbox resolves for `agent_profile`.
    #[serde(default)]
    pub model: Option<String>,
    /// Routing mode (`loop_configs.routing_mode`, default `by_subject`).
    #[serde(default)]
    pub routing_mode: Option<String>,
    /// Tag names resolved to ids for `loop_configs.tag_ids`.
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    /// Skill names every task this Loop spawns activates on each fresh agent
    /// session (`loop_configs.skills`). Stored verbatim — a skill resolves on
    /// the pod that runs the task, so there is nothing to look up here.
    #[serde(default)]
    pub skills: Option<Vec<String>>,
    /// Memory the spawned tasks' system prompts index
    /// (`loop_configs.memory_preload`).
    #[serde(default)]
    pub memory: Option<LoopMemory>,
    /// The Access policy every Task the Loop opens meets: a name under Helm's
    /// `accessPolicies.policies`.
    #[serde(default)]
    pub policy: Option<String>,
    /// Legacy Git field, reported and ignored: the run-as user comes from the
    /// Helm `loops` list.
    #[serde(default)]
    pub run_as_user_id: Option<String>,
    /// Override the adapter-event `source_matcher` (default `owner/repo`).
    /// Only `on: slack` accepts a list, one channel id per entry.
    #[serde(default)]
    pub source_matcher: Option<SourceMatcher>,
    /// Slack workspace/team id for resolving the adapter connection (`on:
    /// slack`). For `on: linear`, the Linear **workspace/organization id**,
    /// used to resolve the connection when more than one is installed; omit
    /// when there's exactly one.
    #[serde(default)]
    pub team_id: Option<String>,
    /// `on: linear` only — Linear workflow state NAMES whose ENTRY spawns a
    /// task (e.g. `["Ready"]`). Maps to `adapter_config.trigger_states`.
    #[serde(default)]
    pub trigger_states: Option<Vec<String>>,
    /// `on: linear` only — Linear project UUIDs to restrict task creation to.
    /// Maps to `adapter_config.project_ids`. Empty/absent = any project.
    #[serde(default)]
    pub project_ids: Option<Vec<String>>,
    /// `on: linear` only — issue must carry every label here to spawn a task.
    /// Maps to `adapter_config.require_labels`.
    #[serde(default)]
    pub require_labels: Option<Vec<String>>,
    /// `on: linear` only — workflow-state NAME to move the issue into when a
    /// task is created (e.g. `"In Progress"`). Maps to
    /// `adapter_config.start_state`.
    #[serde(default)]
    pub start_state: Option<String>,
    /// `on: linear` only — whether an `Issue.update` into a `trigger_states`
    /// value spawns a task (`adapter_config.create_on_status_entry`). `None`
    /// keeps default-on; `false` makes a mention-mode loop where only
    /// `@mention`/assignment spawns tasks.
    #[serde(default)]
    pub create_on_status_entry: Option<bool>,
    /// Whether a message sent straight to a task this Loop spawned from a
    /// subscription may reach the agent (`subscriptions.allow_direct_send`).
    /// Default `false`.
    #[serde(default)]
    pub allow_direct_send: bool,
    /// Whether a task this Loop opened closes when its pull request or issue
    /// does (`subscriptions.close_task_on_close`). `None` is on.
    #[serde(default)]
    pub close_task_on_close: Option<bool>,
    /// Adapter-event filter JSON (default `[]`).
    #[serde(default)]
    pub event_filter: Option<serde_json::Value>,
    /// Adapter-specific config JSON stored on the subscription.
    #[serde(default)]
    pub adapter_config: Option<serde_json::Value>,
    /// Legacy Git field, reported and ignored: activation comes from the Helm
    /// `loops` list.
    #[serde(default)]
    pub active: Option<bool>,
    /// Days from settling to auto-closing (`loop_configs.close_after_settled_days`).
    /// `None` inherits the platform default (`TASK_CLOSE_AFTER_SETTLED_DAYS`).
    #[serde(default, alias = "inactiveTtlDays")]
    pub close_after_settled_days: Option<i32>,
    /// Idle hours before auto-settling (`loop_configs.settle_after_hours`).
    /// `None` uses the Loop default of 1.
    #[serde(default)]
    pub settle_after_hours: Option<i32>,
    /// Stop the loop's sandbox as soon as the agent run finishes, rather than
    /// holding the pod for the idle TTL
    /// ([`moatless_types::loops::LoopContext::stop_when_done`]).
    ///
    /// `node_selector` has no Git field beside this one: commit access would
    /// otherwise move a repository's loops onto dedicated capacity.
    #[serde(default)]
    pub stop_when_done: Option<bool>,
    /// Seconds inbound Adapter events for this loop's bindings are held so
    /// those arriving together reach the task as one message
    /// ([`moatless_types::loops::SubscriptionMatch::message_buffer_seconds`]).
    /// `None` inherits the deployment default for the adapter kind; `0` turns
    /// buffering off.
    #[serde(default)]
    pub message_buffer_seconds: Option<i32>,
    /// A JSON Schema, written as YAML, that every turn this Loop starts must
    /// return a checked value for
    /// ([`moatless_types::loops::SubscriptionMatch::output_schema`]).
    #[serde(default)]
    pub output_schema: Option<serde_json::Value>,
    /// The Task Room every task this Loop spawns gets
    /// ([`moatless_types::loops::RoomSpec`]).
    #[serde(default)]
    pub room: Option<moatless_types::loops::RoomSpec>,
    /// See [`crate::loops::models::NewLoopConfig::fallback_to_other_agent`].
    /// `None` is on.
    #[serde(default)]
    pub fallback_to_other_agent: Option<bool>,
    /// Harness settings the spawned tasks run with
    /// (`loop_configs.agent_properties`), such as `promptCacheTtl: 1h`. A
    /// value the type does not name fails the whole frontmatter.
    #[serde(default)]
    pub agent_properties: Option<moatless_types::agent::AgentProperties>,
    /// Schedule settings — only meaningful when `on: schedule`.
    #[serde(default)]
    pub schedule: Option<LoopSchedule>,
}

/// `memory` block of a loop's frontmatter.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoopMemory {
    /// Keys, or `prefix*` patterns, whose one-line summaries each spawned
    /// task's system prompt lists; see [`moatless_types::memory::preload_scope`]
    /// for the `@workspace:` and `@repository:` forms.
    #[serde(default)]
    pub preload: Vec<String>,
}

/// Schedule block of a `schedule` loop's frontmatter.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoopSchedule {
    /// 7-field cron expression (sec min hour dom mon dow year).
    #[serde(default)]
    pub cron: Option<String>,
    /// IANA timezone (default `UTC`).
    #[serde(default)]
    pub timezone: Option<String>,
    /// Kickoff message template (default: "Run the `<loop-name>` loop.").
    #[serde(default)]
    pub message: Option<String>,
}

/// A parsed `LOOP.md`: the directory name (stable upsert key), its parsed
/// frontmatter, and the markdown body (used as the agent's
/// `append_system_prompt`).
///
/// The directory name identifies the Loop across syncs; the displayed name,
/// `frontmatter.name`, may change freely.
#[derive(Debug, Clone)]
pub struct ParsedLoop {
    pub dir_name: String,
    pub frontmatter: LoopFrontmatter,
    pub prompt_body: String,
}
