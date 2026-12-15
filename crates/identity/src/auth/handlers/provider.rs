//! Per-provider entry and callback routes: GitHub App, Forgejo, Auth0 and OIDC.

use super::oauth::{generate_csrf_state, handle_oauth_callback, initiate_oauth};
use super::session::{
    authenticate_request, issued_session_headers, request_source, revoke_present_session,
};
use crate::auth::api_key;
use crate::auth::cookie;
use crate::auth::error::AuthError;
use crate::auth::forgejo_connect;
use crate::auth::github_connect;
use crate::auth::oidc::OidcService;
use crate::auth::schemas::OAuthCallbackQuery;
use crate::auth::sessions as session;
use crate::auth::state::AuthState;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use moatless_types::auth::AuthProvider;
use tracing::warn;

pub(in crate::auth) async fn github_app_init_handler(
    State(state): State<AuthState>,
) -> Result<Response, AuthError> {
    initiate_oauth(&state, AuthProvider::GitHubApp).await
}

#[derive(serde::Deserialize)]
pub(in crate::auth) struct GitHubConnectQuery {
    /// Where to send the browser once the App is authorized. Vetted against the
    /// trusted origins — see
    /// [`crate::auth::connect_return::approved_return_url`].
    return_to: Option<String>,
}

/// Authorize the GitHub App for the caller's existing session.
///
/// Requires a session because the credential is written against it — this
/// establishes GitHub *access*, leaving how the caller signed in alone.
pub(in crate::auth) async fn github_app_connect_handler(
    State(state): State<AuthState>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<GitHubConnectQuery>,
) -> Result<Response, AuthError> {
    // Carried into the CSRF state so the callback writes the credential to
    // whoever started the flow, not to whoever happens to be signed in when
    // GitHub redirects back — see [`github_connect::finish`].
    let identity = authenticate_request(&state, &headers).await?;
    let provider = state
        .providers
        .get(AuthProvider::GitHubApp)
        .ok_or_else(|| {
            AuthError::Config(
                "GitHub App OAuth is not configured — set GITHUB_APP_CLIENT_ID, \
                 GITHUB_APP_CLIENT_SECRET and GITHUB_APP_CALLBACK_URL"
                    .to_string(),
            )
        })?
        .clone();
    github_connect::start(
        &state,
        provider.as_ref(),
        &generate_csrf_state(),
        identity.user_id,
        query.return_to.as_deref(),
    )
}

pub(in crate::auth) async fn github_app_callback_handler(
    State(state): State<AuthState>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<OAuthCallbackQuery>,
) -> Result<Response, AuthError> {
    handle_oauth_callback(
        &state,
        AuthProvider::GitHubApp,
        query.code.as_deref(),
        query.state.as_deref(),
        &headers,
    )
    .await
}

#[derive(serde::Deserialize)]
pub(in crate::auth) struct ForgejoConnectQuery {
    /// Which instance to connect. Forgejo is self-hostable, so it selects the
    /// registered OAuth2 application, the credential row and the secret.
    host: String,
    /// Where to send the browser once the instance is authorized. Vetted
    /// against the trusted origins — see
    /// [`crate::auth::connect_return::approved_return_url`].
    return_to: Option<String>,
}

/// Authorize a Forgejo instance for the caller's existing session.
///
/// Requires a session because the credential is written against it — this
/// establishes Forgejo *access*, leaving how the caller signed in alone.
pub(in crate::auth) async fn forgejo_connect_handler(
    State(state): State<AuthState>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<ForgejoConnectQuery>,
) -> Result<Response, AuthError> {
    // Carried into the CSRF state so the callback writes the credential to
    // whoever started the flow, not to whoever happens to be signed in when
    // Forgejo redirects back — see [`forgejo_connect::finish`].
    let identity = authenticate_request(&state, &headers).await?;
    forgejo_connect::start(
        &state,
        &generate_csrf_state(),
        identity.user_id,
        &query.host,
        query.return_to.as_deref(),
    )
}

pub(in crate::auth) async fn forgejo_callback_handler(
    State(state): State<AuthState>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<OAuthCallbackQuery>,
) -> Result<Response, AuthError> {
    let stored_state = cookie::get_cookie_value(&headers, "oauth_state");
    match (stored_state.as_deref(), query.state.as_deref()) {
        (Some(stored), Some(qs)) if stored == qs => { /* CSRF check passed */ }
        _ => {
            warn!("Forgejo OAuth state mismatch or missing — possible CSRF attack");
            return Err(AuthError::InvalidState);
        }
    }
    let connect = query
        .state
        .as_deref()
        .and_then(forgejo_connect::parse_connect_state)
        .ok_or(AuthError::InvalidState)?;

    // No session is a viewer that cannot match, not a request error: a consent
    // screen left open past the session's lifetime is the common way to arrive
    // here, and `finish` already returns that person to the page they started
    // from.
    let viewer = authenticate_request(&state, &headers).await.ok();
    Ok(forgejo_connect::finish(&state, viewer.as_ref(), query.code.as_deref(), &connect).await)
}

pub(in crate::auth) async fn auth0_init_handler(
    State(state): State<AuthState>,
) -> Result<Response, AuthError> {
    initiate_oauth(&state, AuthProvider::Auth0).await
}

pub(in crate::auth) async fn auth0_callback_handler(
    State(state): State<AuthState>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<OAuthCallbackQuery>,
) -> Result<Response, AuthError> {
    handle_oauth_callback(
        &state,
        AuthProvider::Auth0,
        query.code.as_deref(),
        query.state.as_deref(),
        &headers,
    )
    .await
}

#[derive(serde::Deserialize)]
pub(in crate::auth) struct OidcStartQuery {
    return_to: Option<String>,
    port: Option<i32>,
}

pub(in crate::auth) async fn oidc_start_handler(
    State(state): State<AuthState>,
    Path(provider): Path<String>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<OidcStartQuery>,
) -> Result<Response, AuthError> {
    let oidc = state
        .oidc
        .as_ref()
        .filter(|oidc| oidc.provider_id() == provider)
        .ok_or_else(|| AuthError::NotFound("OIDC provider is not configured".into()))?;
    if query
        .port
        .is_some_and(|port| !(1..=u16::MAX as i32).contains(&port))
    {
        return Err(AuthError::BadRequest("invalid CLI callback port".into()));
    }
    if let Some(source) = request_source(&headers) {
        if state.login_throttle.is_locked("oidc_start", source).await? {
            return Err(AuthError::TooManyRequests);
        }
        state
            .login_throttle
            .record_failure("oidc_start", source)
            .await?;
    }
    start_oidc_login(&state, oidc, query.return_to, query.port).await
}

/// Start an OIDC login and bind it to this browser with the `oidc_state`
/// cookie, which [`oidc_callback_handler`] requires.
pub(in crate::auth) async fn start_oidc_login(
    state: &AuthState,
    oidc: &OidcService,
    return_to: Option<String>,
    cli_callback_port: Option<i32>,
) -> Result<Response, AuthError> {
    let started = oidc.start(return_to, cli_callback_port).await?;
    let mut response = Redirect::to(&started.url).into_response();
    let cookie = cookie::build_oidc_state_cookie(&state.config, &started.state);
    response.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie)
            .map_err(|_| AuthError::Internal("OIDC state cookie is not a header value".into()))?,
    );
    Ok(response)
}

/// Whether the callback's `state` is the one this browser was given at start.
fn callback_from_start_browser(headers: &HeaderMap, query_state: Option<&str>) -> bool {
    let stored = cookie::get_cookie_value(headers, cookie::OIDC_STATE_COOKIE_NAME);
    matches!((stored.as_deref(), query_state), (Some(stored), Some(qs)) if stored == qs)
}

pub(in crate::auth) async fn oidc_callback_handler(
    State(state): State<AuthState>,
    Path(provider): Path<String>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<OAuthCallbackQuery>,
) -> Result<Response, AuthError> {
    let oidc = state
        .oidc
        .as_ref()
        .filter(|oidc| oidc.provider_id() == provider)
        .ok_or_else(|| AuthError::NotFound("OIDC provider is not configured".into()))?;
    // Before `finish`, which consumes the transaction: a callback URL handed
    // to another browser must not log that browser in as the starter.
    if !callback_from_start_browser(&headers, query.state.as_deref()) {
        warn!("OIDC state cookie missing or mismatched — possible login CSRF");
        return Err(AuthError::InvalidState);
    }
    let clear_state = cookie::build_clear_oidc_state_cookie(&state.config);
    let source = request_source(&headers);
    if let Some(source) = source
        && state
            .login_throttle
            .is_locked("oidc_callback_failure", source)
            .await?
    {
        return Err(AuthError::TooManyRequests);
    }
    let result = match oidc
        .finish(
            query.state.as_deref().ok_or(AuthError::InvalidState)?,
            query
                .code
                .ok_or_else(|| AuthError::OAuth("Authorization was declined".into()))?,
        )
        .await
    {
        Ok(result) => result,
        Err(error) => {
            if let Some(source) = source {
                state
                    .login_throttle
                    .record_failure("oidc_callback_failure", source)
                    .await?;
            }
            return Err(error);
        }
    };
    if let Some(port) = result.cli_callback_port {
        let key = api_key::generate_key(
            state.api_keys.as_ref(),
            &result.user.id.to_string(),
            "moat-cli",
            None,
            None,
            None,
        )
        .await?;
        let key = urlencoding::encode(&key.key);
        let login = urlencoding::encode(&result.user.login);
        let location = format!("http://127.0.0.1:{port}/callback?key={key}&login={login}");
        return Ok(([(header::SET_COOKIE, clear_state)], Redirect::to(&location)).into_response());
    }

    revoke_present_session(&state, &headers).await?;
    let issued = session::create_session_from_user_with_provider(
        &state.access,
        state.sessions.as_ref(),
        &result.user,
        state.config.auth.session_max_age_secs,
        state.config.auth.session_absolute_age_secs,
        &format!("oidc:{}", oidc.provider_id()),
    )
    .await?;

    let mut headers = issued_session_headers(&state, &issued);
    // reason: a missed clear leaves a cookie that expires with the transaction.
    if let Ok(value) = clear_state.parse() {
        headers.append(header::SET_COOKIE, value);
    }
    let path = result
        .redirect_after_login
        .unwrap_or_else(|| "/".to_string());
    let location = format!(
        "{}{}",
        state.config.auth.frontend_url.trim_end_matches('/'),
        path
    );
    Ok((StatusCode::FOUND, headers, [("Location", location)]).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_cookie(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, HeaderValue::from_str(value).unwrap());
        headers
    }

    #[test]
    fn a_callback_without_the_state_cookie_is_refused() {
        assert!(!callback_from_start_browser(
            &HeaderMap::new(),
            Some("state-1")
        ));
        assert!(!callback_from_start_browser(
            &with_cookie("moatless_session=x"),
            Some("state-1")
        ));
    }

    #[test]
    fn a_callback_with_another_browsers_state_is_refused() {
        let headers = with_cookie("oidc_state=state-victim");
        assert!(!callback_from_start_browser(
            &headers,
            Some("state-attacker")
        ));
        assert!(!callback_from_start_browser(&headers, None));
    }

    #[test]
    fn a_callback_from_the_start_browser_passes() {
        let headers = with_cookie("moatless_session=x; oidc_state=state-1");
        assert!(callback_from_start_browser(&headers, Some("state-1")));
    }
}
