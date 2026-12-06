//! The startup check that Adapter apps once stored in `adapter_apps` moved to
//! Helm's `connections`.

use moatless_core::{config::Config, db::DbPool};
use moatless_identity::adapter_apps::{DEFAULT_APP_KEY, stored_app_keys};

const MOVED_KINDS: [&str; 2] = ["slack", "linear"];

/// Fails when `adapter_apps` holds a Slack or Linear app whose key no
/// `connections` entry resolves (see `AdapterApps::app`), rather than starting
/// with the connections naming it silently unconfigured.
pub async fn require_declared_adapter_apps(
    config: &Config,
    db: &DbPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let declared = |kind: &str, key: &str| {
        config.connections.entries.iter().any(|entry| {
            entry.provider_name() == kind && (key == DEFAULT_APP_KEY || entry.key == key)
        })
    };
    let missing: Vec<String> = stored_app_keys(db)
        .await?
        .into_iter()
        .filter(|(kind, key)| MOVED_KINDS.contains(&kind.as_str()) && !declared(kind, key))
        .map(|(kind, key)| format!("{kind} `{key}`"))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(format!(
        "adapter_apps holds {} that Helm's `connections` does not declare; declare each \
         under that key, or delete its `adapter_apps` row (see \
         .agents/skills/k8s-install/references/values-schema.md)",
        missing.join(", ")
    )
    .into())
}
