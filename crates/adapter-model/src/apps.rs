//! The deployment-wide Adapter app, and the seam an Adapter reads it through.
//!
//! An Adapter needs one thing from the app: the secrets and settings Helm's
//! `connections` declares under its `app_key`. What the Adapter makes of them
//! — a bot token, a signing secret, an OAuth client pair — is that Adapter's
//! own shape, so each one reads the fields it needs out of
//! [`AdapterAppSecrets`].

use std::collections::HashMap;

use async_trait::async_trait;
use moatless_types::store::StoreError;
use serde_json::Value;

/// The app a deployment gets when it names no `app_key`.
pub const DEFAULT_APP_KEY: &str = "default";

/// The app key a connection's transport config names, or [`DEFAULT_APP_KEY`].
#[must_use]
pub fn app_key_from_transport_config(transport_config: &Value) -> &str {
    transport_config
        .get("app_key")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(DEFAULT_APP_KEY)
}

/// One declared Adapter app, with its secrets resolved.
#[derive(Clone, Debug)]
pub struct AdapterAppSecrets {
    /// The key that selects this app among the ones declared for its provider.
    pub app_key: String,
    /// The resolved secret values, by name.
    pub secrets: HashMap<String, String>,
    /// The non-secret half of the app's configuration.
    pub config: Value,
}

impl AdapterAppSecrets {
    /// A resolved secret by name.
    #[must_use]
    pub fn secret(&self, name: &str) -> Option<String> {
        self.secrets.get(name).cloned()
    }

    /// A string setting from the non-secret half.
    #[must_use]
    pub fn setting(&self, name: &str) -> Option<String> {
        self.config
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_string)
    }
}

/// The declared Adapter apps, narrowed to the one read an Adapter makes.
#[async_trait]
pub trait AdapterAppReader: Send + Sync {
    /// The app of this kind declared under `app_key`, or `None` when the
    /// deployment declares none.
    async fn app(
        &self,
        adapter_kind: &str,
        app_key: &str,
    ) -> Result<Option<AdapterAppSecrets>, StoreError>;
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_APP_KEY, app_key_from_transport_config};

    #[test]
    fn transport_config_app_key_defaults_when_absent_or_blank() {
        assert_eq!(
            app_key_from_transport_config(&serde_json::json!({})),
            DEFAULT_APP_KEY
        );
        assert_eq!(
            app_key_from_transport_config(&serde_json::json!({ "app_key": "   " })),
            DEFAULT_APP_KEY
        );
        assert_eq!(
            app_key_from_transport_config(&serde_json::json!({ "app_key": "enterprise" })),
            "enterprise"
        );
    }
}
