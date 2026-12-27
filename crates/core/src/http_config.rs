//! The timeouts each HTTP integration's client is built with.
//!
//! Every bound reads `<PREFIX>_HTTP_CONNECT_TIMEOUT_SECS` and
//! `<PREFIX>_HTTP_TIMEOUT_SECS` (`_IDLE_TIMEOUT_SECS` for a stream), with the
//! prefix each field names.

use std::time::Duration;

use moatless_types::http::{HttpStreamTimeouts, HttpTimeouts};

use crate::env_reader::EnvReader;

/// HTTP client timeouts, one entry per integration whose bounds can differ.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpConfig {
    /// GitHub's REST API outside the source control driver: token checks, the
    /// PR adapter, GitHub sign-in and App installation. Prefix `GITHUB`.
    pub github: HttpTimeouts,
    /// Every Forgejo call: its source control driver's reads and access check,
    /// token validation and OAuth. Task start awaits the access check, so the
    /// total bounds a host that accepts and then stalls. Prefix `SELF_HOSTED_GIT`.
    pub self_hosted_git: HttpTimeouts,
    /// The GitHub and GitLab source control drivers: file reads, branch lists
    /// and the access check task start awaits. Prefix `GIT_CONTENT`.
    pub git_content: HttpTimeouts,
    /// Plugin archive downloads, each a whole repository. Prefix
    /// `PLUGIN_ARCHIVE`.
    pub plugin_archive: HttpTimeouts,
    /// The git proxy's upstream, whose pack streams for as long as it moves.
    /// Prefix `GIT_PROXY`.
    pub git_proxy: HttpStreamTimeouts,
    /// The GitHub API proxy's upstream, which streams a log or release asset
    /// for as long as it moves. Prefix `GITHUB_PROXY`.
    pub github_proxy: HttpStreamTimeouts,
    /// The model gateway's upstream, an SSE stream that can sit quiet while
    /// the model thinks. Prefix `MODEL_GATEWAY`.
    pub model_gateway: HttpStreamTimeouts,
    /// Linear's GraphQL and OAuth APIs. Prefix `LINEAR`.
    pub linear: HttpTimeouts,
    /// Slack's Web API. Prefix `SLACK`.
    pub slack: HttpTimeouts,
    /// OIDC and Auth0 sign-in: discovery, token exchange and user info. Prefix
    /// `IDENTITY_PROVIDER`.
    pub identity_provider: HttpTimeouts,
    /// The decision model provider. Prefix `DECISION`.
    pub decision: HttpTimeouts,
    /// Codex token refresh and device login, and the branch listing sharing
    /// that client. Prefix `CODEX`.
    pub codex: HttpTimeouts,
    /// T3 client trace batches forwarded to the OTLP collector. Prefix
    /// `CLIENT_TRACES`.
    pub client_traces: HttpTimeouts,
    /// The usage-limit hub the T3 poller reads. Prefix `USAGE_LIMITS`.
    pub usage_limits: HttpTimeouts,
    /// The completion endpoint the backend asks for task titles. Prefix
    /// `COMPLETION`.
    pub completion: HttpTimeouts,
}

impl Default for HttpConfig {
    fn default() -> Self {
        let api = timeouts(10, 30);
        Self {
            github: api,
            self_hosted_git: api,
            git_content: api,
            plugin_archive: timeouts(10, 120),
            git_proxy: stream_timeouts(10, 300),
            github_proxy: stream_timeouts(10, 300),
            model_gateway: stream_timeouts(10, 600),
            linear: api,
            slack: api,
            identity_provider: api,
            decision: api,
            codex: timeouts(10, 15),
            client_traces: timeouts(5, 5),
            usage_limits: timeouts(10, 10),
            completion: timeouts(5, 30),
        }
    }
}

impl HttpConfig {
    /// The defaults, each overridden by its variable in `var`.
    pub(crate) fn read(var: &EnvReader) -> Self {
        let d = Self::default();
        Self {
            github: timeouts_of(var, "GITHUB", d.github),
            self_hosted_git: timeouts_of(var, "SELF_HOSTED_GIT", d.self_hosted_git),
            git_content: timeouts_of(var, "GIT_CONTENT", d.git_content),
            plugin_archive: timeouts_of(var, "PLUGIN_ARCHIVE", d.plugin_archive),
            git_proxy: stream_timeouts_of(var, "GIT_PROXY", d.git_proxy),
            github_proxy: stream_timeouts_of(var, "GITHUB_PROXY", d.github_proxy),
            model_gateway: stream_timeouts_of(var, "MODEL_GATEWAY", d.model_gateway),
            linear: timeouts_of(var, "LINEAR", d.linear),
            slack: timeouts_of(var, "SLACK", d.slack),
            identity_provider: timeouts_of(var, "IDENTITY_PROVIDER", d.identity_provider),
            decision: timeouts_of(var, "DECISION", d.decision),
            codex: timeouts_of(var, "CODEX", d.codex),
            client_traces: timeouts_of(var, "CLIENT_TRACES", d.client_traces),
            usage_limits: timeouts_of(var, "USAGE_LIMITS", d.usage_limits),
            completion: timeouts_of(var, "COMPLETION", d.completion),
        }
    }
}

const fn timeouts(connect: u64, total: u64) -> HttpTimeouts {
    HttpTimeouts {
        connect: Duration::from_secs(connect),
        total: Duration::from_secs(total),
    }
}

const fn stream_timeouts(connect: u64, idle: u64) -> HttpStreamTimeouts {
    HttpStreamTimeouts {
        connect: Duration::from_secs(connect),
        idle: Duration::from_secs(idle),
    }
}

fn stream_timeouts_of(
    var: &EnvReader,
    prefix: &str,
    default: HttpStreamTimeouts,
) -> HttpStreamTimeouts {
    HttpStreamTimeouts {
        connect: secs(
            var,
            &format!("{prefix}_HTTP_CONNECT_TIMEOUT_SECS"),
            default.connect,
        ),
        idle: secs(
            var,
            &format!("{prefix}_HTTP_IDLE_TIMEOUT_SECS"),
            default.idle,
        ),
    }
}

fn timeouts_of(var: &EnvReader, prefix: &str, default: HttpTimeouts) -> HttpTimeouts {
    HttpTimeouts {
        connect: secs(
            var,
            &format!("{prefix}_HTTP_CONNECT_TIMEOUT_SECS"),
            default.connect,
        ),
        total: secs(var, &format!("{prefix}_HTTP_TIMEOUT_SECS"), default.total),
    }
}

/// `key` in whole seconds; zero keeps `default`.
fn secs(var: &EnvReader, key: &str, default: Duration) -> Duration {
    match var.number::<u64>(key) {
        Some(secs) if secs > 0 => Duration::from_secs(secs),
        _ => default,
    }
}
