#![cfg(feature = "db-tests")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration fixtures fail on invalid setup"
)]

use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
    response::Response,
};
use moatless_backend::compose::compose;
use moatless_types::auth::AuthProvider;
use serde_json::json;
use sqlx::PgPool;
use tower::ServiceExt;

const PASSWORD: &str = "initial-test-password";

/// A deployment whose GitHub App is registered for the bot and the connect
/// flow, signing people in through `provider`.
fn router(pool: &PgPool, provider: AuthProvider) -> Router {
    let mut config = crate::common::test_config();
    config.auth.provider = provider;
    config.auth.break_glass_enabled = true;
    config.auth.declared_github_apps = vec![moatless_types::auth::GitHubAppConfig {
        key: "default".into(),
        app_id: 1,
        private_key: "not parsed by this test".into(),
        client_id: Some("Iv1.test".into()),
        client_secret: Some("test-secret".into()),
        default_installation_id: None,
    }];
    config.auth.github_app_callback_url =
        Some("http://localhost:8080/api/v1/auth/github-app/callback".into());
    compose(pool.clone(), &config, None)
        .build_authentication(Arc::new(config))
        .unwrap()
        .routes()
        .0
}

async fn get(router: &Router, path: &str, cookie: Option<&str>) -> Response {
    let mut request = Request::builder().method("GET").uri(path);
    if let Some(cookie) = cookie {
        request = request.header("cookie", cookie);
    }
    router
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

fn location(response: &Response) -> &str {
    response
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
}

fn cookies(response: &Response) -> Vec<String> {
    response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|value| {
            value
                .to_str()
                .unwrap()
                .split(';')
                .next()
                .unwrap()
                .to_string()
        })
        .collect()
}

async fn admin_session(pool: &PgPool, app: &Router) -> String {
    moatless_identity::compose::seed_local_account(pool.clone(), "admin", PASSWORD).await;
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/password/login")
                .header("content-type", "application/json")
                .header("x-forwarded-for", "192.0.2.1")
                .body(Body::from(
                    json!({"email": "admin@example.com", "password": PASSWORD}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    cookies(&response).join("; ")
}

#[sqlx::test]
async fn github_app_login_is_absent_when_another_provider_signs_in(pool: PgPool) {
    for provider in [AuthProvider::Oidc, AuthProvider::Local] {
        let app = router(&pool, provider);
        assert_eq!(
            get(&app, "/api/v1/auth/github-app", None).await.status(),
            StatusCode::NOT_FOUND,
            "{provider}"
        );
        // A login state whose cookie matches is refused before the code is
        // exchanged, so no GitHub account is ever looked up.
        assert_eq!(
            get(
                &app,
                "/api/v1/auth/github-app/callback?code=unused&state=login",
                Some("oauth_state=login"),
            )
            .await
            .status(),
            StatusCode::NOT_FOUND,
            "{provider}"
        );
    }

    let app = router(&pool, AuthProvider::GitHubApp);
    let response = get(&app, "/api/v1/auth/github-app", None).await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert!(location(&response).starts_with("https://github.com/login/oauth/authorize"));
}

#[sqlx::test]
async fn github_connect_still_works_when_oidc_signs_in(pool: PgPool) {
    let app = router(&pool, AuthProvider::Oidc);
    let session = admin_session(&pool, &app).await;

    let start = get(&app, "/api/v1/auth/github-app/connect", Some(&session)).await;
    assert_eq!(start.status(), StatusCode::FOUND);
    assert!(location(&start).starts_with("https://github.com/login/oauth/authorize"));
    let state_cookie = cookies(&start)
        .into_iter()
        .find(|cookie| cookie.starts_with("oauth_state="))
        .unwrap();
    let connect_state = state_cookie.trim_start_matches("oauth_state=").to_string();

    // Declining on GitHub's consent screen exercises the connect leg of the
    // shared callback without a token exchange.
    let mut callback =
        reqwest::Url::parse("http://localhost/api/v1/auth/github-app/callback").unwrap();
    callback
        .query_pairs_mut()
        .append_pair("state", &connect_state);
    let finish = get(
        &app,
        &format!("{}?{}", callback.path(), callback.query().unwrap()),
        Some(&format!("{session}; {state_cookie}")),
    )
    .await;
    assert_eq!(finish.status(), StatusCode::FOUND);
    assert!(
        location(&finish).contains("denied"),
        "{}",
        location(&finish)
    );
}
