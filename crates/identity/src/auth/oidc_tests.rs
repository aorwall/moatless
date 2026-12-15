//! `OidcService` against a real database and a stub issuer on loopback.

use std::sync::{Arc, Mutex};

use axum::Json;
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use serde_json::json;
use sqlx::PgPool;

use super::OidcService;
use crate::auth::access::UserAccess;
use crate::auth::declared::DeclaredUsers;
use crate::auth::declared_accounts::ensure;
use crate::auth::github::registry::GitHubAppRegistry;
use crate::auth::users_dao::PgUserDao;
use moatless_types::auth::{AuthProvider, OidcConfig};

const TEST_PEM: &str = include_str!("github/testdata/github_app_test_key.pem");
const KID: &str = "stub-key";
const CLIENT_ID: &str = "id";

/// The public half of `TEST_PEM`, read from its PKCS#1 DER: the 2048-bit
/// modulus is bytes 12..268 and the exponent 65537 follows it.
fn jwks() -> serde_json::Value {
    let body: String = TEST_PEM
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    let der = STANDARD.decode(body.trim()).expect("PEM body");
    assert!(der[268..273] == [0x02, 0x03, 0x01, 0x00, 0x01]);
    json!({ "keys": [{
        "kty": "RSA",
        "use": "sig",
        "kid": KID,
        "n": URL_SAFE_NO_PAD.encode(&der[12..268]),
        "e": "AQAB",
    }] })
}

fn id_token(issuer: &str, subject: &str, nonce: &str) -> String {
    let now = chrono::Utc::now().timestamp();
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some(KID.to_string());
    jsonwebtoken::encode(
        &header,
        &json!({
            "iss": issuer,
            "sub": subject,
            "aud": CLIENT_ID,
            "iat": now,
            "exp": now + 300,
            "nonce": nonce,
        }),
        &jsonwebtoken::EncodingKey::from_rsa_pem(TEST_PEM.as_bytes()).expect("test key parses"),
    )
    .expect("sign the ID token")
}

/// An issuer serving discovery, JWKS and a token endpoint that answers every
/// code with the ID token in the returned slot.
async fn stub_issuer() -> (String, Arc<Mutex<String>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let issuer = format!("http://{}", listener.local_addr().expect("stub addr"));
    let discovery = json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}/authorize"),
        "token_endpoint": format!("{issuer}/token"),
        "jwks_uri": format!("{issuer}/jwks"),
        "response_types_supported": ["code"],
        "subject_types_supported": ["public"],
        "id_token_signing_alg_values_supported": ["RS256"],
    });
    let slot = Arc::new(Mutex::new(String::new()));
    let issued = slot.clone();
    let app = axum::Router::new()
        .route(
            "/.well-known/openid-configuration",
            get(move || {
                let discovery = discovery.clone();
                async move { Json(discovery) }
            }),
        )
        .route("/jwks", get(|| async { Json(jwks()) }))
        .route(
            "/token",
            post(move || {
                let id_token = issued.lock().expect("ID token slot").clone();
                async move {
                    Json(json!({
                        "access_token": "stub-access-token",
                        "token_type": "Bearer",
                        "expires_in": 300,
                        "id_token": id_token,
                    }))
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.expect("serve stub") });
    (issuer, slot)
}

fn no_apps() -> GitHubAppRegistry {
    GitHubAppRegistry::new(
        &[],
        moatless_core::config::DEFAULT_GITHUB_API_BASE,
        moatless_core::config::HttpConfig::default().github,
    )
}

#[sqlx::test]
async fn the_started_state_is_the_one_the_callback_carries(pool: PgPool) {
    let (issuer, id_token_slot) = stub_issuer().await;
    let oidc = OidcConfig {
        provider_id: "corp".into(),
        name: "Corp".into(),
        issuer: issuer.clone(),
        client_id: CLIENT_ID.into(),
        client_secret: "secret".into(),
        callback_url: "https://moatless.example.com/cb".into(),
        auto_provision: false,
        auto_link_verified_email: false,
        allowed_domains: vec![],
    };
    let mut auth = moatless_core::config::Config::test_minimal().auth;
    auth.provider = AuthProvider::Oidc;
    auth.oidc = Some(oidc.clone());
    auth.declared_users = serde_json::from_str(
        r#"[{"identity":"corp|mallory","email":"mallory@example.com","login":"mallory-account"}]"#,
    )
    .unwrap();
    let users = PgUserDao(pool.clone());
    ensure(&pool, &users, &auth, &no_apps()).await;
    let access = Arc::new(UserAccess::new(
        Arc::new(DeclaredUsers::new(&auth)),
        Arc::new(users),
        60,
    ));
    let service = OidcService::new(
        oidc,
        pool.clone(),
        moatless_core::config::HttpConfig::default().identity_provider,
        access,
    )
    .expect("service");

    let started = service.start(None, None).await.expect("start");
    let authorize = reqwest::Url::parse(&started.url).expect("authorize URL");
    let parameter = |name: &str| {
        authorize
            .query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
            .expect("authorize parameter")
    };
    // The `oidc_state` cookie holds `started.state`; the callback handler
    // admits only a query `state` equal to it.
    assert_eq!(started.state, parameter("state"));
    *id_token_slot.lock().unwrap() = id_token(&issuer, "mallory", &parameter("nonce"));

    let result = service
        .finish(&started.state, "code".into())
        .await
        .expect("finish");

    assert_eq!(result.subject, "mallory");
    assert_eq!(result.user.login, "mallory-account");
    let open: i64 = sqlx::query_scalar("SELECT count(*) FROM auth_transactions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(open, 0, "the callback consumed the login transaction");
    assert!(
        service.finish(&started.state, "code".into()).await.is_err(),
        "a replayed state finds no transaction"
    );
}
