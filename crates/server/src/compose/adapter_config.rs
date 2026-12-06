//! Startup steps that bring stored Adapter state in line with Helm's
//! `connections`.

use moatless_adapter_model::connections::ConnectionRouting;
use moatless_adapter_pull_request::webhook::BOT_USER_ID_KEY;
use moatless_core::declared_connections::UserRef;
use moatless_core::{config::Config, db::DbPool};
use moatless_identity::adapter_apps::{DEFAULT_APP_KEY, stored_app_keys};
use moatless_ports::identity::AppCredentials;
use moatless_types::adapter::{AdapterConnection, AdapterKind};
use serde_json::{Value, json};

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

/// Brings the declared connections to where the rows they replaced stood:
/// renames each `previousIds` entry in the tables naming a connection id, then
/// sets the transport keys an install used to persist.
///
/// `rename` is off for a shadow backend, which shares the deployment's
/// database but not its Helm values.
pub async fn prepare_declared_connections(
    config: &Config,
    ports: &crate::compose::Ports,
    rename: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let routing = &ports.connection_routing;
    if rename {
        let mut renamed = 0;
        for entry in &config.connections.entries {
            for previous in &entry.previous_ids {
                renamed += ports
                    .loop_graph
                    .rename_connection(previous, &entry.key)
                    .await?;
                renamed += routing.rename_events(previous, &entry.key).await?;
            }
        }
        if renamed > 0 {
            tracing::info!(
                renamed,
                "Rewrote previous connection ids to their Helm keys"
            );
        }
    }
    for entry in &config.connections.entries {
        let Some(key) = entry.run_as.as_ref().and_then(UserRef::sign_in_key) else {
            continue;
        };
        let Some(user_id) = ports.user_directory.user_id_for_sign_in_key(&key).await? else {
            return Err(
                format!("the runAs `{key}` of connection {} has no user", entry.key).into(),
            );
        };
        routing.set_run_as(&entry.key, &user_id);
    }
    for (_, forgejo) in config.connections.forgejo() {
        let Some(key) = forgejo.bot.as_ref().and_then(|bot| bot.user.sign_in_key()) else {
            continue;
        };
        let Some(user_id) = ports.user_directory.user_id_for_sign_in_key(&key).await? else {
            return Err(format!("the forgejo bot `{key}` for {} has no user", forgejo.host).into());
        };
        install_transport(
            routing,
            AdapterKind::Forgejo,
            &forgejo.host,
            json!({ BOT_USER_ID_KEY: user_id }),
        )
        .await?;
    }
    linear_agent_viewer(ports).await
}

/// The Linear install's app user, which session handling compares delegates
/// against. Absent until the workspace is installed.
async fn linear_agent_viewer(
    ports: &crate::compose::Ports,
) -> Result<(), Box<dyn std::error::Error>> {
    let token = ports.harness_credentials.app_token("linear").await?;
    let Some(metadata) = token.and_then(|token| token.metadata) else {
        return Ok(());
    };
    let (Some(org), Some(viewer)) = (
        metadata.get("organization_id").and_then(Value::as_str),
        metadata.get("agent_viewer_id").and_then(Value::as_str),
    ) else {
        return Ok(());
    };
    if ports
        .connection_routing
        .by_scope_value(AdapterKind::Linear.as_str(), org)
        .await?
        .is_none()
    {
        tracing::warn!(
            org,
            "The installed Linear workspace is not declared in `connections`"
        );
        return Ok(());
    }
    install_transport(
        &ports.connection_routing,
        AdapterKind::Linear,
        org,
        json!({ "agent_viewer_id": viewer }),
    )
    .await
}

async fn install_transport(
    routing: &ConnectionRouting,
    adapter_kind: AdapterKind,
    account: &str,
    transport_config: Value,
) -> Result<(), Box<dyn std::error::Error>> {
    let now = chrono::Utc::now();
    routing
        .install(&AdapterConnection {
            id: String::new(),
            adapter_kind,
            connection_kind: String::new(),
            scope_value: account.to_string(),
            credential_ref: None,
            webhook_secret: None,
            transport_config,
            created_by: String::new(),
            scope: moatless_types::access_control::Scope::Global,
            owner_user_id: None,
            created_at: now,
            updated_at: now,
        })
        .await?;
    Ok(())
}
