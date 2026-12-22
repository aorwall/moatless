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
    http::{Request, StatusCode},
    response::Response,
};
use moatless_backend::compose::compose;
use moatless_identity::auth::password::hash;
use moatless_types::{auth::AuthProvider, user::UserRole};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

const PASSWORD: &str = "initial-test-password";

/// Local sign-in, with `auth.users` listing alice, bob and session-owner, and
/// admin as an admin. Every other account is unlisted.
fn config() -> moatless_core::config::Config {
    let mut config = crate::common::test_config();
    config.auth.provider = AuthProvider::Local;
    config.auth.declared_users = serde_json::from_value(json!([
        {"identity": "local|local:alice@example.com", "providerIds": {"slack": "U-ALICE"}},
        {"identity": "local|local:bob@example.com"},
        {"identity": "local|local:session-owner@example.com"},
        {"identity": "local|local:admin@example.com", "role": "admin"},
    ]))
    .unwrap();
    config
}

fn router(pool: &PgPool) -> Router {
    let config = config();
    compose(pool.clone(), &config, None)
        .build_authentication(Arc::new(config))
        .unwrap()
        .routes()
        .0
}

async fn seed_user(pool: &PgPool, login: &str) -> Uuid {
    moatless_identity::compose::seed_local_account(pool.clone(), login, PASSWORD).await
}

async fn request(
    router: &Router,
    method: &str,
    path: &str,
    body: Value,
    cookie: Option<&str>,
) -> Response {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .header("x-forwarded-for", "192.0.2.1");
    if let Some(cookie) = cookie {
        request = request.header("cookie", cookie);
    }
    router
        .clone()
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap()
}

async fn login(router: &Router, name: &str, password: &str) -> Response {
    request(
        router,
        "POST",
        "/api/v1/auth/password/login",
        json!({"email": format!("{name}@example.com"), "password": password}),
        None,
    )
    .await
}

fn session_cookie(response: &Response) -> String {
    assert_eq!(response.status(), StatusCode::OK);
    response
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|value| value.to_str().unwrap().split(';').next().unwrap())
        .collect::<Vec<_>>()
        .join("; ")
}

async fn active_sessions(pool: &PgPool, user: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM auth_sessions WHERE user_id = $1 AND revoked_at IS NULL",
    )
    .bind(user)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn body_json(response: Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[sqlx::test]
async fn failed_login_is_indistinguishable_and_throttling_precedes_password_work(pool: PgPool) {
    let user = seed_user(&pool, "alice").await;
    let app = router(&pool);
    let unknown = login(&app, "missing", PASSWORD).await;
    let wrong = login(&app, "alice", "incorrect-password").await;
    assert_eq!(unknown.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        axum::body::to_bytes(unknown.into_body(), 4096)
            .await
            .unwrap(),
        axum::body::to_bytes(wrong.into_body(), 4096).await.unwrap()
    );
    let throttle = moatless_identity::auth::password::throttle::LoginThrottle::new(pool.clone());
    for _ in 0..10 {
        throttle
            .record_failure("password_email", "alice@example.com")
            .await
            .unwrap();
    }
    assert_eq!(
        login(&app, "alice", PASSWORD).await.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(active_sessions(&pool, user).await, 0);
    assert_eq!(
        moatless_identity::compose::local_credential(pool.clone(), &user)
            .await
            .unwrap()
            .failed_attempts,
        1
    );
}

#[sqlx::test]
async fn owner_built_sessions_are_shared_by_login_middleware_and_logout(pool: PgPool) {
    let user = seed_user(&pool, "session-owner").await;
    let config = config();
    let origin = config.auth.frontend_url.clone();
    let auth = compose(pool.clone(), &config, None)
        .build_authentication(Arc::new(config))
        .unwrap();
    let app = auth
        .routes()
        .0
        .route(
            "/session-probe",
            axum::routing::get(|| async { StatusCode::OK }),
        )
        .layer(axum::middleware::from_fn(
            moatless_identity::auth::middleware::auth_middleware,
        ))
        .layer(axum::Extension(auth.layer()));

    let cookie = session_cookie(&login(&app, "session-owner", PASSWORD).await);
    assert_eq!(active_sessions(&pool, user).await, 1);
    assert_eq!(
        request(&app, "GET", "/session-probe", Value::Null, Some(&cookie))
            .await
            .status(),
        StatusCode::OK
    );
    let csrf = cookie
        .split("; ")
        .find_map(|part| part.strip_prefix("moatless_csrf="))
        .unwrap();
    let logout = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/logout")
                .header("cookie", &cookie)
                .header("x-csrf-token", csrf)
                .header("origin", origin)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(logout.status(), StatusCode::OK);
    assert_eq!(active_sessions(&pool, user).await, 0);
    assert_eq!(
        request(&app, "GET", "/session-probe", Value::Null, Some(&cookie))
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
}

#[sqlx::test]
async fn password_change_requires_cookie_and_current_password_then_revokes_every_session(
    pool: PgPool,
) {
    let user = seed_user(&pool, "alice").await;
    let app = router(&pool);
    let first = session_cookie(&login(&app, "alice", PASSWORD).await);
    let _second = session_cookie(&login(&app, "alice", PASSWORD).await);
    assert_eq!(active_sessions(&pool, user).await, 2);
    let change = json!({"currentPassword": PASSWORD, "newPassword": "replacement-test-password"});
    let key =
        moatless_identity::compose::issue_api_key(pool.clone(), &user.to_string(), "test").await;
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/v1/auth/password")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {key}"))
                .body(Body::from(change.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        request(
            &app,
            "PUT",
            "/api/v1/auth/password",
            json!({"currentPassword": "wrong", "newPassword": "replacement-test-password"}),
            Some(&first)
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(active_sessions(&pool, user).await, 2);
    assert_eq!(
        request(&app, "PUT", "/api/v1/auth/password", change, Some(&first))
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(active_sessions(&pool, user).await, 0);
    assert_eq!(
        login(&app, "alice", "replacement-test-password")
            .await
            .status(),
        StatusCode::OK
    );
}

#[sqlx::test]
async fn admin_reset_revokes_target_sessions_and_preserves_must_change(pool: PgPool) {
    let user = seed_user(&pool, "alice").await;
    seed_user(&pool, "admin").await;
    let app = router(&pool);
    let user_cookie = session_cookie(&login(&app, "alice", PASSWORD).await);
    let admin_cookie = session_cookie(&login(&app, "admin", PASSWORD).await);
    let reset = json!({"newPassword": "administrator-reset-password", "mustChangePassword": true});
    assert_eq!(
        request(
            &app,
            "PUT",
            "/api/v1/users/alice/password",
            reset.clone(),
            Some(&user_cookie)
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(active_sessions(&pool, user).await, 1);
    assert_eq!(
        request(
            &app,
            "PUT",
            "/api/v1/users/alice/password",
            reset,
            Some(&admin_cookie)
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(active_sessions(&pool, user).await, 0);
    let credential = moatless_identity::compose::local_credential(pool.clone(), &user)
        .await
        .unwrap();
    assert!(credential.must_change);
    assert!(
        hash::verify_password(
            "administrator-reset-password".into(),
            credential.password_hash
        )
        .await
        .unwrap()
    );
}

/// `auth.users` is the allowlist: an account it does not list holds a valid
/// password and still gets no session.
#[sqlx::test]
async fn an_unlisted_account_is_refused_a_session(pool: PgPool) {
    let mallory = seed_user(&pool, "mallory").await;
    let app = router(&pool);

    assert_eq!(
        login(&app, "mallory", PASSWORD).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(active_sessions(&pool, mallory).await, 0);
}

/// The directory reports each account's role and status from `auth.users`,
/// and hides an unlisted one unless asked for it.
#[sqlx::test]
async fn the_directory_reads_role_and_status_from_auth_users(pool: PgPool) {
    seed_user(&pool, "alice").await;
    seed_user(&pool, "admin").await;
    seed_user(&pool, "mallory").await;
    let app = router(&pool);
    let cookie = session_cookie(&login(&app, "alice", PASSWORD).await);

    let listed =
        body_json(request(&app, "GET", "/api/v1/users", Value::Null, Some(&cookie)).await).await;
    let roles: Vec<(String, String)> = listed["users"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| {
            (
                u["login"].as_str().unwrap().to_string(),
                u["role"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        roles,
        [
            ("admin".into(), "admin".into()),
            ("alice".into(), "user".into())
        ]
    );

    let all = body_json(
        request(
            &app,
            "GET",
            "/api/v1/users?includeDisabled=true",
            Value::Null,
            Some(&cookie),
        )
        .await,
    )
    .await;
    let mallory = all["users"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["login"] == "mallory")
        .unwrap()
        .clone();
    assert_eq!(mallory["status"], "disabled");
}

/// Provider ids answer from `auth.users`, by login and by id, and the write
/// routes are gone.
#[sqlx::test]
async fn provider_ids_answer_from_auth_users(pool: PgPool) {
    let alice = seed_user(&pool, "alice").await;
    let app = router(&pool);
    let cookie = session_cookie(&login(&app, "alice", PASSWORD).await);

    for path in [
        "/api/v1/users/alice/provider-ids".to_string(),
        format!("/api/v1/users/by-id/{alice}/provider-ids"),
    ] {
        let response = request(&app, "GET", &path, Value::Null, Some(&cookie)).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(
            body_json(response).await,
            json!([
                {"provider": "local", "provider_user_id": "local:alice@example.com"},
                {"provider": "slack", "provider_user_id": "U-ALICE"},
            ])
        );
    }
    let missing = Uuid::new_v4();
    assert_eq!(
        request(
            &app,
            "GET",
            &format!("/api/v1/users/by-id/{missing}/provider-ids"),
            Value::Null,
            Some(&cookie)
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    for (method, path) in [
        ("PUT", "/api/v1/users/alice/provider-ids/slack".to_string()),
        ("PATCH", "/api/v1/users/alice".to_string()),
        ("POST", "/api/v1/users".to_string()),
        ("PATCH", format!("/api/v1/admin/users/{alice}")),
    ] {
        assert!(
            matches!(
                request(&app, method, &path, json!({}), Some(&cookie))
                    .await
                    .status(),
                StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
            ),
            "{method} {path}"
        );
    }
}

#[sqlx::test]
async fn oauth_rejects_missing_and_mismatched_state_before_provider_exchange(pool: PgPool) {
    let app = router(&pool);
    for cookie in [None, Some("oauth_state=different")] {
        let response = request(
            &app,
            "GET",
            "/api/v1/auth/github-app/callback?code=unused&state=expected",
            Value::Null,
            cookie,
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
}

/// A sandbox token carries no cookie or API key: these reads answer from the
/// identity `auth_middleware` attached, which is all such a caller has.
#[sqlx::test]
async fn reads_a_sandbox_token_reaches_answer_from_the_admitted_identity(pool: PgPool) {
    let alice = seed_user(&pool, "alice").await;
    let admitted = moatless_types::auth::AuthIdentity {
        user_id: alice,
        login: "alice".to_string(),
        role: UserRole::User,
        provider: "user-token".to_string(),
    };
    let app = router(&pool).layer(axum::Extension(admitted));

    let me = request(&app, "GET", "/api/v1/auth/me", Value::Null, None).await;
    assert_eq!(me.status(), StatusCode::OK);
    assert_eq!(body_json(me).await["user"]["login"], "alice");

    for path in [
        "/api/v1/users/alice/provider-ids".to_string(),
        format!("/api/v1/users/by-id/{alice}/provider-ids"),
    ] {
        let response = request(&app, "GET", &path, Value::Null, None).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
    }
}

/// Trade `key` for a session, returning its cookies.
async fn exchange(router: &Router, key: &str) -> String {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/api-key/session")
                .header("authorization", format!("Bearer {key}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    session_cookie(&response)
}

#[sqlx::test]
async fn an_exchanged_session_reaches_no_cookie_only_route(pool: PgPool) {
    let user = seed_user(&pool, "alice").await;
    let app = router(&pool);
    let key =
        moatless_identity::compose::issue_api_key(pool.clone(), &user.to_string(), "test").await;
    let exchanged = exchange(&app, &key).await;
    let signed_in = session_cookie(&login(&app, "alice", PASSWORD).await);

    for (path, body) in [
        ("/api/v1/auth/pairing-codes", json!({})),
        ("/api/v1/auth/api-keys", json!({"name": "wider"})),
    ] {
        let refused = request(&app, "POST", path, body.clone(), Some(&exchanged)).await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN, "{path}");
        let allowed = request(&app, "POST", path, body, Some(&signed_in)).await;
        assert!(allowed.status().is_success(), "{path}");
    }
}

#[sqlx::test]
async fn an_exchanged_session_ends_with_its_key(pool: PgPool) {
    let user = seed_user(&pool, "alice").await;
    let app = router(&pool);
    let signed_in = session_cookie(&login(&app, "alice", PASSWORD).await);
    let verify = |cookie: String| {
        let app = app.clone();
        async move {
            request(
                &app,
                "GET",
                "/api/v1/auth/verify",
                Value::Null,
                Some(&cookie),
            )
            .await
            .status()
        }
    };

    let mut sessions = Vec::new();
    for name in ["deleted", "expired"] {
        let key =
            moatless_identity::compose::issue_api_key(pool.clone(), &user.to_string(), name).await;
        let cookie = exchange(&app, &key).await;
        assert_eq!(verify(cookie.clone()).await, StatusCode::OK, "{name}");
        sessions.push(cookie);
    }
    let id: String = sqlx::query_scalar("SELECT id FROM api_keys WHERE name = 'deleted'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let revoked = request(
        &app,
        "DELETE",
        &format!("/api/v1/auth/api-keys/{id}"),
        Value::Null,
        Some(&signed_in),
    )
    .await;
    assert!(revoked.status().is_success());
    sqlx::query(
        "UPDATE api_keys SET expires_at = NOW() - interval '1 second' WHERE name = 'expired'",
    )
    .execute(&pool)
    .await
    .unwrap();

    for cookie in sessions {
        assert_eq!(verify(cookie).await, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(verify(signed_in).await, StatusCode::OK);
}
