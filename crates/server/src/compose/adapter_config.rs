//! Startup steps that bring stored Adapter state in line with Helm's
//! `connections`.

use moatless_adapter_model::connections::ConnectionRouting;
use moatless_adapter_pull_request::hooks::HookProvisioning;
use moatless_adapter_pull_request::webhook::BOT_USER_ID_KEY;
use moatless_core::config::Config;
use moatless_core::declared_connections::ForgejoConnection;
use moatless_ports::identity::AppCredentials;
use moatless_types::adapter::{AdapterConnection, AdapterKind};
use moatless_types::source_control::SourceControlProviderKind;
use moatless_types::user::UserRef;
use serde_json::{Value, json};

/// Renames each `previousIds` id to its key, sets the transport keys an install
/// used to persist, and starts each Forgejo organization's hook check.
///
/// `rename` is off for a shadow backend: it shares the deployment's database
/// and Forgejo organizations but not its Helm values.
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
        let Some(key) = entry.run_as.as_ref().map(UserRef::sign_in_key) else {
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
        let Some(key) = forgejo.bot.as_ref().map(|bot| bot.user.sign_in_key()) else {
            continue;
        };
        let Some(user_id) = ports.user_directory.user_id_for_sign_in_key(&key).await? else {
            return Err(format!("the forgejo bot `{key}` for {} has no user", forgejo.host).into());
        };
        ports.forgejo_instances.set_bot(&forgejo.host, &user_id);
        if rename {
            reconcile_forgejo_hooks(config, ports, forgejo, user_id.clone());
        }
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

/// Recreates each of `forgejo`'s organization hooks that is not signed with
/// its declared secret, in the background: an unreachable instance is logged
/// rather than holding up startup.
fn reconcile_forgejo_hooks(
    config: &Config,
    ports: &crate::compose::Ports,
    forgejo: &ForgejoConnection,
    bot_user_id: String,
) {
    let hooks = HookProvisioning::new(ports.source_control.clone());
    let base_url = forgejo
        .webhook_base_url
        .clone()
        .unwrap_or_else(|| config.auth.frontend_url.clone());
    let forgejo = forgejo.clone();
    tokio::spawn(async move {
        for org in &forgejo.organizations {
            match hooks
                .reconcile(
                    SourceControlProviderKind::Forgejo,
                    &forgejo.host,
                    &bot_user_id,
                    org,
                    &base_url,
                    &forgejo.webhook_secret,
                )
                .await
            {
                Ok(done) => tracing::info!(
                    host = %forgejo.host,
                    org,
                    hook_id = done.hook.id,
                    created = done.created,
                    deleted = done.deleted,
                    active = done.hook.active,
                    "Checked the Forgejo organization hook"
                ),
                Err(error) => tracing::warn!(
                    host = %forgejo.host,
                    org,
                    %error,
                    "Failed to check the Forgejo organization hook"
                ),
            }
        }
    });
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
