use super::activation;
use super::dao::PluginDao;
use super::error::PluginError;
use super::models::{ActivationRow, ActivationWrite, Plugin};
use super::schemas::{
    ActivationReach, ActivationSubjectParams, ClearActivationParams, SetActivationRequest,
};
use crate::workspace::dao::WorkspaceDao;
use moatless_types::access_control::ScopeContext;

type Subject = (Option<uuid::Uuid>, Option<String>);

fn ensure_admin(auth: &ScopeContext, action: &str) -> Result<(), PluginError> {
    if auth.is_admin {
        Ok(())
    } else {
        Err(PluginError::Forbidden(format!(
            "Admin role required to {action}"
        )))
    }
}

fn unknown_user_or(e: sqlx::Error, user_id: Option<uuid::Uuid>) -> PluginError {
    let violated_user_fk = matches!(
        &e,
        sqlx::Error::Database(db) if db.constraint() == Some("plugin_activations_user_id_fkey")
    );
    match (violated_user_fk, user_id) {
        (true, Some(id)) => PluginError::NotFound(format!("User '{id}' not found")),
        _ => e.into(),
    }
}

fn activation_columns(
    auth: &ScopeContext,
    reach: ActivationReach,
    user_id: Option<uuid::Uuid>,
    workspace_id: Option<String>,
) -> Result<Subject, PluginError> {
    match reach {
        ActivationReach::Everyone => Err(PluginError::BadRequest(
            "The default for everyone is declared in the deployment's plugins.repositories \
             (`activation` and `skills`), not written through the API"
                .to_string(),
        )),
        ActivationReach::Personal => {
            if workspace_id.is_some() {
                return Err(PluginError::BadRequest(
                    "workspaceId cannot be combined with the personal reach".to_string(),
                ));
            }
            Ok((Some(activation_subject(auth, user_id)?), None))
        }
        ActivationReach::Workspace => Err(PluginError::BadRequest(
            "A Workspace's records are declared in its Helm `workspaces` entry \
             (`plugins`), not written through the API"
                .to_string(),
        )),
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
            ensure_admin(auth, "act on another user's activation records")?;
            Ok(id)
        }
    }
}

/// Apply activation subject access before reading or writing records.
pub async fn set_plugin_activation(
    plugins: &dyn PluginDao,
    auth: &ScopeContext,
    id: String,
    req: SetActivationRequest,
) -> Result<ActivationRow, PluginError> {
    let (user_id, workspace_id) =
        activation_columns(auth, req.reach, req.user_id, req.workspace_id)?;

    plugins
        .find_by_id(&id)
        .await?
        .ok_or_else(|| PluginError::NotFound(format!("Plugin '{id}' not found")))?;

    let write = ActivationWrite {
        plugin_id: id,
        skill_name: req.skill_name,
        user_id,
        workspace_id,
        enabled: req.enabled,
        always: req.always,
        frontload: req.frontload,
    };
    // What is read back, not what was asked for: a flag the request left unsaid
    // keeps the value it had, and the caller is owed the record that resulted.
    let stored = match plugins.set_activation(&write).await {
        Ok(stored) => stored,
        Err(e) => return Err(unknown_user_or(e, user_id)),
    };

    Ok(stored)
}

/// Apply activation subject access before reading or writing records.
pub async fn clear_plugin_activation(
    plugins: &dyn PluginDao,
    auth: &ScopeContext,
    id: String,
    params: ClearActivationParams,
) -> Result<(), PluginError> {
    let (user_id, workspace_id) =
        activation_columns(auth, params.reach, params.user_id, params.workspace_id)?;

    let cleared = plugins
        .clear_activation(&id, params.skill_name, user_id, workspace_id.as_deref())
        .await?;
    if !cleared {
        return Err(PluginError::NotFound(
            "No activation record to clear".to_string(),
        ));
    }
    Ok(())
}

/// Apply activation subject access before reading or writing records.
pub async fn list_plugin_activations(
    plugins: &dyn PluginDao,
    auth: &ScopeContext,
    id: String,
    params: ActivationSubjectParams,
) -> Result<Vec<ActivationRow>, PluginError> {
    let subject = activation_subject(auth, params.user_id)?;
    let rows = plugins.list_activations_for(Some(subject), None).await?;

    Ok(rows.into_iter().filter(|r| r.plugin_id == id).collect())
}

/// Apply activation subject access before reading or writing records.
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

    fn forbidden(result: &Result<Subject, PluginError>) -> bool {
        matches!(result, Err(PluginError::Forbidden(_)))
    }

    fn bad_request(result: &Result<Subject, PluginError>) -> bool {
        matches!(result, Err(PluginError::BadRequest(_)))
    }

    /// The subject columns for a reach that names no workspace.
    fn columns(
        role: &str,
        reach: ActivationReach,
        user_id: Option<uuid::Uuid>,
    ) -> Result<Subject, PluginError> {
        activation_columns(&auth(role), reach, user_id, None)
    }

    #[test]
    fn a_personal_record_without_a_user_is_the_callers_own() {
        assert_eq!(
            columns("user", ActivationReach::Personal, None).ok(),
            Some((Some(CALLER), None))
        );
    }

    #[test]
    fn naming_yourself_is_the_same_as_naming_nobody() {
        assert_eq!(
            columns("user", ActivationReach::Personal, Some(CALLER)).ok(),
            Some((Some(CALLER), None)),
            "a client that fills the field in from the session must not need the admin role"
        );
    }

    #[test]
    fn an_admin_may_write_a_record_for_a_bot_user() {
        assert_eq!(
            columns("admin", ActivationReach::Personal, Some(BOT)).ok(),
            Some((Some(BOT), None)),
            "a bot never signs in, so its own records can only be written on its behalf"
        );
    }

    #[test]
    fn a_non_admin_may_not_write_a_record_for_somebody_else() {
        assert!(forbidden(&columns(
            "user",
            ActivationReach::Personal,
            Some(BOT)
        )));
    }

    #[test]
    fn not_even_an_admin_writes_the_default_for_everyone() {
        assert!(
            bad_request(&columns("admin", ActivationReach::Everyone, None)),
            "the next start would replace it with what the deployment declares"
        );
    }

    #[test]
    fn not_even_an_admin_writes_a_workspace_record() {
        assert!(
            bad_request(&activation_columns(
                &auth("admin"),
                ActivationReach::Workspace,
                None,
                Some("ws1".to_string())
            )),
            "the next start would replace it with what the Workspace entry declares"
        );
    }

    #[test]
    fn a_workspace_named_with_the_personal_reach_is_refused() {
        // Reads as "for me there", would store one that follows the person
        // everywhere.
        assert!(bad_request(&activation_columns(
            &auth("user"),
            ActivationReach::Personal,
            None,
            Some("ws1".to_string())
        )));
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
