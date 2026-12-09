//! The completion endpoint's settings, parsed from the values `Config` reads.

use std::fmt;

use crate::model_gateway_config::ModelGatewayConfig;

/// The model a completion asks for on the hub when `COMPLETION_MODEL` is unset.
pub const DEFAULT_COMPLETION_MODEL: &str = "claude-sonnet-5-5";

/// The model a completion asks OpenAI for when `COMPLETION_MODEL` is unset:
/// OpenAI serves no Claude model.
pub const DEFAULT_OPENAI_COMPLETION_MODEL: &str = "gpt-5-mini";

/// The OpenAI API root.
pub const OPENAI_API_BASE: &str = "https://api.openai.com/v1";

/// An OpenAI-compatible chat completions endpoint the backend calls itself,
/// outside any agent. Implements a custom `Debug` to redact the key.
#[derive(Clone, PartialEq, Eq)]
pub struct CompletionConfig {
    /// The API root the `/chat/completions` path is appended to, without a
    /// trailing `/`.
    pub base_url: String,
    pub api_key: String,
    /// Env `COMPLETION_MODEL`.
    pub model: String,
}

impl fmt::Debug for CompletionConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompletionConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &"[REDACTED]")
            .field("model", &self.model)
            .finish()
    }
}

impl CompletionConfig {
    /// The hub when the model gateway has one, else OpenAI when
    /// `OPENAI_API_KEY` is set, else `None`, which disables completions. An
    /// empty value counts as unset: docker-compose passes `${VAR:-}` as `""`.
    pub(crate) fn parse(
        gateway: &ModelGatewayConfig,
        openai_api_key: Option<String>,
        openai_base_url: Option<String>,
        model: Option<String>,
    ) -> Option<Self> {
        let set = |value: Option<String>| {
            value
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let model = set(model);
        let hub = gateway.hub_url.as_deref().zip(set(gateway.hub_key.clone()));
        if let Some((hub_url, hub_key)) = hub {
            return Some(Self {
                base_url: format!("{}/v1", hub_url.trim_end_matches('/')),
                api_key: hub_key,
                model: model.unwrap_or_else(|| DEFAULT_COMPLETION_MODEL.to_string()),
            });
        }
        let api_key = set(openai_api_key)?;
        Some(Self {
            base_url: set(openai_base_url).map_or_else(
                || OPENAI_API_BASE.to_string(),
                |url| url.trim_end_matches('/').to_string(),
            ),
            api_key,
            model: model.unwrap_or_else(|| DEFAULT_OPENAI_COMPLETION_MODEL.to_string()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hub() -> ModelGatewayConfig {
        ModelGatewayConfig {
            hub_url: Some("http://hub:8317".into()),
            hub_key: Some("hub-key".into()),
        }
    }

    #[test]
    fn the_hub_wins_and_defaults_to_sonnet() {
        let config = CompletionConfig::parse(&hub(), Some("sk-openai".into()), None, None).unwrap();
        assert_eq!(config.base_url, "http://hub:8317/v1");
        assert_eq!(config.api_key, "hub-key");
        assert_eq!(config.model, DEFAULT_COMPLETION_MODEL);
    }

    #[test]
    fn openai_is_used_without_a_hub() {
        let config = CompletionConfig::parse(
            &ModelGatewayConfig::default(),
            Some("sk-openai".into()),
            None,
            None,
        )
        .unwrap();
        assert_eq!(config.base_url, OPENAI_API_BASE);
        assert_eq!(config.model, DEFAULT_OPENAI_COMPLETION_MODEL);
    }

    #[test]
    fn the_model_and_base_url_are_overridable() {
        let config = CompletionConfig::parse(
            &ModelGatewayConfig::default(),
            Some("sk".into()),
            Some("https://proxy.example/v1/".into()),
            Some("gpt-test".into()),
        )
        .unwrap();
        assert_eq!(config.base_url, "https://proxy.example/v1");
        assert_eq!(config.model, "gpt-test");
    }

    #[test]
    fn nothing_configured_disables_completions() {
        let none = ModelGatewayConfig::default();
        assert_eq!(CompletionConfig::parse(&none, None, None, None), None);
        assert_eq!(
            CompletionConfig::parse(&none, Some("  ".into()), None, None),
            None
        );
        let keyless_hub = ModelGatewayConfig {
            hub_url: Some("http://hub".into()),
            hub_key: None,
        };
        assert_eq!(
            CompletionConfig::parse(&keyless_hub, None, None, None),
            None
        );
    }

    #[test]
    fn debug_redacts_the_key() {
        let config = CompletionConfig::parse(&hub(), None, None, None).unwrap();
        assert!(!format!("{config:?}").contains("hub-key"));
    }
}
