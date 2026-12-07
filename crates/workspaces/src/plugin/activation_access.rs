use super::activation::{self, Activation, Reach};
use super::error::PluginError;
use super::models::Plugin;
use super::schemas::ActivationSubjectParams;
use crate::workspace::dao::WorkspaceDao;
use moatless_types::access_control::ScopeContext;

fn ensure_admin(auth: &ScopeContext, action: &str) -> Result<(), PluginError> {
    if auth.is_admin {
        Ok(())
    } else {
        Err(PluginError::Forbidden(format!(
            "Admin role required to {action}"
        )))
    }
}

async fn visible_workspace(
    workspaces: &dyn WorkspaceDao,
    auth: &ScopeContext,
    workspace_id: Option<String>,
) -> Result<Option<String>, PluginError> {
    let Some(id) = workspace_id else {
        return Ok(None);
    };
    workspaces
        .find_by_id(&id, &auth.clone())
        .await?
        .ok_or_else(|| PluginError::NotFound(format!("Workspace '{id}' not found")))?;
    Ok(Some(id))
}

fn activation_subject(
    auth: &ScopeContext,
    user_id: Option<uuid::Uuid>,
) -> Result<uuid::Uuid, PluginError> {
    let caller = uuid::Uuid::parse_str(&auth.user_id)
        .map_err(|_| PluginError::Forbidden("Invalid caller identity".to_string()))?;
    match user_id {
        None => Ok(caller),
        Some(id) if id == caller => Ok(id),
        Some(id) => {
            ensure_admin(auth, "read another user's activation records")?;
            Ok(id)
        }
    }
}

/// The declared records for everyone and for one person that name plugin
/// `id`, with that person.
pub async fn list_plugin_activations(
    plugins: &crate::plugin::Plugins,
    auth: &ScopeContext,
    id: String,
    params: ActivationSubjectParams,
) -> Result<(uuid::Uuid, Vec<Activation>), PluginError> {
    let subject = activation_subject(auth, params.user_id)?;
    let plugin = plugins
        .store()
        .find_by_id(&id)
        .await?
        .ok_or_else(|| PluginError::NotFound(format!("Plugin '{id}' not found")))?;
    let plugin = std::slice::from_ref(&plugin);
    let catalog = plugins.catalog();
    let mut records =
        super::declared::activations(plugin, catalog.everyone_plugin_records(), Reach::Everyone);
    if let Some(personal) = catalog.personal_plugin_records(subject) {
        records.extend(super::declared::activations(
            plugin,
            &personal,
            Reach::Personal,
        ));
    }
    Ok((subject, records))
}

/// Apply activation subject access before resolving what someone gets.
pub async fn list_effective_plugins(
    plugins: &crate::plugin::Plugins,
    workspaces: &dyn WorkspaceDao,
    auth: &ScopeContext,
    params: ActivationSubjectParams,
) -> Result<Vec<(Plugin, activation::PickedSkills)>, PluginError> {
    let subject = activation_subject(auth, params.user_id)?;
    let declared = match visible_workspace(workspaces, auth, params.workspace_id).await? {
        Some(id) => workspaces.declared_plugins(&id),
        None => None,
    };
    let resolved = activation::resolve_for(plugins, Some(subject), declared.as_ref()).await?;

    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CALLER: uuid::Uuid = uuid::Uuid::from_u128(1);
    const BOT: uuid::Uuid = uuid::Uuid::from_u128(2);

    fn auth(role: &str) -> ScopeContext {
        ScopeContext::new(CALLER.to_string(), role == "admin")
    }

    #[test]
    fn reading_somebody_elses_records_needs_the_admin_role() {
        assert!(activation_subject(&auth("user"), Some(BOT)).is_err());
        assert_eq!(
            activation_subject(&auth("admin"), Some(BOT)).ok(),
            Some(BOT)
        );
        assert_eq!(activation_subject(&auth("user"), None).ok(), Some(CALLER));
    }
}
