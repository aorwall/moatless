use std::fmt;

/// Slack adapter settings.
///
/// Implements a custom `Debug` to redact secrets.
#[derive(Clone, Default)]
pub struct SlackConfig {
    /// Slack bot token
    pub bot_token: Option<String>,
    /// Slack signing secret for webhook verification
    pub signing_secret: Option<String>,
    /// Slack bot user ID for filtering own messages
    pub bot_user_id: Option<String>,
}

impl fmt::Debug for SlackConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SlackConfig")
            .field("bot_token", &self.bot_token.as_ref().map(|_| "[REDACTED]"))
            .field(
                "signing_secret",
                &self.signing_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("bot_user_id", &self.bot_user_id)
            .finish()
    }
}
