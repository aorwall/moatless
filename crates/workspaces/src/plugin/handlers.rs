//! Plugin HTTP handlers.

use axum::Json;
use axum::extract::{Path, Query, State};

use std::sync::Arc;

use moatless_core::http_auth::AuthUser;
use moatless_types::access_control::Actor;

use super::error::PluginError;
use super::models::Plugin;
use super::operations::Plugins;
use super::schemas::{EffectivePluginResponse, PluginResponse, PluginSkillResponse};
use super::sync::PluginSyncService;
use crate::workspace::Workspaces;

/// List all plugins.
#[utoipa::path(
    get,
    path = "/api/v1/plugins",
    tag = "plugins",
    responses(
        (status = 200, description = "List of plugins", body = Vec<PluginResponse>),
        (status = 500, description = "Internal error", body = moatless_types::http::ErrorBody)
    )
)]
pub async fn list_plugins(
    State(plugins): State<Arc<Plugins>>,
    _auth: AuthUser,
) -> Result<Json<Vec<PluginResponse>>, PluginError> {
    let rows = plugins.store().list_all().await?;
    let items = rows.into_iter().map(to_response).collect();
    Ok(Json(items))
}

/// List a plugin's skills, syncing from its source first.
///
/// Goes through the same sync as task provisioning, so opening this admin view
/// both shows current skills and leaves them stored for the next task.
#[utoipa::path(
    get,
    path = "/api/v1/plugins/{id}/skills",
    tag = "plugins",
    params(("id" = String, Path, description = "Plugin ID")),
    responses(
        (status = 200, description = "The plugin's skills", body = Vec<PluginSkillResponse>),
        (status = 404, description = "Not found", body = moatless_types::http::ErrorBody),
        (status = 500, description = "Internal error", body = moatless_types::http::ErrorBody)
    )
)]
pub async fn list_plugin_skills(
    State(plugins): State<Arc<Plugins>>,
    State(plugin_sync): State<Arc<PluginSyncService>>,
    auth: AuthUser,
    Path(id): Path<String>,
) -> Result<Json<Vec<PluginSkillResponse>>, PluginError> {
    let plugin = plugins
        .store()
        .find_by_id(&id)
        .await?
        .ok_or_else(|| PluginError::NotFound(format!("Plugin '{id}' not found")))?;

    let skills = plugin_sync
        .skills(&Actor::caller(&auth.scope_context()), &plugin)
        .await?;
    Ok(Json(
        skills
            .into_iter()
            .map(|s| PluginSkillResponse {
                name: s.name,
                description: s.description,
                path: s.path,
            })
            .collect(),
    ))
}

pub use super::schemas::ActivationSubjectParams;

/// What one person actually gets: the Workspace's skill set (with no
/// `workspaceId`, `workspaceDefaults.skills`) and their own `skills` resolved
/// against each other.
///
/// The same read whoever it's asked about, so an administrator sees what a bot
/// user's records add up to for the bot, not for themselves.
#[utoipa::path(
    get,
    path = "/api/v1/plugins/effective",
    tag = "plugins",
    params(
        ("userId" = Option<uuid::Uuid>, Query, description = "Whose delivery; omit for your own"),
        ("workspaceId" = Option<String>, Query, description = "Which Workspace they are working in; omit for none in particular"),
    ),
    responses(
        (status = 200, description = "Plugins and skills that user receives", body = Vec<EffectivePluginResponse>),
        (status = 403, description = "Admin required for somebody else's delivery", body = moatless_types::http::ErrorBody),
        (status = 404, description = "No such workspace", body = moatless_types::http::ErrorBody),
        (status = 500, description = "Internal error", body = moatless_types::http::ErrorBody)
    )
)]
pub async fn list_effective_plugins(
    State(plugins): State<Arc<Plugins>>,
    State(workspaces): State<Arc<Workspaces>>,
    auth: AuthUser,
    Query(params): Query<ActivationSubjectParams>,
) -> Result<Json<Vec<EffectivePluginResponse>>, PluginError> {
    let resolved = super::activation_access::list_effective_plugins(
        &plugins,
        workspaces.store(),
        &auth.scope_context(),
        params,
    )
    .await?;
    Ok(Json(
        resolved
            .into_iter()
            .map(|(plugin, skills)| EffectivePluginResponse {
                plugin_id: plugin.id,
                plugin_name: plugin.name,
                skill_names: skills.names,
                frontload_skill_names: skills.frontloaded,
            })
            .collect(),
    ))
}

fn to_response(r: Plugin) -> PluginResponse {
    PluginResponse {
        id: r.id,
        name: r.name,
        git_url: r.git_url,
        provider: r.provider,
        source: "deployment".to_string(),
        synced_version: r.synced_version,
        disabled_at: r.disabled_at,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_plugin_still_says_where_it_came_from_for_an_older_moat() {
        let plugin = super::Plugin {
            id: "p1".to_string(),
            name: "general".to_string(),
            git_url: "https://github.com/acme/general".to_string(),
            provider: moatless_workspace_types::repository::SourceControlProviderKind::Github,
            synced_version: None,
            synced_at: None,
            disabled_at: None,
            created_at: None,
            updated_at: None,
        };
        let json = serde_json::to_value(super::to_response(plugin)).expect("serialize");
        assert_eq!(json["source"], "deployment");
    }
}
