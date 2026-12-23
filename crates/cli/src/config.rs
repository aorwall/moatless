//! Configuration from environment variables.
//!
//! Auth mode resolution, first match wins: a sandbox user token (refreshed copy
//! on disk, else the `USER_AUTH_TOKEN` baked into the pod at creation) is sent
//! as `X-User-Token`; else `MOATLESS_API_KEY` is used directly as
//! `Authorization: Bearer <key>` for non-interactive contexts; else the API key
//! comes from `~/.config/moatless/credentials.json` (set by `moat login`).

use crate::client::ClientError;
pub use crate::http_config::HttpConfig;
use moatless_workspace_types::instructions::{INSTRUCTIONS_MAX_BYTES_ENV, instructions_max_bytes};

/// Authentication mode.
#[derive(Debug, Clone)]
pub enum AuthMode {
    /// Inside a sandbox pod — sends `USER_AUTH_TOKEN` on every request.
    Sandbox {
        user_auth_token: String,
        task_id: Option<String>,
    },
    /// Standalone CLI — uses API key from credentials file.
    Standalone { api_key: Option<String> },
}

#[derive(Debug, Clone)]
pub struct Config {
    /// API URL: `MOATLESS_API_URL`, else `BACKEND_API_URL`, else the default
    /// profile's. `None` when none is set; read it through
    /// [`Config::require_api_url`].
    pub api_url: Option<String>,
    /// Authentication mode (sandbox vs standalone).
    pub auth_mode: AuthMode,
    /// What `moat login` fills its prompts from instead of asking.
    pub login: LoginEnv,
    /// The loopback port of this sandbox's own gRPC server: `GRPC_PORT`, else
    /// 50052.
    pub sandbox_grpc_port: String,
    /// The repository the caller already names for `gh` through `GH_REPO`.
    pub gh_repo: Option<String>,
    /// What finding and authenticating a spawned `gh` depends on.
    pub gh_env: GhEnv,
    /// Whether Claude Code runs this command: it sets `CLAUDECODE` in its
    /// shells, and Codex sets nothing comparable.
    pub under_claude_code: bool,
    /// How much of a cloned repository's instruction file `moat repos clone`
    /// prints, from `SANDBOX_REPO_INSTRUCTIONS_MAX_BYTES`.
    pub repo_instructions_max_bytes: usize,
    /// Every HTTP client's timeouts.
    pub http: HttpConfig,
    /// `FRONTEND_URL`, the base a task link is built on; set in a sandbox.
    pub frontend_url: Option<String>,
}

/// Set on every `gh` this CLI spawns: the `gh` paths spawned so far in this
/// chain of processes, one entry per spawn, in PATH's own format.
pub(crate) const GH_SPAWNED_ENV: &str = "MOATLESS_GH_SPAWNED";

/// Set on `git credential fill`, whose helper may run `gh`, and a `gh` shim
/// `moat gh`.
pub(crate) const GIT_CREDENTIAL_FILL_ENV: &str = "MOATLESS_GIT_CREDENTIAL_FILL";

/// The environment a spawned `gh` is found and authenticated from.
#[derive(Debug, Clone, Default)]
pub struct GhEnv {
    /// Whether `GH_TOKEN` or `GITHUB_TOKEN` holds a non-blank token. Read only
    /// off a sandbox: inside one, `gh` reaches GitHub through the backend
    /// proxy and no GitHub token is delivered to the pod.
    pub token_set: bool,
    /// `PATH`.
    pub path: std::ffi::OsString,
    /// `MOATLESS_GH_SPAWNED`; empty outside a `gh` this CLI spawned.
    pub spawned: std::ffi::OsString,
    /// Whether `MOATLESS_GIT_CREDENTIAL_FILL` is set.
    pub in_credential_fill: bool,
}

/// `moat login`'s non-interactive inputs, each `None` when unset or empty.
#[derive(Clone, Default)]
pub struct LoginEnv {
    /// `MOATLESS_EMAIL`, else `MOATLESS_USERNAME`.
    pub email: Option<String>,
    /// `MOATLESS_PASSWORD`.
    pub password: Option<String>,
}

impl std::fmt::Debug for LoginEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginEnv")
            .field("email", &self.email)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

impl Config {
    pub fn from_env() -> Self {
        let env_url = std::env::var("MOATLESS_API_URL")
            .or_else(|_| std::env::var("BACKEND_API_URL"))
            .ok();

        let api_url = env_url.filter(|url| !url.trim().is_empty()).or_else(|| {
            crate::credentials::default_profile_url()
                .and_then(|(host, url)| url.or_else(|| Some(format!("https://{host}"))))
        });

        let auth_mode = if let Some(token) = sandbox_token() {
            let task_id = std::env::var("TASK_ID").ok();
            AuthMode::Sandbox {
                user_auth_token: token,
                task_id,
            }
        } else if let Ok(env_key) = std::env::var("MOATLESS_API_KEY") {
            // Non-interactive auth (CI, scripts) — use the env key directly,
            // skipping the credentials-file lookup.
            let trimmed = env_key.trim().to_string();
            let api_key = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            };
            AuthMode::Standalone { api_key }
        } else {
            let host = api_url.as_deref().map_or_default(host_from_url);
            let api_key = crate::credentials::get_api_key(&host);
            AuthMode::Standalone { api_key }
        };

        Self {
            api_url,
            auth_mode,
            login: LoginEnv {
                email: std::env::var("MOATLESS_EMAIL")
                    .or_else(|_| std::env::var("MOATLESS_USERNAME"))
                    .ok()
                    .filter(|value| !value.is_empty()),
                password: std::env::var("MOATLESS_PASSWORD")
                    .ok()
                    .filter(|value| !value.is_empty()),
            },
            sandbox_grpc_port: std::env::var("GRPC_PORT").unwrap_or_else(|_| "50052".to_string()),
            gh_repo: std::env::var("GH_REPO")
                .ok()
                .filter(|repo| !repo.is_empty()),
            gh_env: GhEnv {
                token_set: std::env::var("GH_TOKEN").is_ok_and(|v| !v.trim().is_empty())
                    || std::env::var("GITHUB_TOKEN").is_ok_and(|v| !v.trim().is_empty()),
                path: std::env::var_os("PATH").unwrap_or_default(),
                spawned: std::env::var_os(GH_SPAWNED_ENV).unwrap_or_default(),
                in_credential_fill: std::env::var_os(GIT_CREDENTIAL_FILL_ENV).is_some(),
            },
            under_claude_code: std::env::var_os("CLAUDECODE").is_some(),
            repo_instructions_max_bytes: instructions_max_bytes(
                std::env::var(INSTRUCTIONS_MAX_BYTES_ENV).ok().as_deref(),
            ),
            http: HttpConfig::from_vars(|key| std::env::var(key).ok()),
            frontend_url: std::env::var("FRONTEND_URL")
                .ok()
                .filter(|url| !url.trim().is_empty()),
        }
    }

    /// Get the task ID (sandbox mode only).
    pub fn task_id(&self) -> Option<&str> {
        match &self.auth_mode {
            AuthMode::Sandbox { task_id, .. } => task_id.as_deref(),
            AuthMode::Standalone { .. } => None,
        }
    }

    /// Get the host portion of the API URL (for credential profiles), empty
    /// when no URL is configured.
    pub fn host(&self) -> String {
        self.api_url.as_deref().map_or_default(host_from_url)
    }

    /// The API URL, or [`ClientError::NoApiUrl`] when none is configured.
    pub fn require_api_url(&self) -> Result<&str, ClientError> {
        self.api_url.as_deref().ok_or(ClientError::NoApiUrl)
    }
}

/// Where the sandbox persists the refreshed user auth token (~15 min cycle),
/// which outlives the pod's fixed, staling `USER_AUTH_TOKEN` env. Mirrors the
/// sandbox's `RUNTIME_DIR`.
const PERSISTED_USER_TOKEN_PATH: &str = "/run/moatless/.user_auth_token";

/// The sandbox token, when one is actually present.
///
/// Prefers the on-disk refreshed copy over the pod's fixed env copy, which goes
/// stale past the token's TTL and never recovers; an env var explicitly set to
/// empty means "no credential" (relied on by the E2E suite for anonymous-reject
/// checks) and overrides any on-disk token.
pub fn sandbox_token() -> Option<String> {
    if matches!(std::env::var("USER_AUTH_TOKEN"), Ok(token) if token.trim().is_empty()) {
        return None;
    }

    persisted_sandbox_token().or_else(|| {
        std::env::var("USER_AUTH_TOKEN")
            .ok()
            .filter(|token| !token.trim().is_empty())
    })
}

/// Read the refreshed user token the sandbox persisted to disk, if any. Honors
/// a `RUNTIME_DIR` override for tests; defaults to the sandbox path.
fn persisted_sandbox_token() -> Option<String> {
    read_persisted_token(std::env::var("RUNTIME_DIR").ok().as_deref())
}

/// Load and trim the persisted token under `runtime_dir` (or the default path).
/// Returns `None` when the file is absent, unreadable, or blank.
fn read_persisted_token(runtime_dir: Option<&str>) -> Option<String> {
    let path = match runtime_dir {
        Some(dir) => format!("{}/.user_auth_token", dir.trim_end_matches('/')),
        None => PERSISTED_USER_TOKEN_PATH.to_string(),
    };
    let token = std::fs::read_to_string(path).ok()?;
    let token = token.trim().to_string();
    if token.is_empty() { None } else { Some(token) }
}

/// Extract host (with port if non-standard) from a URL.
pub fn host_from_url(url: &str) -> String {
    let without_scheme = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    without_scheme
        .split('/')
        .next()
        .unwrap_or(without_scheme)
        .to_string()
}

impl Config {
    /// The task named by this invocation's environment.
    pub fn require_task_id(&self) -> Result<String, Box<dyn std::error::Error>> {
        self.task_id()
            .map(String::from)
            .ok_or_else(|| "TASK_ID environment variable is required for this command".into())
    }
}

#[cfg(test)]
mod tests {
    use super::read_persisted_token;

    #[test]
    fn persisted_token_is_read_and_trimmed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".user_auth_token"), "  fresh-token\n").unwrap();
        assert_eq!(
            read_persisted_token(Some(dir.path().to_str().unwrap())),
            Some("fresh-token".to_string())
        );
    }

    #[test]
    fn blank_persisted_token_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".user_auth_token"), "   \n").unwrap();
        assert_eq!(
            read_persisted_token(Some(dir.path().to_str().unwrap())),
            None
        );
    }

    #[test]
    fn missing_persisted_token_is_none() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            read_persisted_token(Some(dir.path().to_str().unwrap())),
            None
        );
    }
}
