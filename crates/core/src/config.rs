//! Configuration module for the Moatless backend service.
//!
//! Loads configuration from environment variables with sensible defaults.
//! Config is grouped into logical sub-structs for readability and to enable
//! passing only relevant config to subsystems.

use moatless_workspace_types::instructions::{
    INSTRUCTIONS_MAX_BYTES_ENV, clamp_instructions_max_bytes,
};
use std::collections::BTreeMap;
use std::env;

use crate::declared_connections::DeclaredConnections;
use crate::env_reader::EnvReader;
use crate::token_keys::TokenKeys;
use moatless_types::adapter::{LinearConfig, MessageBufferConfig};
use moatless_types::agent::CodexOAuthConfig;
use moatless_types::auth::{AllowedOrigin, AuthConfig, AuthProvider, GitHubAppConfig, OidcConfig};
use moatless_types::model::CodexModel;
use moatless_types::sandbox::{MAX_TOKEN_KEYS, SandboxProviderType};
use moatless_types::secret::SecretsConfig;
use moatless_types::ui_rpc::T3UiRpcConfig;
use moatless_types::user::DeclaredUser;
use moatless_workspace_types::workspace::ResourceCeiling;

use crate::feature_flags::FeatureFlags;

pub use crate::agent_fallback_order::AgentFallbackOrder;
pub use crate::completion_config::CompletionConfig;
use crate::github_pr_config::parse_github_sender_gate;
pub use crate::github_pr_config::{GithubPrConfig, GithubSenderGate};
pub use crate::http_config::HttpConfig;
pub use crate::model_gateway_config::ModelGatewayConfig;
pub use crate::s3_config::S3Config;
pub use crate::sandbox_config::{KubernetesComputeMode, SandboxConfig, SandboxToleration};
pub use crate::slack_config::SlackConfig;

pub use crate::decision_config::{
    DEFAULT_JEV_MODEL, DecisionConfig, DecisionProviderConfig, JevConfig,
};

/// Codex model a turn runs when neither its message nor its task names one,
/// unless env `DEFAULT_CODEX_MODEL` overrides it.
pub const DEFAULT_CODEX_MODEL: &str = CodexModel::Gpt63Astra.id();

/// Default GitHub REST API base URL.
pub const DEFAULT_GITHUB_API_BASE: &str = "https://api.github.com";

fn github_api_base_from_env() -> String {
    env_opt("GITHUB_API_BASE_URL")
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_GITHUB_API_BASE.to_string())
}

/// Minimum length accepted for an operator-supplied `ADMIN_PASSWORD`.
pub const MIN_ADMIN_PASSWORD_LEN: usize = 12;

/// Minimum length accepted for `SESSION_JWT_SECRET`.
pub const MIN_SESSION_JWT_SECRET_LEN: usize = 32;

/// The `SESSION_JWT_SECRET` placeholders `.env.example` ships, which anyone can
/// sign an administrator's ticket with.
const PUBLISHED_SESSION_JWT_SECRETS: &[&str] = &["your_random_32_character_secret_here"];

fn oidc_config_from_env(env: &EnvReader) -> Option<OidcConfig> {
    let issuer = env_opt("OIDC_ISSUER")?;
    Some(OidcConfig {
        provider_id: env_str("OIDC_PROVIDER_ID", "company"),
        name: env_str("OIDC_NAME", "Company SSO"),
        issuer,
        client_id: env_opt("OIDC_CLIENT_ID").unwrap_or_default(),
        client_secret: env_opt("OIDC_CLIENT_SECRET").unwrap_or_default(),
        callback_url: env_opt("OIDC_CALLBACK_URL").unwrap_or_default(),
        auto_provision: env.flag("OIDC_AUTO_PROVISION", true),
        auto_link_verified_email: env.flag("OIDC_AUTO_LINK_VERIFIED_EMAIL", true),
        allowed_domains: env_opt("OIDC_ALLOWED_DOMAINS").map_or_default(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|domain| !domain.is_empty())
                .map(str::to_ascii_lowercase)
                .collect()
        }),
    })
}

/// One entry of `K8S_SANDBOX_EXTRA_ENV`.
#[derive(serde::Deserialize)]
struct ExtraEnv {
    name: String,
    value: String,
}

/// Read an environment variable as `Option<String>`.
fn env_opt(key: &str) -> Option<String> {
    env::var(key).ok()
}

/// Read a blank value as unset, which is how Compose passes an unset variable.
fn non_blank(raw: Option<String>) -> Option<String> {
    raw.filter(|value| !value.trim().is_empty())
}

/// Read a comma-separated environment variable, dropping blank entries.
fn env_csv(key: &str) -> Vec<String> {
    env_opt(key).map_or_default(|s| {
        s.split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(String::from)
            .collect()
    })
}

/// Read an environment variable with a string default.
/// Env `K8S_COMPUTE_MODE`: `standard` (default) or `fargate`.
fn compute_mode_from_env() -> Result<KubernetesComputeMode, ConfigError> {
    match env_str("K8S_COMPUTE_MODE", "standard")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "standard" => Ok(KubernetesComputeMode::Standard),
        "fargate" => Ok(KubernetesComputeMode::Fargate),
        value => Err(ConfigError::Invalid(format!(
            "unknown K8S_COMPUTE_MODE '{value}'; expected standard or fargate"
        ))),
    }
}

fn env_str(key: &str, default: &str) -> String {
    env::var(key).unwrap_or_else(|_| default.to_string())
}

/// OpenAI's Codex refresh-token endpoint.
pub const CODEX_REFRESH_URL_DEFAULT: &str = "https://auth.openai.com/oauth/token";

/// `CODEX_REFRESH_TOKEN_URL_OVERRIDE` (a local mock), else the default.
pub fn codex_refresh_url_from_env() -> String {
    env_str(
        "CODEX_REFRESH_TOKEN_URL_OVERRIDE",
        CODEX_REFRESH_URL_DEFAULT,
    )
}

/// Origins the CSRF check trusts beyond `FRONTEND_URL`, from
/// `CSRF_TRUSTED_ORIGINS`.
///
/// Never default this from `T3_UI_RPC_ALLOWED_ORIGINS`: it carries wildcard
/// preview origins serving agent-authored code, which under a shared
/// `COOKIE_DOMAIN` could drive cookie-authenticated writes.
fn csrf_trusted_origins(lookup: impl Fn(&str) -> Option<String>) -> Vec<AllowedOrigin> {
    moatless_types::auth::parse_allowed_origins(&lookup("CSRF_TRUSTED_ORIGINS").unwrap_or_default())
}

/// One Plugin the deployment declares, from `PLUGIN_REPOSITORIES_JSON`.
///
/// Registration only: which skills anybody gets is `workspaceDefaults.skills`,
/// a Workspace's `skills` and a person's `skills`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeclaredPlugin {
    pub name: String,
    pub git_url: String,
    /// The provider `git_url` is read through; GitHub when unsaid.
    #[serde(default = "plugin_provider_default")]
    pub provider: moatless_types::source_control::SourceControlProviderKind,
}

/// Every plugin declared before plugins named a provider was a GitHub one.
pub fn plugin_provider_default() -> moatless_types::source_control::SourceControlProviderKind {
    moatless_types::source_control::SourceControlProviderKind::Github
}

/// Parse `PLUGIN_REPOSITORIES_JSON`, a JSON array of `{"name", "gitUrl",
/// "provider"?}`.
/// Malformed JSON fails the load: read as empty, it would disable them all.
fn parse_declared_plugins(raw: Option<String>) -> Result<Vec<DeclaredPlugin>, ConfigError> {
    let Some(raw) = raw.filter(|r| !r.trim().is_empty()) else {
        return Ok(vec![]);
    };
    let invalid = |e: String| ConfigError::Invalid(format!("PLUGIN_REPOSITORIES_JSON: {e}"));
    let entries: Vec<serde_json::Value> =
        serde_json::from_str(raw.trim()).map_err(|e| invalid(e.to_string()))?;
    for entry in &entries {
        if let Some(key) = ["activation", "skills"]
            .into_iter()
            .find(|k| entry.get(k).is_some())
        {
            let name = entry.get("name").and_then(|n| n.as_str()).unwrap_or("?");
            return Err(invalid(format!(
                "plugin `{name}` sets `{key}`; declare skills in workspaceDefaults.skills, \
                 a workspaces entry's `skills` or an auth.users entry's `skills`"
            )));
        }
    }
    serde_json::from_value(serde_json::Value::Array(entries)).map_err(|e| invalid(e.to_string()))
}

/// One Loop the deployment activates, from `DECLARED_LOOPS_JSON`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeclaredLoop {
    /// Git URL of the global repository whose `.moatless/loops/` holds the Loop.
    pub repo: String,
    /// The `LOOP.md` directory name, the Loop's `source_key`.
    #[serde(rename = "loop")]
    pub loop_name: String,
    /// Login of the user the Loop runs as.
    pub run_as: String,
}

/// Parse `DECLARED_LOOPS_JSON`, a JSON array of `{"repo", "loop", "runAs"}`.
/// `None` when unset, which activates no Loop; malformed JSON fails the load,
/// since read as empty it would deactivate every Loop.
fn parse_declared_loops(raw: Option<String>) -> Result<Option<Vec<DeclaredLoop>>, ConfigError> {
    let Some(raw) = raw.filter(|r| !r.trim().is_empty()) else {
        return Ok(None);
    };
    serde_json::from_str(raw.trim())
        .map(Some)
        .map_err(|e| ConfigError::Invalid(format!("DECLARED_LOOPS_JSON: {e}")))
}

/// Helm's `actions`, from `DECLARED_ACTIONS_JSON`: the approver groups and
/// the Actions the deployment offers. Unset offers none.
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeclaredActions {
    /// Group name to the logins of its members.
    #[serde(default)]
    pub groups: BTreeMap<String, Vec<String>>,
    /// Each Action's definition, kept as JSON here: `moatless-tasks` owns
    /// its shape (`action::spec::ActionSpec`) and checks it at startup.
    #[serde(default)]
    pub definitions: Vec<serde_json::Value>,
    /// How the `aws-lambda` executor authenticates.
    #[serde(default)]
    pub aws_lambda: ActionLambdaConfig,
}

/// Helm's `actions.awsLambda`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ActionLambdaConfig {
    /// The invoker role for every Action whose executor names none. An
    /// Action with neither fails startup: none invokes as the backend.
    pub role_arn: Option<String>,
}

/// Parse `DECLARED_ACTIONS_JSON`; malformed JSON fails the load rather than
/// reading as no groups.
fn parse_declared_actions(raw: Option<String>) -> Result<DeclaredActions, ConfigError> {
    let Some(raw) = raw.filter(|r| !r.trim().is_empty()) else {
        return Ok(DeclaredActions::default());
    };
    serde_json::from_str(raw.trim())
        .map_err(|e| ConfigError::Invalid(format!("DECLARED_ACTIONS_JSON: {e}")))
}

/// The first declared Slack entry, which a connection naming no `app_key`
/// reads.
fn slack_config(connections: &DeclaredConnections) -> SlackConfig {
    connections
        .slack()
        .next()
        .map_or_else(SlackConfig::default, |(_, slack)| SlackConfig {
            bot_token: Some(slack.bot_token.clone()),
            signing_secret: Some(slack.signing_secret.clone()),
            bot_user_id: None,
        })
}

/// The first declared Linear entry; see [`slack_config`].
fn linear_config(connections: &DeclaredConnections) -> LinearConfig {
    connections
        .linear()
        .next()
        .map_or_else(LinearConfig::default, |(_, linear)| LinearConfig {
            webhook_secret: Some(linear.webhook_secret.clone()),
            oauth_client_id: Some(linear.oauth.client_id.clone()),
            oauth_client_secret: Some(linear.oauth.client_secret.clone()),
            oauth_callback_url: Some(linear.oauth.callback_url.clone()),
            api_base_url: linear.oauth.api_base_url.clone(),
        })
}

/// Fails on an env var `connections` replaced, rather than ignoring it: the
/// deployment would then refuse every webhook it signs.
fn refuse_retired_adapter_env(read: impl Fn(&str) -> Option<String>) -> Result<(), ConfigError> {
    if read("GITHUB_CHANNEL_WEBHOOK_SECRET").is_some() {
        return Err(ConfigError::Invalid(
            "GITHUB_CHANNEL_WEBHOOK_SECRET was replaced by the github entry's webhookSecretRef \
             in Helm's `connections` (`webhookEnv` in DECLARED_CONNECTIONS_JSON)"
                .into(),
        ));
    }
    Ok(())
}

/// Unset or empty is `public`. A typo fails the load: read as the default, it
/// would publish the Tasks a deployment asked to keep private.
fn parse_adapter_task_visibility(
    raw: Option<&str>,
) -> Result<moatless_types::task::Visibility, ConfigError> {
    match raw.map(str::trim).filter(|r| !r.is_empty()) {
        None => Ok(moatless_types::task::Visibility::Public),
        Some(raw) => moatless_types::task::Visibility::try_from(raw).map_err(|_| {
            ConfigError::Invalid(format!(
                "ADAPTER_TASK_VISIBILITY: `{raw}` is neither `public` nor `private`"
            ))
        }),
    }
}

/// Bad JSON fails the load: read as unset, it would refuse resizes silently.
fn parse_resource_ceiling(raw: Option<String>) -> Result<Option<ResourceCeiling>, ConfigError> {
    raw.filter(|r| !r.trim().is_empty())
        .map(|r| serde_json::from_str(r.trim()))
        .transpose()
        .map_err(|e| ConfigError::Invalid(format!("K8S_SANDBOX_RESOURCE_CEILING: {e}")))
}

/// HTTP and gRPC server ports.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Port to listen on (default: 8080)
    pub port: u16,
    /// Metrics port (default: 9090)
    pub metrics_port: u16,
    /// gRPC port for sandbox communication (default: 50051)
    pub grpc_port: u16,
    /// The port of the sandbox listener (`SANDBOX_API_PORT`), the HTTP surface
    /// a Kubernetes sandbox's `BACKEND_API_URL` names. `None` binds no listener
    /// and leaves sandboxes on `port`.
    pub sandbox_port: Option<u16>,
    /// This replica's claim and lease identity: `HOSTNAME`, else unique per
    /// process. A restarted pod keeps its hostname and so releases its claims at
    /// once; the fallback is unique because a shared one lets replicas steal
    /// live claims.
    pub worker_identity: String,
}

/// The backend environment a local sandbox process takes: no model credential,
/// since its agent reaches every model through the backend's gateway.
const LOCAL_PASSTHROUGH_ENV: &[&str] = &["PATH", "SHARED_BROWSER_BIN"];

/// Proxy / Traefik `IngressRoute` settings.
#[derive(Debug, Clone)]
pub struct ProxyConfig {
    /// Domain for proxy URLs (e.g., "moatless.xyz"). If None, `IngressRoute`s
    /// are not created.
    pub domain: Option<String>,
    /// Protocol for proxy URLs (default: "https")
    pub protocol: String,
    /// Name of the Traefik `ForwardAuth` Middleware CRD (default:
    /// "preview-auth")
    pub traefik_auth_middleware_name: String,
    /// Namespace where the Traefik auth Middleware lives (defaults to sandbox
    /// namespace)
    pub traefik_auth_middleware_namespace: String,
    /// Traefik entryPoint name for `IngressRoute`s (default: "websecure")
    pub traefik_entry_point: String,
    /// Namespaces whose Traefik ingress pods the per-sandbox preview
    /// `NetworkPolicy` admits to the preview ports.
    ///
    /// Deriving the policy's ports from the sandbox's own server map
    /// (`k8s/networkpolicy.rs`) is what keeps it from drifting out of sync.
    pub traefik_ingress_namespaces: Vec<String>,
}

/// SSE (Server-Sent Events) settings.
#[derive(Debug, Clone)]
pub struct SseConfig {
    /// Broadcast buffer capacity for SSE fan-out (default: 4096)
    pub broadcast_capacity: usize,
}

impl DecisionConfig {
    fn from_env() -> Result<Self, ConfigError> {
        Self::parse(
            env_opt("DECISION_PROVIDER"),
            env_opt("TYPESAFE_API_KEY"),
            env_opt("TYPESAFE_API_BASE_URL"),
            env_opt("DECISION_MODEL"),
        )
    }
}

/// Docker-specific sandbox configuration.
#[derive(Debug, Clone)]
pub struct DockerConfig {
    /// Docker network name for sandbox containers (default: "moatless")
    pub network: String,
    /// Default sandbox container image for Docker mode
    pub image: String,
    /// Host path for shared data volumes — must be the absolute host path
    /// because sandbox containers are siblings, not children
    pub data_dir: String,
    /// Container-internal path where data is mounted (for backend file ops)
    pub container_data_dir: String,
    /// Backend container hostname on the Docker network (for sandbox → backend
    /// gRPC)
    pub backend_hostname: String,
    /// Mount Docker socket in sandbox containers (default: false)
    pub enable_socket_mount: bool,
    /// Host path to Docker socket (default: "/var/run/docker.sock")
    pub socket_path: String,
    /// Additional Docker networks to connect sandbox containers to
    pub extra_networks: Vec<String>,
    /// Run sandbox containers as `moatless` (UID/GID 1000) with capabilities
    /// dropped (env `DOCKER_SANDBOX_RUN_AS_NON_ROOT`, default `true`).
    pub run_as_non_root: bool,
}

/// `SANDBOX_PROVIDER=local` configuration: each sandbox is a child process of
/// the backend, for isolated E2E runs on one host.
#[derive(Debug, Clone)]
pub struct LocalSandboxConfig {
    /// `LOCAL_SANDBOX_ROOT`, holding one directory per task. Keep it short: the
    /// credential socket under it must fit the 108-byte Unix socket path limit.
    pub root: String,
    /// `LOCAL_SANDBOX_BIN`, the `sandbox` binary each task runs.
    pub bin: String,
}

/// Database configuration.
#[derive(Debug, Clone)]
pub struct DatabaseConfig {
    /// PostgreSQL connection URL. When set, enables DB-backed features.
    pub url: Option<String>,
    /// Max connections in the pool (default: 5)
    pub max_connections: u32,
    /// Whether to apply pending migrations at startup (default: true). Env
    /// `RUN_MIGRATIONS=false` disables them — used by the shadow-dev backend so
    /// a dev instance never mutates the shared dev schema.
    pub run_migrations: bool,
}

/// Skill discovery configuration.
#[derive(Debug, Clone)]
pub struct SkillConfig {
    /// In-memory cache TTL for parsed skill lists.
    pub cache_ttl_secs: u64,
}

/// OTLP trace export settings (`backend/src/startup.rs::init_tracing`).
///
/// `otlp_endpoint: None` (default, `OTEL_EXPORTER_OTLP_ENDPOINT` unset) means
/// trace export is off — `init_tracing` omits the OTel layer entirely.
#[derive(Debug, Clone)]
pub struct OtelConfig {
    /// OTLP/gRPC collector endpoint (e.g. `http://tempo:4317`).
    pub otlp_endpoint: Option<String>,
    /// Head sampling ratio for the parent-based sampler, applied only to traces
    /// with no sampling decision already made upstream.
    ///
    /// Env `OTEL_TRACES_SAMPLER_ARG` (matches the OTel SDK's own name for a
    /// ratio-sampler argument).
    pub sampling_ratio: f64,
    /// OTel `service.name` resource (env: `OTEL_SERVICE_NAME`).
    pub service_name: String,
}

fn non_negative(raw: &str) -> Option<f64> {
    raw.parse()
        .ok()
        .filter(|value: &f64| value.is_finite() && *value >= 0.0)
}

impl OtelConfig {
    const DEFAULT_SAMPLING_RATIO: f64 = 0.1;
    const DEFAULT_SERVICE_NAME: &'static str = "moatless-backend";

    /// Keeps the default for a value it cannot read: this runs before
    /// `startup::init_tracing` installs a subscriber, so an error has nowhere
    /// to land. [`Config::from_env`] reads the same variables next and fails.
    pub fn from_env() -> Self {
        Self::read(&EnvReader::new(env_opt))
    }

    fn read(env: &EnvReader) -> Self {
        Self {
            otlp_endpoint: env_opt("OTEL_EXPORTER_OTLP_ENDPOINT"),
            sampling_ratio: env
                .parsed(
                    "OTEL_TRACES_SAMPLER_ARG",
                    "a number, zero or more",
                    non_negative,
                )
                .unwrap_or(Self::DEFAULT_SAMPLING_RATIO),
            service_name: env_str("OTEL_SERVICE_NAME", Self::DEFAULT_SERVICE_NAME),
        }
    }
}

/// The `T3_*` settings.
fn t3_ui_rpc_from_env(env: &EnvReader) -> T3UiRpcConfig {
    let workspace_id = |name: &str| {
        env_opt(name)
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty())
    };
    T3UiRpcConfig {
        enabled: env.flag("T3_UI_RPC_ENABLED", false),
        allowed_origins: moatless_types::auth::parse_allowed_origins(
            &env_opt("T3_UI_RPC_ALLOWED_ORIGINS").unwrap_or_default(),
        ),
        client_traces_endpoint: env_opt("T3_CLIENT_OTLP_TRACES_ENDPOINT"),
        cliproxy_url: env_opt("T3_UI_RPC_CLIPROXY_URL"),
        cliproxy_management_key: env_opt("T3_UI_RPC_CLIPROXY_MANAGEMENT_KEY"),
        cliproxy_label: env_opt("T3_UI_RPC_CLIPROXY_LABEL"),
        scratch_workspace: workspace_id("T3_UI_RPC_SCRATCH_WORKSPACE"),
        diagnose_workspace: workspace_id("T3_UI_RPC_DIAGNOSE_WORKSPACE"),
        diagnose_admin_workspace: workspace_id("T3_UI_RPC_DIAGNOSE_ADMIN_WORKSPACE"),
        linear_default_team: env_opt("T3_UI_RPC_LINEAR_DEFAULT_TEAM")
            .map(|team| team.trim().to_ascii_uppercase())
            .filter(|team| !team.is_empty()),
    }
}

/// The `MODEL_GATEWAY_*` settings.
fn model_gateway_from_env() -> ModelGatewayConfig {
    ModelGatewayConfig {
        hub_url: env_opt("MODEL_GATEWAY_HUB_URL").map(|url| url.trim_end_matches('/').to_string()),
        hub_key: env_opt("MODEL_GATEWAY_HUB_KEY"),
    }
}

/// Top-level configuration grouping all sub-configs.
#[derive(Debug, Clone)]
pub struct Config {
    pub server: ServerConfig,
    /// Which sandbox provider to use (Kubernetes or Docker).
    pub sandbox_provider: SandboxProviderType,
    pub sandbox: SandboxConfig,
    pub docker: DockerConfig,
    pub local_sandbox: LocalSandboxConfig,
    pub proxy: ProxyConfig,
    /// PostgreSQL connection URL. When set, enables DB-backed features.
    pub database_url: Option<String>,
    pub database: DatabaseConfig,
    /// Whether this process runs the fleet's event dispatcher (default: true).
    ///
    /// Every replica claims off one shared queue, so a second backend on the
    /// same database splits the fleet's workload — set
    /// `EVENT_HANDLER_ENABLED=false` on a shadow/dev backend sharing it.
    pub event_handler_enabled: bool,
    pub sse: SseConfig,
    pub auth: AuthConfig,
    pub s3: S3Config,
    pub slack: SlackConfig,
    pub github_pr: GithubPrConfig,
    /// GitHub REST API root, without a trailing `/`. `GITHUB_API_BASE_URL`
    /// overrides [`DEFAULT_GITHUB_API_BASE`], for an E2E mock server or a
    /// GitHub Enterprise host; an empty value counts as unset.
    pub github_api_base: String,
    pub linear: LinearConfig,
    /// `ADAPTER_TASK_VISIBILITY`: the visibility of a Task a pull request,
    /// check-run or Linear Loop opens. A chat or schedule firing is always
    /// private.
    pub adapter_task_visibility: moatless_types::task::Visibility,
    pub decision: DecisionConfig,
    pub skill: SkillConfig,
    /// The Plugins the deployment owns; see `Plugins::reconcile_declared`.
    pub declared_plugins: Vec<DeclaredPlugin>,
    /// Helm's `loops` (`DECLARED_LOOPS_JSON`); `None` when unset, which
    /// activates no Loop.
    pub declared_loops: Option<Vec<DeclaredLoop>>,
    /// Helm's `actions` (`DECLARED_ACTIONS_JSON`).
    pub declared_actions: DeclaredActions,
    /// Helm's `connections` (`DECLARED_CONNECTIONS_JSON`), secrets read.
    pub connections: DeclaredConnections,
    /// `DECLARED_WORKSPACES_JSON` and `WORKSPACE_DEFAULTS_JSON`: every
    /// Workspace there is.
    pub declared_workspaces: crate::declared_workspaces::DeclaredWorkspaces,
    /// `GITHUB_PROXY_POLICY_MODE`: whether the GitHub and git proxies refuse
    /// a write outside a Workspace's `githubPolicy` or only log it.
    pub github_proxy_policy_mode: crate::proxy_rules::ProxyPolicyMode,
    /// `GITHUB_PROXY_POLICY_ORGS` and `GITHUB_PROXY_POLICY_RUN_AS`: what the
    /// proxies' policy allows in every Workspace, beside its `githubPolicy`.
    pub github_proxy_policy_defaults: crate::workspace_sync::GitHubPolicyDefaults,
    /// `GITLAB_TOKEN_TO_PODS`: whether pods are still handed a GitLab token.
    /// Off once no running sandbox image predates GitLab through the git proxy.
    pub gitlab_token_to_pods: bool,
    /// `AGENT_TRUST_LINKED_SENDERS`: an adapter message whose writer is linked
    /// to a Moatless user reaches the agent unwrapped; `false` wraps every one
    /// as `<untrusted>`.
    pub trust_linked_senders: bool,
    pub secrets: SecretsConfig,
    pub codex_oauth: CodexOAuthConfig,
    pub otel: OtelConfig,
    pub t3_ui_rpc: T3UiRpcConfig,
    pub feature_flags: FeatureFlags,
    pub message_buffer: MessageBufferConfig,
    pub http: HttpConfig,
    pub workspace_sync: WorkspaceSyncConfig,
    pub model_gateway: ModelGatewayConfig,
    /// The endpoint the backend asks for completions outside any agent;
    /// `None` disables them. See [`CompletionConfig::parse`].
    pub completion: Option<CompletionConfig>,
    pub agent_fallback_order: AgentFallbackOrder,
    /// `ACCESS_POLICIES_JSON` and `SERVICE_ACCOUNTS_JSON`, with the
    /// compatibility policies generated from the rest of this config.
    pub access_policies: crate::access_policies::AccessPolicies,
}

/// Configuration validation errors.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("Invalid configuration: {0}")]
    Invalid(String),
}

type DeclaredAccounts = (
    Vec<DeclaredUser>,
    BTreeMap<String, String>,
    DeclaredConnections,
    Vec<GitHubAppConfig>,
);

/// Helm's `auth.users`, their passwords, `connections` and its GitHub Apps.
fn declared_accounts_from_env() -> Result<DeclaredAccounts, ConfigError> {
    let users = crate::declared_users::parse(env_opt("DECLARED_USERS_JSON"))?;
    let passwords = crate::declared_users::passwords(&users, env_opt)?;
    let json = env_opt("DECLARED_CONNECTIONS_JSON");
    let connections = crate::declared_connections::parse(json.as_deref(), &users, env_opt)?;
    refuse_retired_adapter_env(env_opt)?;
    let github_apps = crate::declared_github_apps::resolve(
        crate::declared_connections::github_apps(json.as_deref())?,
        env_opt,
    )?;
    Ok((users, passwords, connections, github_apps))
}

impl Config {
    /// `DATABASE_URL` alone, for `moatless-backend migrate`, which runs
    /// without the rest of the configuration [`Config::from_env`] validates.
    pub fn database_url_from_env() -> Option<String> {
        env_opt("DATABASE_URL")
    }

    /// Load configuration from environment variables. A blank number or flag takes
    /// its default; the error names every value that cannot be read.
    pub fn from_env() -> Result<Self, ConfigError> {
        // Load .env file if present (ignored in production)
        let _ = dotenvy::dotenv();

        let sandbox_namespace = env_str("SANDBOX_NAMESPACE", "workspaces");
        let database_url = Self::database_url_from_env();

        let env = EnvReader::new(env_opt);
        let sandbox_provider = env
            .parsed("SANDBOX_PROVIDER", "kubernetes, docker or local", |raw| {
                raw.parse().ok()
            })
            .unwrap_or(SandboxProviderType::Kubernetes);

        // Namespaces running Traefik ingress pods that terminate preview
        // traffic. Defaults to the sandbox namespace plus the shared
        // `platform-ingress`; a comma-separated env overrides. Duplicates
        // collapse so a repeated `from` peer isn't emitted.
        let traefik_ingress_namespaces = {
            let mut namespaces = env_opt("TRAEFIK_INGRESS_NAMESPACES").map_or_else(
                || vec![sandbox_namespace.clone(), "platform-ingress".to_string()],
                |s| {
                    s.split(',')
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                        .map(String::from)
                        .collect::<Vec<_>>()
                },
            );
            namespaces.dedup();
            namespaces
        };

        // One unit, since each part is checked against the ones before it.
        let (declared_users, declared_passwords, connections, declared_github_apps) =
            env.accept(declared_accounts_from_env());
        let github_webhook_secret = connections
            .github()
            .find_map(|(_, github)| github.webhook_secret.clone());

        let mut config = Self {
            server: ServerConfig {
                port: env.number_or("PORT", 8080),
                metrics_port: env.number_or("METRICS_PORT", 9090),
                grpc_port: env.number_or("GRPC_PORT", 50051),
                sandbox_port: env.number("SANDBOX_API_PORT"),
                worker_identity: env_opt("HOSTNAME")
                    .unwrap_or_else(|| format!("unknown-host-{}", uuid::Uuid::new_v4())),
            },

            sandbox_provider,

            sandbox: SandboxConfig {
                compute_mode: env.accept(compute_mode_from_env()),
                namespace: sandbox_namespace.clone(),
                image: env_str("SANDBOX_IMAGE", "aorwall/moatless-sandbox:latest"),
                image_pull_policy: env_str("SANDBOX_IMAGE_PULL_POLICY", "Always"),
                grpc_port: env.number_or("SANDBOX_GRPC_PORT", 50052),
                resources_cpu_limit: env_str("SERVER_RESOURCES_CPU_LIMIT", "1000m"),
                resources_memory_limit: env_str("SERVER_RESOURCES_MEMORY_LIMIT", "1536Mi"),
                resources_cpu_request: env_str("SERVER_RESOURCES_CPU_REQUEST", "200m"),
                resources_memory_request: env_str("SERVER_RESOURCES_MEMORY_REQUEST", "256Mi"),
                sandbox_resources_cpu_request: env_str("K8S_RESOURCE_REQUEST_CPU", "1"),
                sandbox_resources_cpu_limit: env_str("K8S_RESOURCE_LIMIT_CPU", "4"),
                sandbox_resources_memory_request: env_str("K8S_RESOURCE_REQUEST_MEMORY", "2Gi"),
                sandbox_resources_memory_limit: env_str("K8S_RESOURCE_LIMIT_MEMORY", "16Gi"),
                ephemeral_storage: env_opt("K8S_SANDBOX_EPHEMERAL_STORAGE"),
                ephemeral_storage_limit: env_opt("K8S_SANDBOX_EPHEMERAL_STORAGE_LIMIT"),
                resource_ceiling: env.accept(parse_resource_ceiling(env_opt(
                    "K8S_SANDBOX_RESOURCE_CEILING",
                ))),
                run_as_non_root: env.flag("K8S_SANDBOX_RUN_AS_NON_ROOT", false),
                user_namespace: env.flag("K8S_SANDBOX_USER_NAMESPACE", false),
                read_only_root: env.flag("K8S_SANDBOX_READ_ONLY_ROOT", false),
                shared_data_size: env_str("K8S_SANDBOX_SHARED_DATA_SIZE", "2Gi"),
                persist_toolchain: env.flag("K8S_SANDBOX_PERSIST_TOOLCHAIN", false),
                storage_enabled: env.flag("K8S_SANDBOX_STORAGE_ENABLED", true),
                storage_size: env_str("K8S_SANDBOX_STORAGE_SIZE", "3Gi"),
                storage_class: env_opt("K8S_SANDBOX_STORAGE_CLASS"),
                default_pvc_enabled: env.flag("K8S_SANDBOX_DEFAULT_PVC", true),
                default_s3_enabled: env.flag("K8S_SANDBOX_DEFAULT_S3", true),
                workspace_repository_secret: env_opt("SANDBOX_WORKSPACE_REPOSITORY_SECRET"),
                workspace_repository_role_arn: env_opt("SANDBOX_WORKSPACE_REPOSITORY_ROLE_ARN"),
                node_archive_enabled: env.flag("K8S_SANDBOX_NODE_ARCHIVE_ENABLED", false),
                retain_storage_on_close: env.flag("SANDBOX_RETAIN_STORAGE_ON_CLOSE", true),
                pod_startup_timeout_secs: env.number_or("K8S_POD_STARTUP_TIMEOUT_SECS", 120),
                git_clone_stall_timeout_secs: env
                    .number::<u64>("K8S_SANDBOX_GIT_CLONE_STALL_TIMEOUT_SECS")
                    .filter(|secs| *secs > 0),
                task_token_keys: env_opt("TASK_TOKEN_SECRET")
                    .filter(|key| !key.is_empty())
                    .map(|key| TokenKeys::new(key, env_csv("TASK_TOKEN_PREVIOUS_SECRETS"))),
                user_token_ttl_secs: env.number_or("SANDBOX_USER_TOKEN_TTL_SECS", 2 * 3600),
                bootstrap_token_ttl_secs: env.number_or("SANDBOX_BOOTSTRAP_TOKEN_TTL_SECS", 1800),
                file_mount_path: env_str(
                    "SANDBOX_FILE_MOUNT_PATH",
                    "/opt/moatless/workspace/uploads",
                ),
                idle_reaper_enabled: env.flag("SANDBOX_IDLE_REAPER_ENABLED", true),
                cron_scheduler_enabled: env.flag("CRON_SCHEDULER_ENABLED", true),
                liveness_enabled: env.flag("K8S_SANDBOX_LIVENESS_ENABLED", false),
                liveness_period_secs: env.number_or("K8S_SANDBOX_LIVENESS_PERIOD_SECS", 15),
                liveness_timeout_secs: env.number_or("K8S_SANDBOX_LIVENESS_TIMEOUT_SECS", 10),
                liveness_failure_threshold: env
                    .number_or("K8S_SANDBOX_LIVENESS_FAILURE_THRESHOLD", 20),
                idle_timeout_minutes: env.number_or("SANDBOX_IDLE_TIMEOUT_MINUTES", 15),
                idle_check_interval_secs: env.number_or("SANDBOX_IDLE_CHECK_INTERVAL_SECS", 300),
                close_after_settled_days: env.number_or("TASK_CLOSE_AFTER_SETTLED_DAYS", 7),
                task_retention_days: env.number_or("TASK_RETENTION_DAYS", 365),
                settle_after_hours: env.number_or("TASK_SETTLE_AFTER_HOURS", 0),
                cold_after_hours: env.number_or("SANDBOX_COLD_AFTER_HOURS", 24),
                orphan_gc_enabled: env.flag("SANDBOX_ORPHAN_GC_ENABLED", true),
                codex_refresher_interval_secs: env.number_or("CODEX_REFRESHER_INTERVAL_SECS", 3600),
                max_crash_restart_count: env.number_or("SANDBOX_MAX_CRASH_RESTART_COUNT", 5),
                turn_time_limit_minutes: env.number_or("SANDBOX_TURN_TIME_LIMIT_MINUTES", 0),
                repo_instructions_max_bytes: clamp_instructions_max_bytes(
                    env.number(INSTRUCTIONS_MAX_BYTES_ENV),
                ),
                task_spend_limit_usd: env
                    .parsed(
                        "TASK_SPEND_LIMIT_USD",
                        "a number, zero or more",
                        non_negative,
                    )
                    .filter(|usd| *usd > 0.0),
                tolerations: env.json("K8S_SANDBOX_TOLERATIONS").unwrap_or_default(),
                runtime_class_name: env_opt("K8S_SANDBOX_RUNTIME_CLASS"),
                node_selector: env.json("K8S_SANDBOX_NODE_SELECTOR").unwrap_or_default(),
                pod_annotations: env.json("K8S_SANDBOX_POD_ANNOTATIONS").unwrap_or_default(),
                service_account_name: env_opt("K8S_SANDBOX_SERVICE_ACCOUNT"),
                default_model: env_opt("DEFAULT_CLAUDE_CODE_MODEL"),
                default_codex_model: env_str("DEFAULT_CODEX_MODEL", DEFAULT_CODEX_MODEL),
                extra_env: env
                    .json::<Vec<ExtraEnv>>("K8S_SANDBOX_EXTRA_ENV")
                    .unwrap_or_default()
                    .into_iter()
                    .map(|entry| (entry.name, entry.value))
                    .collect(),
                claude_disallowed_tools: env_opt("K8S_SANDBOX_CLAUDE_DISALLOWED_TOOLS"),
                cache_host_root: env_str("K8S_SANDBOX_CACHE_HOST_ROOT", "/mnt/cache"),
                backend_service_host: env_str("K8S_BACKEND_SERVICE_HOST", "moatless-backend"),
                docker_dind_image: env_str(
                    "K8S_SANDBOX_DOCKER_DIND_IMAGE",
                    "docker.io/library/docker:29.8.2-dind",
                ),
                docker_dind_storage_size: env_str("K8S_SANDBOX_DOCKER_DIND_STORAGE_SIZE", "10Gi"),
                docker_dind_cpu_request: env_str("K8S_SANDBOX_DOCKER_DIND_CPU_REQUEST", "500m"),
                docker_dind_cpu_limit: env_str("K8S_SANDBOX_DOCKER_DIND_CPU_LIMIT", "2"),
                docker_dind_memory_request: env_str(
                    "K8S_SANDBOX_DOCKER_DIND_MEMORY_REQUEST",
                    "1Gi",
                ),
                docker_dind_memory_limit: env_str("K8S_SANDBOX_DOCKER_DIND_MEMORY_LIMIT", "4Gi"),
                profiles: env.accept(
                    crate::sandbox_profiles::SandboxProfiles::from_env(env_opt)
                        .map_err(ConfigError::Invalid),
                ),
                local_passthrough_env: LOCAL_PASSTHROUGH_ENV
                    .iter()
                    .filter_map(|key| Some(((*key).to_string(), env::var(key).ok()?)))
                    .collect(),
            },

            proxy: ProxyConfig {
                domain: env_opt("PROXY_DOMAIN"),
                protocol: env_str("PROXY_PROTOCOL", "https"),
                traefik_auth_middleware_name: env_str(
                    "TRAEFIK_AUTH_MIDDLEWARE_NAME",
                    "preview-auth",
                ),
                traefik_auth_middleware_namespace: env::var("TRAEFIK_AUTH_MIDDLEWARE_NAMESPACE")
                    .unwrap_or(sandbox_namespace),
                traefik_entry_point: env_str("TRAEFIK_ENTRY_POINT", "websecure"),
                traefik_ingress_namespaces,
            },

            docker: DockerConfig {
                network: env_str("DOCKER_NETWORK", "moatless"),
                image: env_str("DOCKER_SANDBOX_IMAGE", "aorwall/moatless-sandbox:latest"),
                data_dir: env_str("DATA_DIR", "/data"),
                container_data_dir: env_str("CONTAINER_DATA_DIR", "/data"),
                backend_hostname: env_str("DOCKER_BACKEND_HOSTNAME", "moatless-backend"),
                enable_socket_mount: env.flag("DOCKER_ENABLE_SOCKET_MOUNT", false),
                socket_path: env_str("DOCKER_SOCKET_PATH", "/var/run/docker.sock"),
                extra_networks: env_opt("DOCKER_EXTRA_NETWORKS").map_or_default(|s| {
                    s.split(',')
                        .map(|n| n.trim().to_string())
                        .filter(|n| !n.is_empty())
                        .collect()
                }),
                run_as_non_root: env.flag("DOCKER_SANDBOX_RUN_AS_NON_ROOT", true),
            },

            local_sandbox: LocalSandboxConfig {
                root: env_str("LOCAL_SANDBOX_ROOT", "/tmp/moatless-local"),
                bin: env_str("LOCAL_SANDBOX_BIN", "sandbox"),
            },

            database_url: database_url.clone(),

            database: DatabaseConfig {
                url: database_url,
                max_connections: env.number_or("DATABASE_MAX_CONNECTIONS", 5),
                run_migrations: env.flag("RUN_MIGRATIONS", true),
            },

            event_handler_enabled: env.flag("EVENT_HANDLER_ENABLED", true),

            sse: SseConfig {
                broadcast_capacity: env.number_or("SSE_BROADCAST_CAPACITY", 4096),
            },

            auth: AuthConfig {
                provider: match env.text("AUTH_PROVIDER") {
                    Some(v) => env.accept(v.parse().map_err(ConfigError::Invalid)),
                    None => AuthProvider::default(),
                },
                github_required_org: env_opt("GITHUB_REQUIRED_ORG"),
                github_pats_disabled: env.flag("GITHUB_PATS_DISABLED", false),
                auth0_domain: env_opt("AUTH0_DOMAIN"),
                auth0_client_id: env_opt("AUTH0_CLIENT_ID"),
                auth0_client_secret: env_opt("AUTH0_CLIENT_SECRET"),
                auth0_callback_url: env_opt("AUTH0_CALLBACK_URL"),
                auth0_audience: env_opt("AUTH0_AUDIENCE"),
                oidc: oidc_config_from_env(&env),
                session_max_age_secs: env.number_or("SESSION_MAX_AGE", 604_800),
                session_absolute_age_secs: env.number_or("SESSION_ABSOLUTE_MAX_AGE", 2_592_000),
                frontend_url: env_str("FRONTEND_URL", "http://localhost:3000"),
                csrf_trusted_origins: csrf_trusted_origins(env_opt),
                cookie_domain: env_opt("COOKIE_DOMAIN"),
                session_cookie_name: env_str("SESSION_COOKIE_NAME", "moatless_session"),
                is_production: env::var("APP_ENV")
                    .or_else(|_| env::var("NODE_ENV"))
                    .is_ok_and(|v| v == "production"),
                admin_username: env_str("ADMIN_USERNAME", "admin"),
                admin_email: Some(env_str("ADMIN_EMAIL", "admin@localhost")),
                admin_password: env_opt("ADMIN_PASSWORD"),
                declared_users,
                declared_passwords,
                declared_github_apps,
                break_glass_enabled: env.flag("AUTH_BREAK_GLASS_ENABLED", false),
                cache_ttl_secs: env.number_or("AUTH_CACHE_TTL_SECS", 30),
                session_jwt_secret: non_blank(env_opt("SESSION_JWT_SECRET")),
                test_api_key: env_opt("TEST_API_KEY").map(|s| s.trim().to_string()),

                github_app_callback_url: env_opt("GITHUB_APP_CALLBACK_URL"),
            },

            s3: S3Config {
                bucket_name: env_opt("S3_BUCKET_NAME"),
                key_prefix: env_str("S3_KEY_PREFIX", "uploads"),
                transcript_prefix: env_str("TRANSCRIPT_S3_PREFIX", "transcripts"),
                workspace_prefix: env_str("WORKSPACE_S3_PREFIX", "workspaces"),
                artifact_prefix: env_str("ARTIFACT_S3_PREFIX", "artifacts"),
                region: env_str("S3_REGION", "us-east-1"),
            },

            slack: slack_config(&connections),

            github_pr: GithubPrConfig {
                webhook_secret: github_webhook_secret,
                sender_gate: env.accept(parse_github_sender_gate(
                    env_opt("GITHUB_SENDER_GATE").as_deref(),
                )),
                allowed_senders: env_csv("GITHUB_ALLOWED_SENDERS"),
            },
            github_api_base: github_api_base_from_env(),

            linear: linear_config(&connections),

            decision: env.accept(DecisionConfig::from_env()),

            skill: SkillConfig {
                cache_ttl_secs: env.number_or("BACKEND_SKILL_CACHE_TTL_SECONDS", 3_600),
            },

            declared_plugins: env
                .accept(parse_declared_plugins(env_opt("PLUGIN_REPOSITORIES_JSON"))),
            declared_loops: env.accept(parse_declared_loops(env_opt("DECLARED_LOOPS_JSON"))),
            declared_actions: env.accept(parse_declared_actions(env_opt("DECLARED_ACTIONS_JSON"))),
            connections,
            declared_workspaces: env.accept(crate::declared_workspaces::parse(
                env_opt("DECLARED_WORKSPACES_JSON"),
                env_opt("WORKSPACE_DEFAULTS_JSON"),
            )),
            gitlab_token_to_pods: env.flag("GITLAB_TOKEN_TO_PODS", true),
            trust_linked_senders: env.flag("AGENT_TRUST_LINKED_SENDERS", true),
            adapter_task_visibility: env
                .accept(
                    parse_adapter_task_visibility(env_opt("ADAPTER_TASK_VISIBILITY").as_deref())
                        .map(Some),
                )
                .unwrap_or(moatless_types::task::Visibility::Private),
            github_proxy_policy_mode: match env_opt("GITHUB_PROXY_POLICY_MODE") {
                Some(v) => {
                    env.accept(v.parse().map_err(|e| {
                        ConfigError::Invalid(format!("GITHUB_PROXY_POLICY_MODE: {e}"))
                    }))
                }
                None => crate::proxy_rules::ProxyPolicyMode::default(),
            },
            github_proxy_policy_defaults: env.accept(
                crate::workspace_sync::GitHubPolicyDefaults::parse(
                    env_opt("GITHUB_PROXY_POLICY_ORGS").as_deref(),
                    env_opt("GITHUB_PROXY_POLICY_RUN_AS").as_deref(),
                )
                .map_err(ConfigError::Invalid),
            ),
            secrets: SecretsConfig {
                encryption_key: env_opt("SECRETS_ENCRYPTION_KEY"),
                kms_key_id: env_opt("SECRETS_KMS_KEY_ID").or_else(|| env_opt("AWS_KMS_KEY_ID")),
            },

            codex_oauth: CodexOAuthConfig {
                issuer: env_str("CODEX_OAUTH_ISSUER", "https://auth.openai.com"),
                client_id: env_str("CODEX_OAUTH_CLIENT_ID", "app_EMoamEEZ73f0CkXaXp7hrann"),
                refresh_url: codex_refresh_url_from_env(),
            },

            otel: OtelConfig::read(&env),
            t3_ui_rpc: t3_ui_rpc_from_env(&env),
            feature_flags: FeatureFlags::read(&env),
            // `vars_os`, not `vars`: `vars` panics on any non-Unicode entry, even
            // an unrelated one, and would stop the backend starting.
            message_buffer: crate::message_buffer_config::parse(
                env::vars_os().filter_map(|(key, _)| key.into_string().ok()),
                &env,
            ),
            http: HttpConfig::read(&env),
            workspace_sync: env.accept(
                WorkspaceSyncConfig::parse(
                    env_csv("GITHUB_ORG_SYNC_ORGS"),
                    env_opt("GITHUB_ORG_SYNC_USER_ID"),
                )
                .map_err(ConfigError::Invalid),
            ),
            completion: CompletionConfig::parse(
                &model_gateway_from_env(),
                env_opt("OPENAI_API_KEY"),
                env_opt("OPENAI_BASE_URL"),
                env_opt("COMPLETION_MODEL"),
            ),
            model_gateway: model_gateway_from_env(),
            agent_fallback_order: env.accept(
                env_opt("AGENT_FALLBACK_ORDER")
                    .map_or_else(
                        || Ok(AgentFallbackOrder::default()),
                        |raw| AgentFallbackOrder::parse(&raw),
                    )
                    .map_err(ConfigError::Invalid),
            ),
            access_policies: crate::access_policies::AccessPolicies::default(),
        };
        env.finish()?;
        config.access_policies = crate::access_policies::AccessPolicies::load(
            env_opt("ACCESS_POLICIES_JSON").as_deref(),
            env_opt("SERVICE_ACCOUNTS_JSON").as_deref(),
            &config.auth.declared_users,
            &config.declared_workspaces,
            &config.sandbox.profiles,
        )
        .map_err(ConfigError::Invalid)?
        .with_config_hash(crate::access_policies::config_hash(env_opt));

        config.validate()?;
        Ok(config)
    }

    /// Validate configuration consistency.
    ///
    /// Made `pub(crate)` so tests can call it directly without env vars.
    pub(crate) fn validate(&self) -> Result<(), ConfigError> {
        self.declared_workspaces
            .check(&self.sandbox.profiles)
            .map_err(|e| ConfigError::Invalid(format!("DECLARED_WORKSPACES_JSON: {e}")))?;
        self.sandbox
            .profiles
            .refuse_signing_bucket(self.s3.bucket_name.as_deref())
            .map_err(ConfigError::Invalid)?;

        if self
            .sandbox
            .task_token_keys
            .as_ref()
            .is_some_and(|keys| keys.all().count() > MAX_TOKEN_KEYS)
        {
            return Err(ConfigError::Invalid(format!(
                "TASK_TOKEN_PREVIOUS_SECRETS holds at most {} keys: a sandbox checks only \
                 {MAX_TOKEN_KEYS} signatures, and the signing key's comes last",
                MAX_TOKEN_KEYS - 1
            )));
        }
        if self.sandbox.task_token_keys.is_none() {
            return Err(ConfigError::Invalid(
                "TASK_TOKEN_SECRET required — it signs every backend↔sandbox token. \
                 Generate one with `openssl rand -hex 32`."
                    .into(),
            ));
        }

        if let Some(ref secret) = self.auth.session_jwt_secret {
            let problem = if PUBLISHED_SESSION_JWT_SECRETS.contains(&secret.trim()) {
                Some("is the published `.env.example` placeholder".to_string())
            } else if secret.chars().count() < MIN_SESSION_JWT_SECRET_LEN {
                Some(format!(
                    "must be at least {MIN_SESSION_JWT_SECRET_LEN} characters"
                ))
            } else {
                None
            };
            if let Some(problem) = problem {
                return Err(ConfigError::Invalid(format!(
                    "SESSION_JWT_SECRET {problem}. Generate one with `openssl rand -hex 32`, \
                     or unset it to sign with TASK_TOKEN_SECRET."
                )));
            }
        }

        // Local password auth stores credentials and opaque auth sessions in
        // Postgres. Every bootstrap administrator has an email because local
        // login is email-based.
        if self.auth.provider == AuthProvider::Local {
            if self.database.url.is_none() {
                return Err(ConfigError::Invalid(
                    "DATABASE_URL required when AUTH_PROVIDER=local — credentials are stored in \
                     the user_credentials table."
                        .into(),
                ));
            }
            if self.auth.admin_email.as_deref().is_none_or(str::is_empty) {
                return Err(ConfigError::Invalid(
                    "ADMIN_EMAIL required when AUTH_PROVIDER=local".into(),
                ));
            }
            if let Some(ref pw) = self.auth.admin_password
                && pw.chars().count() < MIN_ADMIN_PASSWORD_LEN
            {
                return Err(ConfigError::Invalid(format!(
                    "ADMIN_PASSWORD must be at least {MIN_ADMIN_PASSWORD_LEN} characters"
                )));
            }
        }

        if self.auth.provider == AuthProvider::GitHubApp {
            if self
                .auth
                .login_github_app()
                .is_none_or(|app| app.client_id.is_none())
            {
                return Err(ConfigError::Invalid(
                    "AUTH_PROVIDER=github_app needs a `default` App in a github entry of DECLARED_CONNECTIONS_JSON \
                     (Helm: connections[provider=github].apps) with clientIdEnv and clientSecretEnv"
                        .into(),
                ));
            }
            if self.auth.github_app_callback_url.is_none() {
                return Err(ConfigError::Invalid(
                    "GITHUB_APP_CALLBACK_URL required when AUTH_PROVIDER=github_app".into(),
                ));
            }
        }
        if self.auth.provider == AuthProvider::Auth0 {
            if self.auth.auth0_domain.is_none() {
                return Err(ConfigError::Invalid(
                    "AUTH0_DOMAIN required when AUTH_PROVIDER=auth0".into(),
                ));
            }
            if self.auth.auth0_client_id.is_none() {
                return Err(ConfigError::Invalid(
                    "AUTH0_CLIENT_ID required when AUTH_PROVIDER=auth0".into(),
                ));
            }
            if self.auth.auth0_client_secret.is_none() {
                return Err(ConfigError::Invalid(
                    "AUTH0_CLIENT_SECRET required when AUTH_PROVIDER=auth0".into(),
                ));
            }
        }
        if self.auth.provider == AuthProvider::Oidc {
            let oidc = self.auth.oidc.as_ref().ok_or_else(|| {
                ConfigError::Invalid(
                    "OIDC_ISSUER, OIDC_CLIENT_ID, OIDC_CLIENT_SECRET, and OIDC_CALLBACK_URL \
                     are required when AUTH_PROVIDER=oidc"
                        .into(),
                )
            })?;
            if oidc.issuer.is_empty()
                || oidc.client_id.is_empty()
                || oidc.client_secret.is_empty()
                || oidc.callback_url.is_empty()
            {
                return Err(ConfigError::Invalid(
                    "OIDC_ISSUER, OIDC_CLIENT_ID, OIDC_CLIENT_SECRET, and OIDC_CALLBACK_URL must \
                     not be empty"
                        .into(),
                ));
            }
        }
        if self.auth.break_glass_enabled {
            if self.auth.admin_email.as_deref().is_none_or(str::is_empty)
                || self.auth.admin_password.is_none()
            {
                return Err(ConfigError::Invalid(
                    "ADMIN_EMAIL and ADMIN_PASSWORD are required when AUTH_BREAK_GLASS_ENABLED=true"
                        .into(),
                ));
            }
            if self
                .auth
                .admin_password
                .as_ref()
                .is_some_and(|password| password.chars().count() < MIN_ADMIN_PASSWORD_LEN)
            {
                return Err(ConfigError::Invalid(format!(
                    "ADMIN_PASSWORD must be at least {MIN_ADMIN_PASSWORD_LEN} characters"
                )));
            }
        }

        if let Some(ref key) = self.auth.test_api_key {
            if !key.starts_with("mvk_") {
                return Err(ConfigError::Invalid(
                    "TEST_API_KEY must start with 'mvk_' prefix".into(),
                ));
            }
            if key.len() < 36 {
                return Err(ConfigError::Invalid(
                    "TEST_API_KEY must be at least 36 characters".into(),
                ));
            }
        }

        match self.sandbox_provider {
            SandboxProviderType::Kubernetes => {
                if self.sandbox.namespace.is_empty() {
                    return Err(ConfigError::Invalid(
                        "SANDBOX_NAMESPACE cannot be empty".into(),
                    ));
                }
                if self.sandbox.compute_mode.is_fargate() {
                    if self.sandbox.default_pvc_enabled || !self.sandbox.default_s3_enabled {
                        return Err(ConfigError::Invalid(
                            "K8S_COMPUTE_MODE=fargate requires K8S_SANDBOX_DEFAULT_PVC=false and K8S_SANDBOX_DEFAULT_S3=true"
                                .into(),
                        ));
                    }
                    if !self.sandbox.run_as_non_root {
                        return Err(ConfigError::Invalid(
                            "K8S_COMPUTE_MODE=fargate requires K8S_SANDBOX_RUN_AS_NON_ROOT=true"
                                .into(),
                        ));
                    }
                    if self.sandbox.runtime_class_name.is_some() {
                        return Err(ConfigError::Invalid(
                            "K8S_COMPUTE_MODE=fargate does not support K8S_SANDBOX_RUNTIME_CLASS"
                                .into(),
                        ));
                    }
                    if self.sandbox.user_namespace {
                        return Err(ConfigError::Invalid(
                            "K8S_COMPUTE_MODE=fargate does not support K8S_SANDBOX_USER_NAMESPACE=true"
                                .into(),
                        ));
                    }
                    if self.sandbox.node_archive_enabled {
                        return Err(ConfigError::Invalid(
                            "K8S_COMPUTE_MODE=fargate does not support node-local archives".into(),
                        ));
                    }
                    for (request, limit, name) in [
                        (
                            &self.sandbox.sandbox_resources_cpu_request,
                            &self.sandbox.sandbox_resources_cpu_limit,
                            "sandbox CPU",
                        ),
                        (
                            &self.sandbox.sandbox_resources_memory_request,
                            &self.sandbox.sandbox_resources_memory_limit,
                            "sandbox memory",
                        ),
                        (
                            &self.sandbox.resources_cpu_request,
                            &self.sandbox.resources_cpu_limit,
                            "server CPU",
                        ),
                        (
                            &self.sandbox.resources_memory_request,
                            &self.sandbox.resources_memory_limit,
                            "server memory",
                        ),
                    ] {
                        if request != limit {
                            return Err(ConfigError::Invalid(format!(
                                "K8S_COMPUTE_MODE=fargate requires equal {name} requests and limits"
                            )));
                        }
                    }
                    if self
                        .sandbox
                        .ephemeral_storage
                        .as_deref()
                        .is_none_or(|value| value.trim().is_empty())
                    {
                        return Err(ConfigError::Invalid(
                            "K8S_COMPUTE_MODE=fargate requires K8S_SANDBOX_EPHEMERAL_STORAGE"
                                .into(),
                        ));
                    }
                }
            }
            SandboxProviderType::Docker => {
                if self.docker.network.is_empty() {
                    return Err(ConfigError::Invalid(
                        "DOCKER_NETWORK cannot be empty when SANDBOX_PROVIDER=docker".into(),
                    ));
                }
                if self.docker.data_dir.is_empty() {
                    return Err(ConfigError::Invalid(
                        "DATA_DIR cannot be empty when SANDBOX_PROVIDER=docker".into(),
                    ));
                }
            }
            SandboxProviderType::Local => {}
        }

        if self.secrets.encryption_key.is_none() {
            return Err(ConfigError::Invalid(
                "SECRETS_ENCRYPTION_KEY is required".into(),
            ));
        }

        crate::declared_users::check(&self.auth)
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Config {
    /// Minimal valid config for unit tests, and for gRPC service test
    /// constructors that need a `Config` value but never read it.
    ///
    /// Public so downstream test tiers reach it via core's `test-support`
    /// feature; no shipping build enables that feature.
    pub fn test_minimal() -> Self {
        Config {
            server: ServerConfig {
                port: 8080,
                metrics_port: 9090,
                grpc_port: 50051,
                sandbox_port: None,
                worker_identity: "test-worker".into(),
            },
            sandbox_provider: SandboxProviderType::Kubernetes,
            sandbox: SandboxConfig {
                compute_mode: KubernetesComputeMode::Standard,
                namespace: "test".into(),
                image: "test:latest".into(),
                image_pull_policy: "Never".into(),
                grpc_port: 50052,
                resources_cpu_limit: "500m".into(),
                resources_memory_limit: "512Mi".into(),
                resources_cpu_request: "100m".into(),
                resources_memory_request: "128Mi".into(),
                sandbox_resources_cpu_request: "1".into(),
                sandbox_resources_cpu_limit: "4".into(),
                sandbox_resources_memory_request: "2Gi".into(),
                sandbox_resources_memory_limit: "8Gi".into(),
                ephemeral_storage: None,
                ephemeral_storage_limit: None,
                resource_ceiling: None,
                run_as_non_root: false,
                user_namespace: false,
                read_only_root: false,
                shared_data_size: "2Gi".into(),
                persist_toolchain: false,
                storage_enabled: false,
                storage_size: "1Gi".into(),
                storage_class: None,
                default_pvc_enabled: true,
                default_s3_enabled: true,
                workspace_repository_secret: None,
                workspace_repository_role_arn: None,
                node_archive_enabled: false,
                retain_storage_on_close: false,
                pod_startup_timeout_secs: 10,
                git_clone_stall_timeout_secs: None,
                task_token_keys: None,
                user_token_ttl_secs: 7 * 24 * 3600,
                bootstrap_token_ttl_secs: 1800,
                file_mount_path: "/tmp".into(),
                idle_reaper_enabled: false,
                cron_scheduler_enabled: false,
                liveness_enabled: false,
                liveness_period_secs: 15,
                liveness_timeout_secs: 10,
                liveness_failure_threshold: 20,
                idle_timeout_minutes: 15,
                idle_check_interval_secs: 300,
                close_after_settled_days: 0,
                task_retention_days: 0,
                settle_after_hours: 0,
                cold_after_hours: 0,
                orphan_gc_enabled: false,
                codex_refresher_interval_secs: 0,
                max_crash_restart_count: 5,
                node_selector: BTreeMap::new(),
                pod_annotations: BTreeMap::new(),
                turn_time_limit_minutes: 0,
                repo_instructions_max_bytes:
                    moatless_workspace_types::instructions::DEFAULT_INSTRUCTIONS_MAX_BYTES,
                task_spend_limit_usd: None,
                tolerations: vec![],
                runtime_class_name: None,
                service_account_name: None,
                default_model: None,
                default_codex_model: DEFAULT_CODEX_MODEL.to_string(),
                extra_env: vec![],
                claude_disallowed_tools: None,
                cache_host_root: "/mnt/cache".into(),
                backend_service_host: "moatless-backend".into(),
                docker_dind_image: "docker:dind".into(),
                docker_dind_storage_size: "10Gi".into(),
                docker_dind_cpu_request: "500m".into(),
                docker_dind_cpu_limit: "2".into(),
                docker_dind_memory_request: "1Gi".into(),
                docker_dind_memory_limit: "4Gi".into(),
                profiles: crate::sandbox_profiles::SandboxProfiles::default(),
                local_passthrough_env: vec![],
            },
            proxy: ProxyConfig {
                domain: None,
                protocol: "http".into(),
                traefik_auth_middleware_name: "test".into(),
                traefik_auth_middleware_namespace: "test".into(),
                traefik_entry_point: "web".into(),
                traefik_ingress_namespaces: vec!["test".into()],
            },
            docker: DockerConfig {
                network: "test-network".into(),
                image: "test-sandbox:latest".into(),
                data_dir: "/data".into(),
                container_data_dir: "/data".into(),
                backend_hostname: "moatless-backend".into(),
                enable_socket_mount: false,
                socket_path: "/var/run/docker.sock".into(),
                extra_networks: vec![],
                run_as_non_root: true,
            },
            local_sandbox: LocalSandboxConfig {
                root: "/tmp/moatless-local".into(),
                bin: "sandbox".into(),
            },
            database_url: Some("postgres://localhost/test".into()),
            database: DatabaseConfig {
                url: Some("postgres://localhost/test".into()),
                max_connections: 5,
                run_migrations: true,
            },
            event_handler_enabled: true,
            sse: SseConfig {
                broadcast_capacity: 16,
            },
            auth: AuthConfig {
                provider: AuthProvider::Local,
                github_required_org: None,
                github_pats_disabled: false,
                auth0_domain: None,
                auth0_client_id: None,
                auth0_client_secret: None,
                auth0_callback_url: None,
                auth0_audience: None,
                oidc: None,
                session_max_age_secs: 3600,
                session_absolute_age_secs: 7200,
                frontend_url: "http://localhost:3000".into(),
                csrf_trusted_origins: Vec::new(),
                cookie_domain: None,
                session_cookie_name: "test".into(),
                is_production: false,
                admin_username: "admin".into(),
                admin_email: Some("admin@example.com".into()),
                admin_password: None,
                declared_users: Vec::new(),
                declared_passwords: Default::default(),
                declared_github_apps: Vec::new(),
                break_glass_enabled: false,
                cache_ttl_secs: 0,
                session_jwt_secret: Some("test-session-secret-0123456789abcdef".into()),
                test_api_key: None,
                github_app_callback_url: None,
            },
            s3: S3Config {
                bucket_name: None,
                key_prefix: "test".into(),
                transcript_prefix: "transcripts".into(),
                workspace_prefix: "workspaces".into(),
                artifact_prefix: "artifacts".into(),
                region: "us-east-1".into(),
            },
            slack: SlackConfig {
                bot_token: None,
                signing_secret: None,
                bot_user_id: None,
            },
            github_pr: GithubPrConfig {
                webhook_secret: None,
                sender_gate: GithubSenderGate::Off,
                allowed_senders: vec![],
            },
            github_api_base: DEFAULT_GITHUB_API_BASE.to_string(),
            linear: LinearConfig {
                webhook_secret: None,
                oauth_client_id: None,
                oauth_client_secret: None,
                oauth_callback_url: None,
                api_base_url: None,
            },
            decision: DecisionConfig { provider: None },
            skill: SkillConfig { cache_ttl_secs: 60 },
            declared_plugins: vec![],
            declared_loops: None,
            declared_actions: DeclaredActions::default(),
            connections: Default::default(),
            declared_workspaces: crate::declared_workspaces::DeclaredWorkspaces::default(),
            github_proxy_policy_mode: crate::proxy_rules::ProxyPolicyMode::default(),
            github_proxy_policy_defaults: Default::default(),
            gitlab_token_to_pods: true,
            trust_linked_senders: true,
            adapter_task_visibility: moatless_types::task::Visibility::Public,
            secrets: SecretsConfig {
                encryption_key: Some("0123456789abcdef0123456789abcdef".to_string()),
                kms_key_id: None,
            },
            codex_oauth: CodexOAuthConfig {
                issuer: "https://auth.openai.com".into(),
                client_id: "test-codex-client".into(),
                refresh_url: CODEX_REFRESH_URL_DEFAULT.into(),
            },
            otel: OtelConfig {
                otlp_endpoint: None,
                sampling_ratio: 0.1,
                service_name: "test".into(),
            },
            t3_ui_rpc: T3UiRpcConfig::default(),
            feature_flags: FeatureFlags::default(),
            message_buffer: MessageBufferConfig::default(),
            http: HttpConfig::default(),
            workspace_sync: WorkspaceSyncConfig::default(),
            model_gateway: ModelGatewayConfig::default(),
            completion: None,
            agent_fallback_order: AgentFallbackOrder::default(),
            access_policies: crate::access_policies::AccessPolicies::default(),
        }
    }
}

#[cfg(test)]
mod tests;

pub use crate::workspace_sync::WorkspaceSyncConfig;
