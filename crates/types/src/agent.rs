//! Agent harness vocabulary: the credential an agent session runs under, and
//! what its events say.
//!
//! The Codex `auth.json` an agent session runs with is an agent harness
//! credential, not a provider token a user signs in with, so its settings and
//! its credential-row discriminator live here rather than in `auth`.

#![cfg_attr(test, expect(clippy::unwrap_used, reason = "tests fail by panicking"))]

use serde::{Deserialize, Serialize};

/// Codex (OpenAI) device-code OAuth configuration.
///
/// Defaults reuse the Codex CLI's public `client_id`; override via env vars to
/// register a Moatless-owned OAuth client.
#[derive(Debug, Clone)]
pub struct CodexOAuthConfig {
    /// OAuth issuer base URL (default: `https://auth.openai.com`).
    pub issuer: String,
    /// OAuth `client_id` (default: Codex CLI's `app_EMoamEEZ73f0CkXaXp7hrann`).
    pub client_id: String,
    /// The refresh-token endpoint a stored Codex login is rotated against.
    pub refresh_url: String,
}

// ---------------------------------------------------------------------------
// CodexScope — which Codex credential row an operation addresses
// ---------------------------------------------------------------------------

/// Discriminator + identifier for a Codex `provider_tokens` row's scope.
///
/// Drives the SQL `WHERE` fragment, advisory-lock key, and per-row mutex key
/// that address that row; resolver precedence is `User > Global`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexScope {
    /// Per-user row: `(user_id = id, scope = 'user')`.
    User(String),
    /// Singleton global row: `(user_id IS NULL, scope = 'global')`.
    Global,
}

impl CodexScope {
    /// Convenience constructors.
    pub fn user(id: impl Into<String>) -> Self {
        Self::User(id.into())
    }

    /// Short human-readable label for log fields (`scope=user`,
    /// `scope=global`).
    pub fn display(&self) -> String {
        match self {
            Self::User(id) => format!("user:{id}"),
            Self::Global => "global".to_string(),
        }
    }

    /// Scope kind as the literal stored in `provider_tokens.scope`.
    pub fn scope_kind(&self) -> &'static str {
        match self {
            Self::User(_) => "user",
            Self::Global => "global",
        }
    }
}

impl std::fmt::Display for CodexScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.display())
    }
}

crate::string_enum!(
    /// Agent sub-types.
    AgentSubType [Hash] {
        Started => "started",
        Stopped => "stopped",
        Completed => "completed",
        Error => "error",
        PendingResponse => "pending_response",
        SessionInit => "session_init",
        Retrying => "retrying",
        Scheduled => "scheduled",
        /// Sandbox restarted mid-run and is replaying the previously interrupted
        /// turn via `--resume <session_id>`.
        RecoveryStarted => "recovery_started",
        /// Recovery attempts exhausted for an interrupted turn — the run has been
        /// abandoned and an Aborted Result row was inserted in its place.
        RecoveryExhausted => "recovery_exhausted",
        /// A session resume failed because the transcript is unavailable (e.g.
        /// stale session id after a pod restart); the agent fell back to a fresh
        /// session. Previous conversation context is lost. Warning, not an error.
        SessionContextLost => "session_context_lost",
        /// Liveness marker published (rate-limited) during a long-running tool call
        /// so the reaper's activity floor keeps advancing.
        ///
        /// Carries no conversation content; SSE-only, never persisted as a message.
        Activity => "activity",
        /// What the harness said about its own context window: how much of it the
        /// session occupies, and how large it is where the harness states one.
        ContextWindow => "context_window",
        /// Count of running `moat cmd` commands, published whenever it changes.
        ///
        /// Absolute, not a delta — the registry is in-memory, so a pod replacement
        /// would strand a decrement. Says nothing about the agent; see
        /// [`crate::event::agent_working`].
        CommandsChanged => "commands_changed",
        /// A trajectory recorder stopped, so the rest of that harness session
        /// is missing from the Trajectory. The Turn goes on.
        RecordingStopped => "recording_stopped",
        /// The commands the harness offers a Session, as `{harness,
        /// commands: [{name, description, argumentHint}]}`. Published when a
        /// process starts with a list unlike the last one this pod published.
        SlashCommands => "slash_commands",
        /// The agent is parked on a tool call a person has to approve; the
        /// payload is an [`crate::activity::ApprovalRequested`].
        ApprovalRequested => "approval_requested",
        /// That call approved, declined or withdrawn; the payload is an
        /// [`crate::activity::ApprovalResolved`].
        ApprovalResolved => "approval_resolved",
        /// The agent's prediction of the next message a person sends, as
        /// `{text}`, published after the run it follows has finished.
        PromptSuggestion => "prompt_suggestion",
    }
);

impl AgentSubType {
    /// Whether this sub-type represents an error condition.
    pub fn is_error(&self) -> bool {
        matches!(self, Self::Error | Self::RecoveryExhausted)
    }
}

/// Agent event payload — typed shape for `EventType::Agent` events.
///
/// Pass-through from the sandbox; primarily for OpenAPI schema generation,
/// since the backend forwards raw `serde_json::Value` payloads at runtime.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct AgentEventPayload {
    /// The message role type: "assistant", "user", etc.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(rename = "type")]
    pub message_type: Option<String>,
    /// For "completed" subtype: the SDK result.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<Object>))]
    pub result: Option<serde_json::Value>,
    /// For "`pending_response`" subtype: the tool being invoked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<Object>))]
    pub tool_input: Option<serde_json::Value>,
    /// Context window usage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<i64>,
    /// Cumulative cost in USD.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_cost: Option<f64>,
    /// The agent session ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_session_id: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_kind_matches_db_literal() {
        assert_eq!(CodexScope::user("a").scope_kind(), "user");
        assert_eq!(CodexScope::Global.scope_kind(), "global");
    }

    #[test]
    fn display_is_compact() {
        assert_eq!(CodexScope::user("a").display(), "user:a");
        assert_eq!(CodexScope::Global.display(), "global");
    }

    #[test]
    fn agent_sub_type_serializes() {
        assert_eq!(
            serde_json::to_string(&AgentSubType::PendingResponse).unwrap(),
            "\"pending_response\""
        );
    }

    #[test]
    fn agent_sub_type_session_context_lost_round_trips() {
        assert_eq!(
            AgentSubType::SessionContextLost.as_str(),
            "session_context_lost"
        );
        assert_eq!(
            serde_json::to_string(&AgentSubType::SessionContextLost).unwrap(),
            "\"session_context_lost\""
        );
        assert_eq!(
            AgentSubType::try_from("session_context_lost"),
            Ok(AgentSubType::SessionContextLost)
        );
        // A warning, not an error: the agent continues with a fresh session.
        assert!(!AgentSubType::SessionContextLost.is_error());
    }

    #[test]
    fn agent_sub_type_activity_round_trips() {
        assert_eq!(AgentSubType::Activity.as_str(), "activity");
        assert_eq!(
            serde_json::to_string(&AgentSubType::Activity).unwrap(),
            "\"activity\""
        );
        assert_eq!(
            AgentSubType::try_from("activity"),
            Ok(AgentSubType::Activity)
        );
        assert!(!AgentSubType::Activity.is_error());
    }

    #[test]
    fn agent_sub_type_try_from() {
        assert_eq!(
            AgentSubType::try_from("completed"),
            Ok(AgentSubType::Completed)
        );
        assert_eq!(
            AgentSubType::try_from("session_init"),
            Ok(AgentSubType::SessionInit)
        );
        assert!(AgentSubType::try_from("bogus").is_err());
    }

    #[test]
    fn agent_profile_wire_form_is_its_column_value() {
        for &profile in AgentProfile::ALL {
            let wire = serde_json::to_string(&profile).unwrap();
            assert_eq!(wire, format!("\"{}\"", profile.as_str()));
            assert_eq!(AgentProfile::parse(profile.as_str()), Some(profile));
        }
        assert!(AgentProfile::try_from("claude-kode").is_err());
    }
}

/// Declares a fieldless enum with an `ALL` constant listing every variant in
/// declaration order, built from the same variant list so none can be left out.
macro_rules! enum_with_all {
    (
        $(#[$meta:meta])*
        $vis:vis enum $name:ident {
            $($(#[$variant_meta:meta])* $variant:ident,)*
        }
    ) => {
        $(#[$meta])*
        $vis enum $name {
            $($(#[$variant_meta])* $variant,)*
        }

        impl $name {
            /// Every variant, in declaration order.
            pub const ALL: &'static [Self] = &[$(Self::$variant),*];
        }
    };
}

enum_with_all! {
    /// The executable family that runs an Agent. The only harness type.
    ///
    /// Declaration order is the order T3 lists their providers.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
    #[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
    #[serde(rename_all = "kebab-case")]
    pub enum Harness {
        ClaudeCode,
        Codex,
        /// Pi over the JSONL RPC transport.
        Pi,
        /// mini-swe-agent over the Python JSONL bridge.
        MiniSwe,
        /// An Agent Client Protocol agent over JSON-RPC on stdio.
        Acp,
    }
}

/// Claude CLI environment defaults for a sandbox run.
///
/// A floor, not a setting: the sandbox applies each only where the key is
/// unset, so a task-resolved credential-channel value wins; kept out of
/// `settings.json`, whose `env` block would outrank it.
pub const CLAUDE_ENV_DEFAULTS: &[(&str, &str)] = &[
    ("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "300000"),
    ("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1"),
    (
        "CLAUDE_CODE_SUBAGENT_MODEL",
        crate::model::ClaudeModel::Sonnet.api_id(),
    ),
    // Stops the CLI's direct calls to api.anthropic.com (policy limits,
    // settings, event logging), which no egress zone allows. It does not stop
    // WebFetch's preflight: see `write_claude_code_settings`.
    ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
    // No telemetry leaves the pod. The first two also stop feature-flag
    // fetching, which holds every flag at its code default.
    ("DISABLE_TELEMETRY", "1"),
    ("DO_NOT_TRACK", "1"),
    ("DISABLE_ERROR_REPORTING", "1"),
    ("CLAUDE_CODE_DISABLE_TERMINAL_TITLE", "1"),
    ("DISABLE_AUTOUPDATER", "1"),
    ("CLAUDE_CODE_AUTO_CONNECT_IDE", "false"),
    ("CLAUDE_CODE_IDE_SKIP_AUTO_INSTALL", "1"),
    ("CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL", "1"),
    // Tools and commands this runtime cannot reach, or that the `moat` CLI
    // already covers, kept out of the agent's context.
    ("CLAUDE_CODE_DISABLE_ADVISOR_TOOL", "1"),
    ("CLAUDE_CODE_DISABLE_AGENT_VIEW", "1"),
    ("CLAUDE_CODE_DISABLE_ARTIFACT", "1"),
    ("CLAUDE_CODE_DISABLE_FEEDBACK_SURVEY", "1"),
    ("DISABLE_COST_WARNINGS", "1"),
    ("DISABLE_DOCTOR_COMMAND", "1"),
    ("DISABLE_EXTRA_USAGE_COMMAND", "1"),
    ("DISABLE_FEEDBACK_COMMAND", "1"),
    ("DISABLE_INSTALL_GITHUB_APP_COMMAND", "1"),
    ("DISABLE_LOGIN_COMMAND", "1"),
    ("DISABLE_LOGOUT_COMMAND", "1"),
    ("DISABLE_UPGRADE_COMMAND", "1"),
];

/// The vendors a Pi model id may name, as `vendor/model`.
///
/// The backend's model gateway reaches each through the deployment's hub or the
/// task's own API key; `openai-codex/…` and the like are refused rather than
/// run against a subscription login.
pub const PI_VENDORS: &[&str] = &["anthropic", "openai", "openrouter"];

/// The vendors a mini-swe-agent model id may name, as `vendor/model`: the two
/// whose wire protocol its bridge speaks.
pub const MINI_SWE_VENDORS: &[&str] = &["anthropic", "openai"];

/// A `vendor/model` id split into its vendor and the model name the gateway is
/// sent, or `None` for a vendor outside `vendors` or an empty name.
///
/// The name keeps any further `/`: an `openrouter` id is itself `maker/model`.
pub fn split_vendored_model<'a>(vendors: &[&str], model: &'a str) -> Option<(&'a str, &'a str)> {
    model
        .split_once('/')
        .filter(|(vendor, name)| vendors.contains(vendor) && !name.is_empty())
}

/// [`split_vendored_model`] over [`PI_VENDORS`].
pub fn split_pi_model(model: &str) -> Option<(&str, &str)> {
    split_vendored_model(PI_VENDORS, model)
}

impl Harness {
    /// The wire and column value for this harness.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Pi => "pi",
            Self::MiniSwe => "mini-swe",
            Self::Acp => "acp",
        }
    }

    /// Whether the CLI resumes its last session without being given an id, as
    /// Claude Code's `--continue` does.
    pub fn resumes_last_session(self) -> bool {
        match self {
            Self::ClaudeCode => true,
            Self::Codex | Self::Pi | Self::MiniSwe | Self::Acp => false,
        }
    }

    /// Whether a session stopped mid-turn can be resumed by its id: the CLI
    /// repairs the orphaned tool calls a stop leaves when it loads the session.
    pub fn resumes_a_stopped_session(self) -> bool {
        match self {
            Self::Pi | Self::MiniSwe | Self::Acp => true,
            Self::ClaudeCode | Self::Codex => false,
        }
    }

    /// Parse a wire or column value; `None` for anything else.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "claude-code" => Some(Self::ClaudeCode),
            "codex" => Some(Self::Codex),
            "pi" => Some(Self::Pi),
            "mini-swe" => Some(Self::MiniSwe),
            "acp" => Some(Self::Acp),
            _ => None,
        }
    }
}

impl std::fmt::Display for Harness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

enum_with_all! {
    /// A catalog entry: a harness plus transport, default model and credentials (e.g. "claude-code-cli").
    /// Declaration order is the catalog's display order.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
    #[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
    #[serde(rename_all = "kebab-case")]
    pub enum AgentProfile {
        /// Also reads [`CLAUDE_CODE_TUI_ID`].
        #[serde(alias = "claude-code-tui")]
        ClaudeCode,
        /// Claude Code over the subprocess/NDJSON transport.
        ClaudeCodeCli,
        /// Claude Code pinned to the `fable` model.
        ClaudeCodeFable,
        Codex,
        /// Pi over the JSONL RPC transport.
        Pi,
        /// mini-swe-agent over the Python JSONL bridge.
        MiniSwe,
        /// Google's Antigravity CLI (`agy`) over the ACP harness.
        Antigravity,
    }
}

/// The id of the removed terminal profile, read as [`AgentProfile::ClaudeCode`]
/// and never written. `LOOP.md` files, event history and older `moat` CLIs still
/// name it.
const CLAUDE_CODE_TUI_ID: &str = "claude-code-tui";

impl AgentProfile {
    /// The wire and column value, e.g. `claude-code-cli`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::ClaudeCodeCli => "claude-code-cli",
            Self::ClaudeCodeFable => "claude-code-fable",
            Self::Codex => "codex",
            Self::Pi => "pi",
            Self::MiniSwe => "mini-swe",
            Self::Antigravity => "antigravity",
        }
    }

    /// Parse a wire or column value, [`CLAUDE_CODE_TUI_ID`] included; `None`
    /// for anything else.
    pub fn parse(value: &str) -> Option<Self> {
        if value == CLAUDE_CODE_TUI_ID {
            return Some(Self::ClaudeCode);
        }
        Self::ALL.iter().copied().find(|p| p.as_str() == value)
    }

    /// The harness this profile runs on.
    pub fn harness(self) -> Harness {
        match self {
            Self::ClaudeCode | Self::ClaudeCodeCli | Self::ClaudeCodeFable => Harness::ClaudeCode,
            Self::Codex => Harness::Codex,
            Self::Pi => Harness::Pi,
            Self::MiniSwe => Harness::MiniSwe,
            Self::Antigravity => Harness::Acp,
        }
    }

    /// The [`RuntimeMode`]s this profile can run a turn in. Only a transport
    /// that hands each permission check to the sandbox can ask a person, so
    /// every other profile runs in [`RuntimeMode::FullAccess`] alone.
    pub fn supported_runtime_modes(self) -> &'static [RuntimeMode] {
        match self {
            Self::ClaudeCode | Self::ClaudeCodeCli | Self::ClaudeCodeFable => RuntimeMode::ALL,
            Self::Codex | Self::Pi | Self::MiniSwe | Self::Antigravity => {
                &[RuntimeMode::FullAccess]
            }
        }
    }

    /// `stored` where this profile supports it, [`RuntimeMode::FullAccess`]
    /// otherwise.
    pub fn runtime_mode(self, stored: Option<RuntimeMode>) -> RuntimeMode {
        stored
            .filter(|mode| self.supported_runtime_modes().contains(mode))
            .unwrap_or_default()
    }
}

impl std::fmt::Display for AgentProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for AgentProfile {
    type Err = String;

    /// The `Err` names the valid options, so a caller can surface it verbatim.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value).ok_or_else(|| {
            let options = Self::ALL
                .iter()
                .map(|p| p.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            format!("unknown agentProfile `{value}`. Available options: {options}")
        })
    }
}

impl TryFrom<String> for AgentProfile {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl TryFrom<&str> for AgentProfile {
    type Error = String;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        value.parse()
    }
}

/// Agent mode identifier (open-ended, e.g. "plan", "code").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(transparent)]
pub struct AgentMode(pub String);

impl AgentMode {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for AgentMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<String> for AgentMode {
    fn from(value: String) -> Self {
        Self(value)
    }
}

crate::string_enum!(
    /// How long Anthropic keeps a Claude Code session's prompt cache warm
    /// between requests. A 1-hour write costs 2× base input against 1.25× for
    /// 5 minutes; reads cost the same.
    ///
    /// arch-allow(floor-type-admission): consumers reach it only through
    /// `AgentProperties`, which is admitted.
    PromptCacheTtl {
        FiveMinutes => "5m",
        OneHour => "1h",
    }
);

crate::string_enum!(
    /// What an agent may do without asking a person first. The values are T3
    /// Code's `RuntimeMode` names.
    RuntimeMode [Hash, Default] {
        /// Every tool call runs unasked.
        #[default]
        FullAccess => "full-access",
        /// File edits run unasked; any other gated call asks.
        AutoAcceptEdits => "auto-accept-edits",
        /// Every call the harness gates asks.
        ApprovalRequired => "approval-required",
    }
);

/// Harness settings a Loop gives every Task it spawns, and a Task gives every
/// agent session it runs. A property a harness does not read is ignored by it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct AgentProperties {
    /// Claude Code's main-conversation prompt cache TTL. `None` keeps the CLI's
    /// own choice, which is 5 minutes behind the model gateway.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_ttl: Option<PromptCacheTtl>,
    /// What the agent may do unasked. `None` is [`RuntimeMode::FullAccess`];
    /// a profile outside [`AgentProfile::supported_runtime_modes`] ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_mode: Option<RuntimeMode>,
}

impl AgentProperties {
    /// The agent environment these properties set, as `(name, value)` pairs.
    pub fn agent_env(&self) -> Vec<(&'static str, &'static str)> {
        let mut env = Vec::new();
        if let Some(ttl) = self.prompt_cache_ttl {
            env.push(("CLAUDE_CODE_PROMPT_CACHE_TTL", ttl.as_str()));
        }
        env
    }
}

#[cfg(test)]
mod agent_properties_tests {
    use super::{AgentProfile, AgentProperties, PromptCacheTtl, RuntimeMode};

    #[test]
    fn prompt_cache_ttl_reads_the_values_the_claude_cli_accepts() {
        let props: AgentProperties = serde_json::from_str(r#"{"promptCacheTtl":"1h"}"#).unwrap();
        assert_eq!(props.prompt_cache_ttl, Some(PromptCacheTtl::OneHour));
        assert_eq!(props.agent_env(), [("CLAUDE_CODE_PROMPT_CACHE_TTL", "1h")]);
        assert!(serde_json::from_str::<AgentProperties>(r#"{"promptCacheTtl":"2h"}"#).is_err());
    }

    #[test]
    fn runtime_mode_reads_t3_names_and_sets_no_env() {
        let props: AgentProperties =
            serde_json::from_str(r#"{"runtimeMode":"approval-required"}"#).unwrap();
        assert_eq!(props.runtime_mode, Some(RuntimeMode::ApprovalRequired));
        assert!(props.agent_env().is_empty());
        assert!(serde_json::from_str::<AgentProperties>(r#"{"runtimeMode":"auto"}"#).is_err());
    }

    #[test]
    fn the_removed_tui_profile_reads_as_claude_code_and_is_never_written() {
        assert_eq!(
            AgentProfile::parse("claude-code-tui"),
            Some(AgentProfile::ClaudeCode)
        );
        assert_eq!("claude-code-tui".parse(), Ok(AgentProfile::ClaudeCode));
        let read: AgentProfile = serde_json::from_str(r#""claude-code-tui""#).unwrap();
        assert_eq!(serde_json::to_string(&read).unwrap(), r#""claude-code""#);
        assert!(
            AgentProfile::ALL
                .iter()
                .all(|p| p.as_str() != "claude-code-tui")
        );
    }

    #[test]
    fn only_a_profile_whose_transport_asks_offers_more_than_full_access() {
        assert_eq!(
            AgentProfile::ClaudeCode.supported_runtime_modes(),
            RuntimeMode::ALL
        );
        assert_eq!(
            AgentProfile::Codex.supported_runtime_modes(),
            [RuntimeMode::FullAccess]
        );
    }

    #[test]
    fn empty_properties_set_no_env_and_serialize_to_an_empty_object() {
        let props = AgentProperties::default();
        assert!(props.agent_env().is_empty());
        assert_eq!(serde_json::to_string(&props).unwrap(), "{}");
        assert_eq!(
            serde_json::from_str::<AgentProperties>("{}").unwrap(),
            props
        );
    }
}
