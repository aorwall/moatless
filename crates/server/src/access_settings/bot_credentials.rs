//! An admin setting the provider credential a bot user acts with.
//!
//! A bot cannot sign in to connect a provider itself, so its tasks hold no
//! credential until an admin sets one here. Each provider is one
//! [`BotCredentialProvider`] variant and one arm per operation below; the
//! route and the CLI take the provider as data.

use std::sync::Arc;

use moatless_access::Operation;
use moatless_core::decision_log::SandboxCaller;
use moatless_core::http_auth::AuthUser;
use moatless_identity::forgejo::{ForgejoAccess, ForgejoInstances, ForgejoProviderTokenStatus};
use moatless_identity::git_host_access::GitHostPrincipal;
use moatless_ports::identity::UserResolver;
use moatless_types::access_control::ScopeContext;
use tracing::info;

use crate::access_settings::error::AccessSettingsError;
use crate::access_settings::schemas::{
    BotCredentialProvider, BotProviderTokenStatusResponse, SaveBotProviderTokenRequest,
};

/// Reads and writes a bot user's provider credentials.
#[derive(Clone)]
pub struct BotCredentials {
    users: Arc<dyn UserResolver>,
    forgejo: Arc<ForgejoAccess>,
    forgejo_instances: Arc<ForgejoInstances>,
}

impl BotCredentials {
    pub(crate) fn new(
        users: Arc<dyn UserResolver>,
        forgejo: Arc<ForgejoAccess>,
        forgejo_instances: Arc<ForgejoInstances>,
    ) -> Self {
        Self {
            users,
            forgejo,
            forgejo_instances,
        }
    }

    pub async fn status(
        &self,
        auth: &AuthUser,
        sandbox: Option<&SandboxCaller>,
        user: &str,
        provider: BotCredentialProvider,
        host: Option<&str>,
    ) -> Result<BotProviderTokenStatusResponse, AccessSettingsError> {
        let bot = bot_principal(auth, sandbox, self.users.as_ref(), user).await?;
        match provider {
            BotCredentialProvider::Forgejo => {
                let host = required_host(provider, host)?;
                Ok(forgejo_status(
                    self.forgejo.status(&bot.user_id, host).await?,
                ))
            }
        }
    }

    pub async fn save(
        &self,
        auth: &AuthUser,
        sandbox: Option<&SandboxCaller>,
        user: &str,
        provider: BotCredentialProvider,
        request: SaveBotProviderTokenRequest,
    ) -> Result<BotProviderTokenStatusResponse, AccessSettingsError> {
        let bot = bot_principal(auth, sandbox, self.users.as_ref(), user).await?;
        let status = match provider {
            BotCredentialProvider::Forgejo => {
                let host = required_host(provider, request.host.as_deref())?;
                refuse_declared_bot(&self.forgejo_instances, host, &bot.user_id)?;
                forgejo_status(
                    self.forgejo
                        .save_personal_access_token(&bot, host, request.token)
                        .await?,
                )
            }
        };
        info!(
            admin_id = %auth.user_id,
            bot_user_id = %bot.user_id,
            provider = provider.as_str(),
            host = status.host.as_deref(),
            "Set a bot user's provider token"
        );
        Ok(status)
    }

    pub async fn remove(
        &self,
        auth: &AuthUser,
        sandbox: Option<&SandboxCaller>,
        user: &str,
        provider: BotCredentialProvider,
        host: Option<&str>,
    ) -> Result<BotProviderTokenStatusResponse, AccessSettingsError> {
        let bot = bot_principal(auth, sandbox, self.users.as_ref(), user).await?;
        let status = match provider {
            BotCredentialProvider::Forgejo => {
                let host = required_host(provider, host)?;
                forgejo_status(self.forgejo.disconnect(&bot.user_id, host).await?)
            }
        };
        info!(
            admin_id = %auth.user_id,
            bot_user_id = %bot.user_id,
            provider = provider.as_str(),
            host = status.host.as_deref(),
            "Removed a bot user's provider token"
        );
        Ok(status)
    }
}

/// The bot `reference` names, as the principal its credential is written for.
///
/// Admin only, and only a bot: a person connects their own account in
/// Settings, so an admin's token set here would act under the person's name
/// rather than the account that owns the token. A task token also needs
/// [`sandbox_granted`].
async fn bot_principal(
    auth: &AuthUser,
    sandbox: Option<&SandboxCaller>,
    users: &dyn UserResolver,
    reference: &str,
) -> Result<GitHostPrincipal, AccessSettingsError> {
    if !auth.scope_context().is_admin {
        return Err(AccessSettingsError::AuthForbidden);
    }
    sandbox_granted(auth, sandbox)?;
    let user = users
        .run_as_target(reference)
        .await
        .map_err(AccessSettingsError::Store)?
        .ok_or_else(|| AccessSettingsError::NotFound(format!("No user '{reference}'")))?;
    if !user.is_bot {
        return Err(AccessSettingsError::BadRequest(format!(
            "'{}' is not a bot user; a person connects providers in their own Settings",
            user.login
        )));
    }
    let user_id = user.id.to_string();
    Ok(GitHostPrincipal {
        scope_context: ScopeContext::user(user_id.clone()),
        user_id,
    })
}

/// Refuses a task token whose Task access does not grant
/// [`Operation::BotCredential`]. Enforced here rather than logged as the REST
/// gate's verdicts are: the sandbox listener passes this route on to it.
fn sandbox_granted(
    auth: &AuthUser,
    sandbox: Option<&SandboxCaller>,
) -> Result<(), AccessSettingsError> {
    let Some(sandbox_id) = auth.sandbox_id.as_deref() else {
        return Ok(());
    };
    // No caller: the middleware could not read this Sandbox's access.
    let caller = sandbox
        .filter(|caller| caller.sandbox_id == sandbox_id)
        .ok_or_else(|| {
            AccessSettingsError::Forbidden("this task's access could not be read".to_string())
        })?;
    caller
        .enforce("rest", Operation::BotCredential)
        .map(|_| ())
        .map_err(|refusal| AccessSettingsError::Forbidden(refusal.reason.to_string()))
}

/// Refuses a token for `host`'s declared bot: its `bot.tokenSecretRef` is read
/// before any stored token, so one saved here would never be used.
fn refuse_declared_bot(
    instances: &ForgejoInstances,
    host: &str,
    user_id: &str,
) -> Result<(), AccessSettingsError> {
    if instances.is_bot(host, user_id) {
        return Err(AccessSettingsError::BadRequest(format!(
            "This user is {host}'s declared Forgejo bot; its token is the connection's \
             bot.tokenSecretRef in Helm"
        )));
    }
    Ok(())
}

/// `host`, for a provider whose credentials are kept per instance.
fn required_host(
    provider: BotCredentialProvider,
    host: Option<&str>,
) -> Result<&str, AccessSettingsError> {
    host.filter(|host| !host.trim().is_empty()).ok_or_else(|| {
        AccessSettingsError::BadRequest(format!(
            "A {} credential is kept per instance; name its host",
            provider.as_str()
        ))
    })
}

fn forgejo_status(status: ForgejoProviderTokenStatus) -> BotProviderTokenStatusResponse {
    BotProviderTokenStatusResponse {
        provider: BotCredentialProvider::Forgejo,
        host: Some(status.host),
        connected: status.connected,
        auth_method: status.auth_method,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moatless_ports::identity::{MockUserResolver, RunAsUser};

    fn caller(role: &str) -> AuthUser {
        AuthUser {
            user_id: uuid::Uuid::new_v4(),
            login: "caller".to_string(),
            provider: Some("local".to_string()),
            role: Some(role.to_string()),
            task_id: None,
            sandbox_id: None,
            is_agent_context: false,
            clearance: moatless_types::access_control::Clearance::Unnarrowed,
        }
    }

    fn resolving(user: Option<RunAsUser>) -> MockUserResolver {
        let mut users = MockUserResolver::new();
        users
            .expect_run_as_target()
            .returning(move |_| Ok(user.clone()));
        users
    }

    fn user(is_bot: bool) -> RunAsUser {
        RunAsUser {
            id: uuid::Uuid::new_v4(),
            login: if is_bot {
                "soap-agentops[bot]"
            } else {
                "alice"
            }
            .to_string(),
            is_bot,
        }
    }

    #[tokio::test]
    async fn a_bot_credential_is_written_as_the_bot_not_the_admin() {
        let bot = user(true);
        let principal = bot_principal(&caller("admin"), None, &resolving(Some(bot.clone())), "bot")
            .await
            .expect("an admin may set a bot's credential");

        assert_eq!(principal.user_id, bot.id.to_string());
        assert_eq!(principal.scope_context.user_id, bot.id.to_string());
        assert!(!principal.scope_context.is_admin);
    }

    fn task(credentials: serde_json::Value) -> SandboxCaller {
        let stored = serde_json::json!({
            "version": 1,
            "fromPolicy": true,
            "levers": {"credentials": credentials},
        });
        SandboxCaller {
            sandbox_id: "sbx".to_string(),
            access: Arc::new(
                moatless_access::TaskAccess::from_stored(&stored).expect("a stored access"),
            ),
        }
    }

    fn task_token(role: &str) -> AuthUser {
        AuthUser {
            sandbox_id: Some("sbx".to_string()),
            is_agent_context: true,
            ..caller(role)
        }
    }

    #[test]
    fn a_task_sets_a_bot_credential_only_when_its_access_grants_it() {
        let granted = task(serde_json::json!(["botProviderTokens"]));
        let auth = task_token("admin");
        assert!(sandbox_granted(&auth, Some(&granted)).is_ok());

        let refused = |sandbox: Option<&SandboxCaller>| {
            matches!(
                sandbox_granted(&auth, sandbox),
                Err(AccessSettingsError::Forbidden(_))
            )
        };
        assert!(refused(Some(&task(serde_json::json!([])))));
        assert!(refused(None), "an unread access refuses");
        let other = SandboxCaller {
            sandbox_id: "other".to_string(),
            ..granted.clone()
        };
        assert!(
            refused(Some(&other)),
            "another sandbox's access grants nothing"
        );
    }

    #[tokio::test]
    async fn a_granted_task_still_needs_an_admin_owner() {
        let mut users = MockUserResolver::new();
        users.expect_run_as_target().never();
        let granted = task(serde_json::json!(["botProviderTokens"]));
        assert!(matches!(
            bot_principal(&task_token("user"), Some(&granted), &users, "bot").await,
            Err(AccessSettingsError::AuthForbidden)
        ));
    }

    #[tokio::test]
    async fn only_an_admin_sets_a_bot_credential() {
        let mut users = MockUserResolver::new();
        users.expect_run_as_target().never();
        assert!(matches!(
            bot_principal(&caller("user"), None, &users, "bot").await,
            Err(AccessSettingsError::AuthForbidden)
        ));
    }

    #[tokio::test]
    async fn an_admin_cannot_set_a_person_credential() {
        assert!(matches!(
            bot_principal(
                &caller("admin"),
                None,
                &resolving(Some(user(false))),
                "alice"
            )
            .await,
            Err(AccessSettingsError::BadRequest(_))
        ));
        assert!(matches!(
            bot_principal(&caller("admin"), None, &resolving(None), "nobody").await,
            Err(AccessSettingsError::NotFound(_))
        ));
    }

    #[test]
    fn a_declared_forgejo_bot_takes_no_stored_token() {
        use moatless_core::declared_connections::{
            DeclaredConnection, DeclaredConnections, DeclaredProvider, ForgejoConnection,
        };
        let instances = ForgejoInstances::from_declared(&DeclaredConnections {
            entries: vec![DeclaredConnection {
                key: "forgejo".into(),
                run_as: None,
                provider: DeclaredProvider::Forgejo(ForgejoConnection {
                    host: "git.acme.dev".into(),
                    oauth: None,
                    bot: None,
                    webhook_secret: "unused".into(),
                    organizations: vec![],
                    ca_bundle_pem: None,
                    webhook_base_url: None,
                }),
            }],
        });
        instances.set_bot("git.acme.dev", "user-bot");
        assert!(matches!(
            refuse_declared_bot(&instances, "git.acme.dev", "user-bot"),
            Err(AccessSettingsError::BadRequest(_))
        ));
        assert!(refuse_declared_bot(&instances, "git.acme.dev", "user-other").is_ok());
    }

    #[test]
    fn a_forgejo_credential_needs_a_host() {
        let forgejo = BotCredentialProvider::Forgejo;
        assert!(matches!(
            required_host(forgejo, None),
            Err(AccessSettingsError::BadRequest(_))
        ));
        assert!(matches!(
            required_host(forgejo, Some(" ")),
            Err(AccessSettingsError::BadRequest(_))
        ));
        assert_eq!(
            required_host(forgejo, Some("git.acme.dev")).ok(),
            Some("git.acme.dev")
        );
    }
}
