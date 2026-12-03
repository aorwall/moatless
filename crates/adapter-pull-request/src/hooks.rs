//! Installing a driver-read provider's webhook as its instance bot, and the
//! connection that verifies it.

use std::sync::Arc;

use moatless_adapter_model::connections::ConnectionRouting;
use moatless_adapter_model::error::{AdapterError, SharedAdapterError};
use moatless_ports::source_control::{HookTarget, InstalledHook};
use moatless_source_control::SourceControlDrivers;
use moatless_types::access_control::{Actor, Scope};
use moatless_types::adapter::{AdapterConnection, AdapterKind};
use moatless_types::source_control::{SourceControlProviderKind, SourceControlRepo};

use super::webhook::BOT_USER_ID_KEY;

/// The `connection_kind` of a connection keyed by an instance's host.
pub const INSTANCE_CONNECTION: &str = "instance";

/// What [`HookProvisioning::install`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookInstallation {
    pub hook: InstalledHook,
    /// `false` when a hook already delivered to the same URL.
    pub created: bool,
    pub connection_id: String,
}

/// Installs webhooks and keeps each instance's connection in step with them.
pub struct HookProvisioning {
    connections: Arc<ConnectionRouting>,
    drivers: Arc<SourceControlDrivers>,
}

impl HookProvisioning {
    pub fn new(connections: Arc<ConnectionRouting>, drivers: Arc<SourceControlDrivers>) -> Self {
        Self {
            connections,
            drivers,
        }
    }

    /// Make `bot_user_id` the instance bot of `host` and install a hook on
    /// `target` delivering to `{base_url}/api/v1/adapters/{provider}/{host}/webhook`,
    /// signed with the connection's secret. Idempotent: a hook already
    /// delivering there is kept.
    pub async fn install(
        &self,
        provider: SourceControlProviderKind,
        host: &str,
        bot_user_id: &str,
        target: &HookTarget,
        base_url: &str,
        created_by: &str,
    ) -> Result<HookInstallation, AdapterError> {
        let host = host.to_ascii_lowercase();
        let kind = AdapterKind::parse(provider.as_str()).ok_or_else(|| {
            SharedAdapterError::BadRequest(format!("{provider} has no connection kind"))
        })?;
        let driver = self
            .drivers
            .for_host(provider, &host)
            .await
            .map_err(|e| SharedAdapterError::AdapterApi(e.to_string()))?;
        let events = driver.events.clone().ok_or_else(|| {
            SharedAdapterError::BadRequest(format!("{provider} webhooks are not read"))
        })?;
        let existing = self
            .connections
            .by_scope_value(kind.as_str(), &host)
            .await
            .map_err(SharedAdapterError::from)?;
        let had_secret = existing
            .as_ref()
            .is_some_and(|c| c.webhook_secret.is_some());
        let mut connection = existing.unwrap_or_else(|| {
            let now = chrono::Utc::now();
            AdapterConnection {
                id: format!("conn_{}", uuid::Uuid::new_v4()),
                adapter_kind: kind,
                connection_kind: INSTANCE_CONNECTION.to_string(),
                scope_value: host.clone(),
                credential_ref: None,
                webhook_secret: None,
                transport_config: serde_json::json!({}),
                created_by: created_by.to_string(),
                scope: Scope::Global,
                owner_user_id: None,
                created_at: now,
                updated_at: now,
            }
        });
        let secret = connection.webhook_secret.clone().unwrap_or_else(new_secret);

        let token_repo = match target {
            HookTarget::Repository(repo) => repo.clone(),
            HookTarget::Organization(org) => SourceControlRepo::new(provider, &host, org, ""),
        };
        let token = driver
            .credentials
            .token(&Actor::of(bot_user_id), &token_repo)
            .await
            .map_err(|e| {
                SharedAdapterError::BadRequest(format!(
                    "the bot has no {provider} token for {host}: {e}"
                ))
            })?;
        let url = format!(
            "{}/api/v1/adapters/{provider}/{host}/webhook",
            base_url.trim_end_matches('/')
        );
        let found = events
            .hooks(target, &token)
            .await
            .map_err(|e| SharedAdapterError::AdapterApi(e.to_string()))?
            .into_iter()
            .find(|hook| hook.url == url);
        if found.is_some() && !had_secret {
            // Its secret is not this one, so every delivery would be refused.
            return Err(SharedAdapterError::Conflict(format!(
                "a hook already delivers to {url} with a secret Moatless never held; delete it on {host} and run this again"
            ))
            .into());
        }

        connection.webhook_secret = Some(secret.clone());
        if !connection.transport_config.is_object() {
            connection.transport_config = serde_json::json!({});
        }
        connection.transport_config[BOT_USER_ID_KEY] = serde_json::json!(bot_user_id);
        let connection = self
            .connections
            .install(&connection)
            .await
            .map_err(SharedAdapterError::from)?;

        let (hook, created) = match found {
            Some(hook) => (hook, false),
            None => (
                events
                    .install_hook(target, &url, &secret, &token)
                    .await
                    .map_err(|e| SharedAdapterError::AdapterApi(e.to_string()))?,
                true,
            ),
        };
        Ok(HookInstallation {
            hook,
            created,
            connection_id: connection.id,
        })
    }
}

/// 32 random bytes as hex.
fn new_secret() -> String {
    let bytes: [u8; 32] = rand::random();
    hex::encode(bytes)
}
