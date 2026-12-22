//! Trading an API key or a pairing code for a session.

use super::session::{issued_session_headers, revoke_present_session};
use crate::auth::api_key;
use crate::auth::error::AuthError;
use crate::auth::schemas::{SessionResponse, UserInfo};
use crate::auth::sessions as session;
use crate::auth::state::AuthState;
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Response};
use moatless_api_schemas::error::ErrorBody;

/// Exchange a valid API key for a session cookie (for local dev auth).
#[utoipa::path(
    post,
    path = "/api/v1/auth/api-key/session",
    tag = "auth",
    responses(
        (status = 200, description = "Session created", body = SessionResponse),
        (status = 401, description = "Invalid API key", body = ErrorBody)
    )
)]
pub(in crate::auth) async fn exchange_api_key_handler(
    State(state): State<AuthState>,
    headers: HeaderMap,
) -> Result<Response, AuthError> {
    let auth_header = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or(AuthError::Unauthorized)?;

    if !auth_header.starts_with("Bearer mvk_") {
        return Err(AuthError::InvalidApiKey);
    }

    let key = &auth_header[7..]; // strip "Bearer "
    let payload = api_key::validate_key(
        state.api_keys.clone(),
        state.users.as_ref(),
        &state.access,
        key,
    )
    .await?
    .ok_or(AuthError::InvalidApiKey)?;

    let user_id = payload
        .user_id
        .parse::<uuid::Uuid>()
        .map_err(|_| AuthError::Unauthorized)?;
    let user = state
        .users
        .get_user(&user_id)
        .await?
        .ok_or(AuthError::Unauthorized)?;

    revoke_present_session(&state, &headers).await?;
    let issued = session::create_session_from_api_key(
        &state.access,
        state.sessions.as_ref(),
        &user,
        &payload.key_id,
        state.config.auth.session_max_age_secs,
        state.config.auth.session_absolute_age_secs,
    )
    .await?;

    let body = SessionResponse {
        user: Some(UserInfo {
            id: user.id,
            login: user.login,
            email: user.email,
            name: user.name,
            avatar_url: user.avatar_url,
            provider: session::API_KEY_SESSION_PROVIDER.to_string(),
            role: payload.role,
        }),
        expires_at: None,
        providers: Vec::new(),
        setup: None,
    };

    let resp_headers = issued_session_headers(&state, &issued);

    Ok((resp_headers, Json(body)).into_response())
}
