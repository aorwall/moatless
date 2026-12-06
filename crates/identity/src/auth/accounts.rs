//! Password validation, and the provider ids `auth.users` declares.

use super::{error::AuthError, state::AuthState};
use moatless_api_schemas::user::UserProviderIdItem;
use moatless_types::auth::AuthProvider;

/// Minimum length accepted for any password set through the API.
const MIN_PASSWORD_LEN: usize = 12;

/// Reject passwords that are too short to be worth hashing.
pub(super) fn validate_password(password: &str) -> Result<(), AuthError> {
    if password.chars().count() < MIN_PASSWORD_LEN {
        return Err(AuthError::BadRequest(format!(
            "password must be at least {MIN_PASSWORD_LEN} characters"
        )));
    }
    Ok(())
}

pub(super) fn require_local_auth(state: &AuthState) -> Result<(), AuthError> {
    if state.config.auth.provider == AuthProvider::Local || state.config.auth.break_glass_enabled {
        Ok(())
    } else {
        Err(AuthError::NotFound(
            "password authentication is not enabled".into(),
        ))
    }
}

/// List the provider ids of the user known by `login`.
///
/// Open to any authenticated caller, as a directory of public handles the same
/// caller can already read from GitHub, Slack or Linear directly.
pub(super) async fn list_user_provider_ids(
    state: &AuthState,
    login: String,
) -> Result<Vec<UserProviderIdItem>, AuthError> {
    let user_id = resolve_login_to_user_id(state, &login).await?;
    list_provider_ids_for(state, user_id).await
}

/// List the provider ids of the user `user_id` names: the only handle on a row
/// whose login another row shares.
pub(super) async fn list_user_provider_ids_by_id(
    state: &AuthState,
    user_id: uuid::Uuid,
) -> Result<Vec<UserProviderIdItem>, AuthError> {
    state
        .users
        .get_user(&user_id)
        .await?
        .ok_or_else(|| AuthError::NotFound(format!("User '{user_id}' not found")))?;
    list_provider_ids_for(state, user_id).await
}

async fn list_provider_ids_for(
    state: &AuthState,
    user_id: uuid::Uuid,
) -> Result<Vec<UserProviderIdItem>, AuthError> {
    Ok(state
        .access
        .provider_ids(&user_id)
        .await?
        .into_iter()
        .map(|(provider, provider_user_id)| UserProviderIdItem {
            provider,
            provider_user_id,
        })
        .collect())
}

async fn resolve_login_to_user_id(state: &AuthState, login: &str) -> Result<uuid::Uuid, AuthError> {
    let user = state
        .users
        .get_user_by_login(login)
        .await?
        .ok_or_else(|| AuthError::NotFound(format!("User '{login}' not found")))?;
    Ok(user.id)
}
