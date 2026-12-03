//! User rows, as every consumer of the directory reads them.
//!
//! A row carries no role or status: `auth.users` decides both, through
//! [`super::access::UserAccess`].

use chrono::{DateTime, Utc};
use uuid::Uuid;

/// The `users` columns [`User`] reads, named so a dropped column cannot change
/// what a query returns.
pub(crate) const USER_COLUMNS: &str = "id, login, email, name, avatar_url, provider, \
     provider_user_id, created_at, last_login_at, settings, is_bot";

#[derive(sqlx::FromRow, Debug)]
pub struct User {
    pub id: Uuid,
    pub login: String,
    pub email: Option<String>,
    pub name: Option<String>,
    pub avatar_url: Option<String>,
    pub provider: String,
    /// The provider's own user id (GitHub numeric id, `local:<login>`,
    /// `bot:<appkey>`, or an Auth0 `sub`). Preserved so login can resolve
    /// `(provider, provider_user_id)` to this internal uuid.
    pub provider_user_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub last_login_at: DateTime<Utc>,
    pub settings: serde_json::Value,
    /// `true` when this user row represents a GitHub App bot identity
    /// (`{slug}[bot]`); the App key and token-source live in the user's
    /// `provider_tokens` row (`auth_method = 'github_app_installation'`,
    /// `provider_user_id = <app_key>`).
    pub is_bot: bool,
}
