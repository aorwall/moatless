//! Create the accounts `auth.users` declares at startup, so a person can be
//! named before their first sign-in and a bot exists before a Loop runs as it.
//!
//! Only missing accounts are created; an existing one is never changed here.

use moatless_core::db::DbPool;
use moatless_types::auth::{AuthConfig, AuthProvider};
use moatless_types::user::DeclaredUser;
use tracing::{info, warn};

use super::account_dao::{self, DeclaredAccount, LocalAccount};
use super::error::AuthError;
use super::github::registry::GitHubAppRegistry;
use super::password::hash::hash_password;
use super::users_dao::UserDao;

/// Create each declared account that does not exist yet. A failure is logged
/// per entry and never stops startup: that person can still sign in later.
pub(crate) async fn ensure(
    db: &DbPool,
    users: &dyn UserDao,
    auth: &AuthConfig,
    github_apps: &GitHubAppRegistry,
) {
    for user in &auth.declared_users {
        let Some(key) = user.sign_in_key() else {
            continue;
        };
        if let Err(e) = ensure_one(db, users, auth, github_apps, user, &key).await {
            warn!(%key, error = %e, "Could not create the account auth.users declares");
        }
    }
}

async fn ensure_one(
    db: &DbPool,
    users: &dyn UserDao,
    auth: &AuthConfig,
    github_apps: &GitHubAppRegistry,
    user: &DeclaredUser,
    key: &str,
) -> Result<(), AuthError> {
    let (provider, subject) = key.split_once('|').unwrap_or_default();
    if users
        .find_user_by_sign_in_key(provider, subject)
        .await?
        .is_some()
    {
        return Ok(());
    }
    if let Some(bot) = &user.bot {
        let app = github_apps.require(&bot.app_key).await?;
        let identity = app
            .get_bot_identity()
            .await
            .map_err(|e| AuthError::BotIdentity(Box::new(e)))?;
        account_dao::upsert_bot(db, &bot.app_key, &identity).await?;
        info!(%key, login = %identity.login, "Created the bot account auth.users declares");
        return Ok(());
    }
    let email = user.email.as_deref().or_else(|| {
        (provider == "local")
            .then(|| subject.strip_prefix("local:"))
            .flatten()
    });
    let Some(email) = email else {
        // Created at first sign-in instead, from what the provider reports.
        return Ok(());
    };
    let email = email.trim().to_lowercase();
    let login = user
        .login
        .clone()
        .unwrap_or_else(|| email.split('@').next().unwrap_or_default().to_string());
    let created = if let Some(password) = auth.declared_passwords.get(key) {
        let password_hash = hash_password(password.clone())
            .await
            .map_err(AuthError::PasswordHashing)?;
        account_dao::insert_local(
            db,
            LocalAccount {
                user_id: uuid::Uuid::new_v4(),
                login: &login,
                email: &email,
                provider_user_id: subject,
                password_hash: &password_hash,
                must_change: false,
            },
        )
        .await?;
        true
    } else {
        let oidc_issuer = auth
            .oidc
            .as_ref()
            .filter(|o| auth.provider == AuthProvider::Oidc && o.provider_id == provider)
            .map(|o| o.issuer.as_str());
        account_dao::insert_declared(
            db,
            DeclaredAccount {
                login: &login,
                email: &email,
                name: user.name.as_deref(),
                provider,
                subject,
                oidc_issuer,
            },
        )
        .await?
    };
    if created {
        info!(%key, %login, "Created the account auth.users declares");
    } else {
        warn!(%key, %email, "Another account already holds this email; it signs in as that one");
    }
    Ok(())
}

#[cfg(all(test, feature = "db-tests"))]
#[path = "declared_accounts_tests.rs"]
mod db_tests;
