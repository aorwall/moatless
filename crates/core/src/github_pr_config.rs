//! The GitHub PR adapter's settings, read from `GITHUB_*` env vars by
//! [`crate::config::Config::from_env`].

use std::fmt;

use crate::config::ConfigError;

/// GitHub PR adapter settings.
///
/// Implements a custom `Debug` to redact secrets.
#[derive(Clone)]
pub struct GithubPrConfig {
    /// Global webhook secret for verifying GitHub webhook signatures.
    pub webhook_secret: Option<String>,
    /// `GITHUB_SENDER_GATE`: which event senders the GitHub adapter admits.
    pub sender_gate: GithubSenderGate,
    /// `GITHUB_ALLOWED_SENDERS`: GitHub logins [`GithubSenderGate::Linked`]
    /// admits without a link to a Moatless user, such as `renovate[bot]`.
    pub allowed_senders: Vec<String>,
}

/// Which senders' GitHub webhooks the adapter admits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GithubSenderGate {
    /// Every sender; only a Loop's `ignored_senders` filters.
    #[default]
    Off,
    /// Only a sender whose login is linked to a Moatless user or listed in
    /// [`GithubPrConfig::allowed_senders`].
    Linked,
}

/// Unset or empty is `off`. A typo fails the load: read as the default, it
/// would admit every sender a deployment asked to gate.
pub(crate) fn parse_github_sender_gate(raw: Option<&str>) -> Result<GithubSenderGate, ConfigError> {
    match raw.map(str::trim).filter(|r| !r.is_empty()) {
        None | Some("off") => Ok(GithubSenderGate::Off),
        Some("linked") => Ok(GithubSenderGate::Linked),
        Some(other) => Err(ConfigError::Invalid(format!(
            "GITHUB_SENDER_GATE: `{other}` is neither `off` nor `linked`"
        ))),
    }
}

impl fmt::Debug for GithubPrConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GithubPrConfig")
            .field(
                "webhook_secret",
                &self.webhook_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("sender_gate", &self.sender_gate)
            .field("allowed_senders", &self.allowed_senders)
            .finish()
    }
}
