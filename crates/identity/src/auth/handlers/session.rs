//! Who the caller is: the cookies a new session sets, and reading a request
//! back into an `AuthIdentity`.

use super::preview::{enforce_preview_access, upstream_credentials};
use crate::auth::api_key;
use crate::auth::cookie;
use crate::auth::error::AuthError;
use crate::auth::sessions as session;
use crate::auth::sessions::IssuedAuthSession;
use crate::auth::state::AuthState;
use axum::Extension;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use moatless_api_schemas::error::ErrorBody;
use moatless_types::access_control::{Clearance, ScopeContext};
use moatless_types::auth::AuthIdentity;
use moatless_types::user::UserRole;
use tracing::warn;

pub(super) fn issued_session_headers(state: &AuthState, issued: &IssuedAuthSession) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let session_cookie = cookie::build_session_cookie(
        &state.config,
        &issued.token,
        state.config.auth.session_absolute_age_secs,
    );
    let csrf_cookie = cookie::build_csrf_cookie(
        &state.config,
        &issued.csrf_token,
        state.config.auth.session_absolute_age_secs,
    );
    if let Ok(value) = session_cookie.parse() {
        headers.append(header::SET_COOKIE, value);
    }
    if let Ok(value) = csrf_cookie.parse() {
        headers.append(header::SET_COOKIE, value);
    }
    headers
}

pub(super) fn request_source(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("x-forwarded-for")
        .or_else(|| headers.get("x-real-ip"))
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

pub(super) async fn revoke_present_session(
    state: &AuthState,
    headers: &HeaderMap,
) -> Result<(), AuthError> {
    if let Some(token) = cookie::get_cookie_value(headers, &state.config.auth.session_cookie_name) {
        session::revoke_session(state.sessions.as_ref(), &token).await?;
    }
    Ok(())
}

pub(super) struct CookieSession {
    pub(super) sub: uuid::Uuid,
}

/// The caller of a route that takes a session cookie only, such as minting a
/// credential. Refuses a session exchanged for an API key, whose holder could
/// otherwise mint keys that outlive it.
pub(super) async fn authenticate_from_cookie(
    state: &AuthState,
    headers: &HeaderMap,
) -> Result<CookieSession, AuthError> {
    let token = cookie::get_cookie_value(headers, &state.config.auth.session_cookie_name)
        .ok_or(AuthError::Unauthorized)?;
    let resolved = session::validate_session(
        &state.access,
        state.sessions.as_ref(),
        &token,
        state.config.auth.session_max_age_secs,
    )
    .await?
    .ok_or(AuthError::SessionExpired)?;
    if resolved.authenticated_via == session::API_KEY_SESSION_PROVIDER {
        warn!(user_id = %resolved.user_id, "Refused a session exchanged for an API key on a cookie-only route");
        return Err(AuthError::Forbidden);
    }
    Ok(CookieSession {
        sub: resolved.user_id,
    })
}

/// Authenticate from session cookie or API key.
///
/// Used by both `verify_handler` (`ForwardAuth`) and internal callers.
pub(super) async fn authenticate_request(
    state: &AuthState,
    headers: &HeaderMap,
) -> Result<AuthIdentity, AuthError> {
    if let Some(auth_header) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        && auth_header.starts_with("Bearer mvk_")
    {
        let key = &auth_header[7..]; // strip "Bearer "
        if let Some(payload) = api_key::validate_key_cached(
            state.api_keys.clone(),
            state.users.as_ref(),
            &state.access,
            key,
            &state.cache,
        )
        .await?
        {
            let user_id = payload
                .user_id
                .parse::<uuid::Uuid>()
                .map_err(|_| AuthError::InvalidApiKey)?;
            return Ok(AuthIdentity {
                user_id,
                login: payload.user_login,
                role: payload.role,
                provider: payload.provider,
            });
        }
        return Err(AuthError::InvalidApiKey);
    }

    let tokens = cookie::get_all_cookie_values(headers, &state.config.auth.session_cookie_name);
    if tokens.is_empty() {
        return Err(AuthError::Unauthorized);
    }

    for token in &tokens {
        if let Some(auth_session) = session::validate_session(
            &state.access,
            state.sessions.as_ref(),
            token,
            state.config.auth.session_max_age_secs,
        )
        .await?
        {
            return Ok(AuthIdentity {
                user_id: auth_session.user_id,
                login: auth_session.login,
                role: auth_session.access.role,
                provider: auth_session.authenticated_via,
            });
        }
    }

    Err(AuthError::SessionExpired)
}

/// The caller `auth_middleware` already admitted, else [`authenticate_request`].
///
/// Use on a route a sandbox token may reach: `authenticate_request` knows no
/// `X-User-Token`, so it 401s the sandbox even after the middleware let it in.
/// The fallback serves an install that runs without the middleware.
pub(super) async fn admitted_caller(
    state: &AuthState,
    headers: &HeaderMap,
    admitted: Option<Extension<AuthIdentity>>,
) -> Result<AuthIdentity, AuthError> {
    match admitted {
        Some(Extension(identity)) => Ok(identity),
        None => authenticate_request(state, headers).await,
    }
}

/// Verify authentication via session cookie or API key (Traefik `ForwardAuth`).
///
/// For a preview URL (hostname contains `--`), also checks task-based access.
/// A 200 carries [`upstream_credentials`] as response headers.
#[utoipa::path(
    get,
    path = "/api/v1/auth/verify",
    tag = "auth",
    responses(
        (status = 200, description = "Authentication valid"),
        (status = 401, description = "Authentication required", body = ErrorBody),
        (status = 403, description = "Access denied", body = ErrorBody)
    )
)]
pub(in crate::auth) async fn verify_handler(
    State(state): State<AuthState>,
    headers: HeaderMap,
) -> Result<Response, AuthError> {
    let identity = authenticate_request(&state, &headers).await?;

    let scope_ctx = ScopeContext::new(
        identity.user_id.to_string(),
        identity.role == UserRole::Admin,
        Clearance::Unnarrowed,
    );
    let forwarded_host = headers
        .get("x-forwarded-host")
        .and_then(|v| v.to_str().ok());
    enforce_preview_access(state.preview_access.as_ref(), &scope_ctx, forwarded_host).await?;

    Ok((StatusCode::OK, upstream_credentials(&headers), "OK").into_response())
}
