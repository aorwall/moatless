//! The read-only list of the GitHub Apps Helm declares.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::auth::error::AuthError;
use crate::auth::github::registry::GitHubAppRegistry;
use crate::ports::UserDirectory;
use moatless_types::access_control::ScopeContext;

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
    pub(crate) fn new(github_apps: Arc<GitHubAppRegistry>, users: Arc<UserDirectory>) -> Self {
        Self { github_apps, users }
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

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::ports::user_directory_over_bot_users;

    #[tokio::test]
    async fn a_non_admin_is_refused_before_any_provider_access() {
        let administration = AppAdministration::new(
            Arc::new(GitHubAppRegistry::default()),
            user_directory_over_bot_users(HashMap::new()),
        );
        assert!(matches!(
            administration
                .list_github_apps(&ScopeContext::user("reader"))
                .await,
            Err(AppAdministrationError::Forbidden(_))
        ));
    }
}
