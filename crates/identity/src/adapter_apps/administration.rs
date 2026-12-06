//! Installation-wide Adapter app administration, and the read-only list of
//! the GitHub Apps Helm declares.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::adapter_apps::dao::AdapterAppDao;
use crate::adapter_apps::{
    AdapterAppInput, AdapterAppSecretInput, DEFAULT_APP_KEY, StoredAdapterApp,
};
use crate::auth::error::AuthError;
use crate::auth::github::registry::GitHubAppRegistry;
use crate::ports::UserDirectory;
use crate::secret::service::SecretCipher;
use moatless_types::access_control::ScopeContext;

#[derive(Clone, Debug)]
pub enum AdapterAppSave {
    Slack {
        bot_token: String,
        signing_secret: String,
        bot_user_id: Option<String>,
    },
    Linear {
        webhook_secret: Option<String>,
        oauth_client_id: Option<String>,
        oauth_client_secret: Option<String>,
        oauth_callback_url: Option<String>,
        api_base_url: Option<String>,
    },
}

#[derive(Clone, Debug)]
pub struct GitHubInstallation {
    pub installation_id: u64,
    pub account_login: String,
    pub account_type: Option<String>,
    /// What this installation is allowed to do, carried through unchanged from
    /// [`Installation::permissions`](crate::auth::github::service::Installation).
    pub permissions: BTreeMap<String, String>,
}

#[derive(Clone, Debug)]
pub struct GitHubAppView {
    pub github_app_key: String,
    pub name: String,
    pub install_url: String,
    pub installations: Vec<GitHubInstallation>,
    pub bot_user_id: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum AppAdministrationError {
    #[error("Not found: {0}")]
    NotFound(String),
    #[error("Bad request: {0}")]
    BadRequest(String),
    #[error("Conflict: {0}")]
    Conflict(String),
    #[error("Forbidden: {0}")]
    Forbidden(String),
    #[error("Database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("Database error: {0}")]
    Store(#[from] moatless_types::store::StoreError),
    #[error("Provider error: {0}")]
    GitHubApp(#[source] AuthError),
}

impl From<AuthError> for AppAdministrationError {
    fn from(error: AuthError) -> Self {
        match error {
            AuthError::BadRequest(message) => Self::BadRequest(message),
            AuthError::NotFound(message) => Self::NotFound(message),
            AuthError::Conflict(message) => Self::Conflict(message),
            AuthError::Forbidden => Self::Forbidden("Access denied".to_string()),
            other => Self::GitHubApp(other),
        }
    }
}

pub struct AppAdministration {
    store: Arc<dyn AdapterAppDao>,
    /// Seals saved secrets. `None` when no encryption is configured, which
    /// refuses every save.
    cipher: Option<Arc<dyn SecretCipher>>,
    github_apps: Arc<GitHubAppRegistry>,
    users: Arc<UserDirectory>,
}

/// Enforce installation-wide provider administration before any side effect.
pub fn require_admin(ctx: &ScopeContext, action: &str) -> Result<(), AppAdministrationError> {
    if ctx.is_admin {
        return Ok(());
    }
    Err(AppAdministrationError::Forbidden(format!(
        "Admin role required to {action} provider settings"
    )))
}

impl AppAdministration {
    pub(crate) fn new(
        store: Arc<dyn AdapterAppDao>,
        cipher: Option<Arc<dyn SecretCipher>>,
        github_apps: Arc<GitHubAppRegistry>,
        users: Arc<UserDirectory>,
    ) -> Self {
        Self {
            store,
            cipher,
            github_apps,
            users,
        }
    }

    pub async fn list_adapter_apps(
        &self,
        ctx: &ScopeContext,
    ) -> Result<Vec<StoredAdapterApp>, AppAdministrationError> {
        require_admin(ctx, "read")?;
        Ok(self.store.list_adapter_apps().await?)
    }

    pub async fn save_adapter_app(
        &self,
        adapter_kind: &str,
        app_key: &str,
        input: AdapterAppSave,
        ctx: &ScopeContext,
    ) -> Result<StoredAdapterApp, AppAdministrationError> {
        require_admin(ctx, "save")?;
        let actor_id = ctx.user_id.as_str();
        if app_key != DEFAULT_APP_KEY {
            return Err(AppAdministrationError::BadRequest(format!(
                "Only the '{DEFAULT_APP_KEY}' Adapter app key is supported for this Adapter"
            )));
        }
        let app = adapter_app_input(adapter_kind, app_key, input)?;
        let cipher = self.cipher.as_ref().ok_or_else(|| {
            AppAdministrationError::BadRequest(
                "This installation cannot store Adapter Apps: it has no encryption configured. Set SECRETS_ENCRYPTION_KEY and try again."
                    .to_string(),
            )
        })?;
        Ok(crate::adapter_apps::save_adapter_app(
            self.store.as_ref(),
            cipher.as_ref(),
            app,
            actor_id,
        )
        .await?)
    }

    pub async fn delete_adapter_app(
        &self,
        ctx: &ScopeContext,
        adapter_kind: &str,
        app_key: &str,
    ) -> Result<(), AppAdministrationError> {
        require_admin(ctx, "delete")?;
        self.store.delete_adapter_app(adapter_kind, app_key).await?;
        Ok(())
    }

    pub async fn list_github_apps(
        &self,
        ctx: &ScopeContext,
    ) -> Result<Vec<GitHubAppView>, AppAdministrationError> {
        require_admin(ctx, "read")?;
        let entries = self.github_apps.entries();
        let bot_users = self.users.bot_users_by_app_key().await?;
        let mut apps = Vec::new();
        for (github_app_key, app) in entries {
            let (name, install_url) = app.app_listing().await?;
            let installations = app
                .list_installations()
                .await?
                .into_iter()
                .map(|installation| GitHubInstallation {
                    installation_id: installation.id,
                    account_login: installation.account.login,
                    account_type: installation.account.account_type,
                    permissions: installation.permissions,
                })
                .collect();
            apps.push(GitHubAppView {
                github_app_key: github_app_key.clone(),
                name,
                install_url,
                installations,
                bot_user_id: bot_users.get(&github_app_key).cloned(),
            });
        }
        Ok(apps)
    }
}

/// Maps a save request to the row the adapter store writes.
///
/// Key names match [`AdapterAppInput::config_json`] and
/// [`AdapterAppSecretInput::name`], which every read path returns.
pub fn adapter_app_input(
    adapter_kind: &str,
    app_key: &str,
    input: AdapterAppSave,
) -> Result<AdapterAppInput, AppAdministrationError> {
    let mismatch = || {
        AppAdministrationError::BadRequest(
            "Request body adapterKind must match the path".to_string(),
        )
    };
    match input {
        AdapterAppSave::Slack {
            bot_token,
            signing_secret,
            bot_user_id,
        } => {
            if adapter_kind != "slack" {
                return Err(mismatch());
            }
            Ok(AdapterAppInput {
                adapter_kind: "slack",
                app_key: app_key.to_string(),
                display_name: "Slack".to_string(),
                config_json: serde_json::json!({ "bot_user_id": bot_user_id }),
                secrets: vec![
                    AdapterAppSecretInput {
                        name: "bot_token",
                        plaintext: bot_token,
                    },
                    AdapterAppSecretInput {
                        name: "signing_secret",
                        plaintext: signing_secret,
                    },
                ],
            })
        }
        AdapterAppSave::Linear {
            webhook_secret,
            oauth_client_id,
            oauth_client_secret,
            oauth_callback_url,
            api_base_url,
        } => {
            if adapter_kind != "linear" {
                return Err(mismatch());
            }
            let mut secrets = Vec::new();
            for (name, value) in [
                ("webhook_secret", webhook_secret),
                ("oauth_client_id", oauth_client_id),
                ("oauth_client_secret", oauth_client_secret),
            ] {
                if let Some(plaintext) = value {
                    secrets.push(AdapterAppSecretInput { name, plaintext });
                }
            }
            Ok(AdapterAppInput {
                adapter_kind: "linear",
                app_key: app_key.to_string(),
                display_name: "Linear".to_string(),
                config_json: serde_json::json!({
                    "oauth_callback_url": oauth_callback_url,
                    "api_base_url": api_base_url,
                }),
                secrets,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::adapter_apps::dao::test_support::InMemoryAdapterAppDao;
    use crate::ports::user_directory_over_bot_users;
    use crate::secret::service::LocalEnvelopeSecretCipher;

    fn administration(cipher: Option<Arc<dyn SecretCipher>>) -> AppAdministration {
        AppAdministration::new(
            Arc::new(InMemoryAdapterAppDao::default()),
            cipher,
            Arc::new(GitHubAppRegistry::default()),
            user_directory_over_bot_users(HashMap::new()),
        )
    }

    fn slack() -> AdapterAppSave {
        AdapterAppSave::Slack {
            bot_token: "token".into(),
            signing_secret: "secret".into(),
            bot_user_id: None,
        }
    }

    #[tokio::test]
    async fn direct_non_admin_calls_refuse_before_store_or_provider_access() {
        let administration = administration(None);
        let ctx = ScopeContext::user("reader");
        assert!(matches!(
            administration.list_adapter_apps(&ctx).await,
            Err(AppAdministrationError::Forbidden(_))
        ));
        assert!(matches!(
            administration.list_github_apps(&ctx).await,
            Err(AppAdministrationError::Forbidden(_))
        ));
        assert!(matches!(
            administration
                .save_adapter_app("slack", "default", slack(), &ctx)
                .await,
            Err(AppAdministrationError::Forbidden(_))
        ));
        assert!(matches!(
            administration
                .delete_adapter_app(&ctx, "slack", "default")
                .await,
            Err(AppAdministrationError::Forbidden(_))
        ));
    }

    #[tokio::test]
    async fn a_saved_app_is_listed_and_a_save_without_encryption_is_refused() {
        let admin = ScopeContext::admin("admin");
        assert!(matches!(
            administration(None)
                .save_adapter_app("slack", "default", slack(), &admin)
                .await,
            Err(AppAdministrationError::BadRequest(_))
        ));

        let cipher =
            LocalEnvelopeSecretCipher::from_config(&moatless_types::secret::SecretsConfig {
                encryption_key: Some("0123456789abcdef0123456789abcdef".to_string()),
                kms_key_id: None,
            });
        let administration = administration(cipher);
        administration
            .save_adapter_app("slack", "default", slack(), &admin)
            .await
            .expect("save");
        let listed = administration
            .list_adapter_apps(&admin)
            .await
            .expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].adapter_kind, "slack");
    }
}
