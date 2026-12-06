//! The caller's own profile, and the read-only user directory. Helm's
//! `auth.users` owns every account's role, status and provider ids.

use super::session::admitted_caller;
use crate::auth::error::AuthError;
use crate::auth::schemas::{
    ListUsersQuery, SessionResponse, UserListItem, UserListResponse, format_datetime,
};
use crate::auth::state::AuthState;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::{Extension, Json};
use moatless_api_schemas::error::ErrorBody;
use moatless_api_schemas::user::UserProviderIdItem;
use moatless_types::auth::AuthIdentity;

/// Get current user session information.
#[utoipa::path(
    get,
    path = "/api/v1/auth/me",
    tag = "auth",
    responses(
        (status = 200, description = "Current session info", body = SessionResponse),
        (status = 401, description = "Not authenticated", body = ErrorBody)
    )
)]
pub(in crate::auth) async fn me_handler(
    State(state): State<AuthState>,
    headers: HeaderMap,
    admitted: Option<Extension<AuthIdentity>>,
) -> Result<Json<SessionResponse>, AuthError> {
    let identity = admitted_caller(&state, &headers, admitted).await?;

    crate::auth::account_status::current_user(&state, identity)
        .await
        .map(Json)
}

/// List the user directory.
#[utoipa::path(
    get,
    path = "/api/v1/users",
    tag = "users",
    params(("includeDisabled" = Option<bool>, Query, description = "Include disabled accounts")),
    responses(
        (status = 200, description = "List of users", body = UserListResponse),
        (status = 500, description = "Internal error", body = ErrorBody)
    )
)]
pub(in crate::auth) async fn list_users_handler(
    State(state): State<AuthState>,
    axum::extract::Query(query): axum::extract::Query<ListUsersQuery>,
) -> Result<Json<UserListResponse>, AuthError> {
    let users = state.users.list_users().await?;
    let ids: Vec<uuid::Uuid> = users.iter().map(|u| u.id).collect();
    let access = state.access.of_all(&ids).await?;

    let items: Vec<UserListItem> = users
        .iter()
        .filter_map(|u| {
            let access = access.get(&u.id).copied().unwrap_or_default();
            (query.include_disabled || access.is_active()).then_some((u, access))
        })
        .map(|(u, access)| UserListItem {
            id: u.id,
            login: u.login.clone(),
            email: u.email.clone(),
            name: u.name.clone(),
            avatar_url: u.avatar_url.clone(),
            provider: u.provider.clone(),
            role: access.role,
            created_at: format_datetime(u.created_at),
            last_login_at: format_datetime(u.last_login_at),
            is_bot: u.is_bot,
            status: access.status,
        })
        .collect();

    Ok(Json(UserListResponse { users: items }))
}

/// List the provider ids `auth.users` declares for the user an internal id
/// names: the only handle on a row whose login another row shares.
#[utoipa::path(
    get,
    path = "/api/v1/users/by-id/{user_id}/provider-ids",
    tag = "users",
    params(("user_id" = uuid::Uuid, Path, description = "Target user id")),
    responses(
        (status = 200, description = "List of provider ID mappings", body = Vec<UserProviderIdItem>),
        (status = 401, description = "Not authenticated", body = ErrorBody),
        (status = 404, description = "User not found", body = ErrorBody)
    )
)]
pub(in crate::auth) async fn list_user_provider_ids_by_id_handler(
    State(state): State<AuthState>,
    headers: HeaderMap,
    Path(user_id): Path<uuid::Uuid>,
    admitted: Option<Extension<AuthIdentity>>,
) -> Result<Json<Vec<UserProviderIdItem>>, AuthError> {
    admitted_caller(&state, &headers, admitted).await?;
    Ok(Json(
        crate::auth::accounts::list_user_provider_ids_by_id(&state, user_id).await?,
    ))
}

/// List the provider ids `auth.users` declares for a moatless user.
///
/// Any authenticated caller may read these.
#[utoipa::path(
    get,
    path = "/api/v1/users/{login}/provider-ids",
    tag = "users",
    params(
        ("login" = String, Path, description = "Moatless username")
    ),
    responses(
        (status = 200, description = "List of provider ID mappings", body = Vec<UserProviderIdItem>),
        (status = 401, description = "Not authenticated", body = ErrorBody),
        (status = 404, description = "User not found", body = ErrorBody)
    )
)]
pub(in crate::auth) async fn list_user_provider_ids_handler(
    State(state): State<AuthState>,
    headers: HeaderMap,
    Path(login): Path<String>,
    admitted: Option<Extension<AuthIdentity>>,
) -> Result<Json<Vec<UserProviderIdItem>>, AuthError> {
    admitted_caller(&state, &headers, admitted).await?;
    Ok(Json(
        crate::auth::accounts::list_user_provider_ids(&state, login).await?,
    ))
}
